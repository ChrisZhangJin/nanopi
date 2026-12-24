//! Parent-side bookkeeping for orchestrator-spawned `nanopi -p` children.
//!
//! Tracks every child (id, pid, state, start time, agent dir), enforces the
//! `max_live` hard cap and the `max_concurrency` semaphore, and provides
//! [`ChildGuard`], which SIGKILLs a child's whole process group on drop.

use crate::tool::job::JobNotice;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::archive;
use crate::config::{AgentConfig, BudgetSection};
use crate::tool::agent::{PendingTransfer, Switch, TransferStage};
use crate::worker_routing::RouteRecord;

/// Lifecycle state of a tracked child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Queued,
    Running,
    Completed,
    LimitReached,
    Failed,
    Stopped,
    /// Found non-terminal by a later run's startup scan (D-06); never set
    /// by the process that owns the agent.
    Interrupted,
}

impl AgentState {
    /// Terminal states no longer count against `max_live`.
    pub fn is_terminal(self) -> bool {
        !matches!(self, AgentState::Queued | AgentState::Running)
    }

    /// On-disk state name (D-05). The Rust variant name intentionally
    /// differs from `Completed`'s on-disk `"done"` to avoid churn.
    pub fn as_str(self) -> &'static str {
        match self {
            AgentState::Queued => "queued",
            AgentState::Running => "running",
            AgentState::Completed => "done",
            AgentState::LimitReached => "limit_reached",
            AgentState::Failed => "failed",
            AgentState::Stopped => "stopped",
            AgentState::Interrupted => "interrupted",
        }
    }

    /// Inverse of [`as_str`](Self::as_str): parse an on-disk state token
    /// (CTL-06 `adopt_from_disk`). `None` for anything unrecognized
    /// (including the accepted-but-never-set `waiting_permission`).
    pub fn from_disk_str(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(AgentState::Queued),
            "running" => Some(AgentState::Running),
            "done" => Some(AgentState::Completed),
            "limit_reached" => Some(AgentState::LimitReached),
            "failed" => Some(AgentState::Failed),
            "stopped" => Some(AgentState::Stopped),
            "interrupted" => Some(AgentState::Interrupted),
            _ => None,
        }
    }
}

/// One tracked child.
#[derive(Debug, Clone)]
pub struct AgentEntry {
    pub route: crate::worker_routing::RouteRecord,
    pub id: String,
    pub pid: Option<u32>,
    /// Byte boundary before this attempt started; prior transcript calls
    /// (e.g. interrupted before a continuation) cannot be live now.
    pub transcript_start: Option<u64>,
    pub state: AgentState,
    pub started: Instant,
    /// When the entry first became terminal (`None` while queued or
    /// running). Lets `/agents` show a finished agent's total duration
    /// rather than a clock that keeps running. Cleared by `reactivate`.
    pub finished: Option<Instant>,
    pub dir: PathBuf,
}

/// A tracked background dispatch: the task driving it and the token
/// that cancels it (`stop`/`stop_all`).
struct Background {
    handle: JoinHandle<()>,
    token: CancellationToken,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct WorkerTokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl WorkerTokens {
    fn total(self) -> u64 {
        self.input.saturating_add(self.output)
    }
}

pub(crate) struct WorkerAccountUsage {
    pub account: String,
    pub total: WorkerTokens,
    pub models: Vec<(String, WorkerTokens)>,
}

pub(crate) struct WorkerUsage {
    pub total: u64,
    pub run_remaining: Option<u64>,
    pub accounts: Vec<WorkerAccountUsage>,
    pub model_remaining: Vec<(String, u64)>,
}

#[derive(Default)]
struct WorkerLedger {
    usage: BTreeMap<(String, String), WorkerTokens>,
    down_until: HashMap<String, Instant>,
    total: u64,
}

const AUTH_COOLDOWN: Duration = Duration::from_secs(600);

/// One pending outbox entry.
enum OutboxEntry {
    Text(String),
    Job(JobNotice),
}

/// Entries taken from the outbox together.
pub struct ReportBatch(Vec<OutboxEntry>);

#[cfg(test)]
impl From<String> for ReportBatch {
    fn from(text: String) -> Self {
        Self(vec![OutboxEntry::Text(text)])
    }
}

impl ReportBatch {
    /// The entries as ONE blank-line-joined string.
    pub fn text(&self) -> String {
        let texts: Vec<String> = self
            .0
            .iter()
            .map(|entry| match entry {
                OutboxEntry::Text(text) => text.clone(),
                OutboxEntry::Job(notice) => notice.render(),
            })
            .collect();
        texts.join("\n\n")
    }
}

/// Registry of all children spawned in this nanopi run.
pub struct AgentRegistry {
    run_id: String,
    counter: AtomicU64,
    entries: Mutex<Vec<AgentEntry>>,
    route_notices: Mutex<Option<mpsc::UnboundedSender<WorkerRouteNotice>>>,
    original_worktrees: Mutex<HashMap<String, Option<crate::worktree::Worktree>>>,
    /// Model transfers waiting for the agent's dispatch task.
    transfers: Mutex<HashMap<String, PendingTransfer>>,
    transfer_seq: AtomicU64,
    max_live: usize,
    semaphore: Arc<Semaphore>,
    account_semaphores: Mutex<HashMap<String, Arc<Semaphore>>>,
    frontier_semaphore: OnceLock<Arc<Semaphore>>,
    worker_ledger: Mutex<WorkerLedger>,
    /// Background dispatches tracked by id (CTL-01). Kept out of
    /// `AgentEntry` so the entry stays `Clone`.
    background: Mutex<HashMap<String, Background>>,
    /// Finished-background reports awaiting injection (CTL-05). Each
    /// entry is already `[agent aN finished: <state>] <capped report>`;
    /// `take_reports` joins and clears them as ONE batched string
    /// (D-06).
    reports: Mutex<Vec<OutboxEntry>>,
    /// Set once `reserve` (or `adopt_from_disk`) has scanned an existing
    /// run dir on disk to seed `counter` past any on-disk ids (CTL-06):
    /// a joining process must never mint an id that collides with one
    /// already on disk.
    seeded: AtomicBool,
    /// Set once this process has written `run.pid` for its run dir
    /// (CTL-06 T-04-06-05): written exactly once, whether the run dir is
    /// new or joined via `NANOPI_RUN_ID`.
    run_pid_written: AtomicBool,
    /// Set by the TUI: a single-mode `agent` call without an explicit
    /// `background` runs in the background, so the foreground
    /// conversation stays free while the agent works.
    background_default: AtomicBool,
    /// Set by the TUI: a *foreground* dispatch (single with
    /// `background:false`, `parallel`, `chain`) still runs its agents on
    /// detached, registry-tracked tasks, and the tool call merely awaits
    /// them. Cancelling the orchestrator's turn (Esc / Ctrl-C) drops that
    /// await, not the agents: they keep running and report through the
    /// outbox like any background agent. Off everywhere else, where a
    /// foreground dispatch dies with its caller.
    detach_foreground: AtomicBool,
    /// Set by `kill_all` (orderly shutdown): nothing may be reserved
    /// afterwards, so a detached chain cannot start another child after
    /// the sweep that was meant to leave none.
    closed: AtomicBool,
    /// The whole `tools` list of every agent this process dispatched, by
    /// id, as the dispatching model asked for it and the parent validated
    /// it. Empty means the default set.
    ///
    /// A continued agent (`send_message` on a finished one) is launched
    /// again and needs the same `--tools` — or it comes up with the default
    /// set, wider than it was — and the same MCP grant.
    ///
    /// **Why the grant is not read back from disk.** The list is also in
    /// the agent's own directory (`brief.md`, `tools.json`), which the
    /// agent can write. Taking MCP authority from there would let a model
    /// widen its next run's grant by editing a file. The parent's own
    /// memory cannot be edited by a child. What an *adopted* agent (one
    /// from an earlier process, so not in this map) gets from disk is
    /// its `--tools` restriction only; see `agent::prepare_continue`.
    agent_tools: Mutex<HashMap<String, Vec<String>>>,
    /// Background chains (`c1`, ...) and background parallel batches
    /// (`b1`, ...) share this counter for their supervisor ids.
    group_counter: AtomicU64,
    /// Background chains by chain id: their cancel token and step views.
    chains: Mutex<BTreeMap<String, ChainRun>>,
    /// Ids handed off by [`AgentRegistry::detach_all`] (Q2a): their child
    /// outlives this process, so nothing here may kill it or record an
    /// outcome for it. The entry itself stays `Running`.
    detached: Mutex<std::collections::HashSet<String>>,
    /// Ids re-attached from an earlier process's keep-quit (Q2c): their
    /// child is already detached, so a later `detach_all` must not wait
    /// for (or delete) an ack it will never write again.
    reattached: Mutex<std::collections::HashSet<String>>,
}

/// One agent handed off by [`AgentRegistry::detach_all`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedAgent {
    pub id: String,
    pub label: Option<String>,
    pub dir: PathBuf,
    pub pid: u32,
    /// The child confirmed (via `detached.ack`) that it no longer dies
    /// with this process. `false` = detach failed; it will die on exit.
    pub acked: bool,
}

/// Process groups whose [`ChildGuard`] must not kill on drop: detached
/// children. Process-wide because a guard does not know its registry.
static DETACHED_PGIDS: Mutex<Option<std::collections::HashSet<u32>>> = Mutex::new(None);

/// Whether the child leading group `pgid` was handed off by `detach_all`.
pub fn is_detached_pgid(pgid: u32) -> bool {
    DETACHED_PGIDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|s| s.contains(&pgid))
}

/// Whether `pgid` was detached; forgets it (one guard per child), so a
/// later, unrelated child that reuses the pid is guarded normally.
fn take_detached_pgid(pgid: u32) -> bool {
    DETACHED_PGIDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .is_some_and(|s| s.remove(&pgid))
}

/// How long `detach_all` waits for each child's `detached.ack`.
#[cfg(unix)]
const DETACH_ACK_WAIT: Duration = Duration::from_millis(1500);

/// One step of a background chain as `list_agents` shows it before (and
/// instead of) a tracked agent existing for it.
#[derive(Debug, Clone)]
pub struct ChainStepView {
    pub chain_id: String,
    /// 1-based.
    pub step: usize,
    pub total: usize,
    pub label: String,
    /// `queued` (not started), `started` (has an agent, see `agent_id`)
    /// or `skipped` (an earlier step did not finish `done`, or the chain
    /// was stopped).
    pub state: &'static str,
    pub agent_id: Option<String>,
}

/// A background chain driven by a registry-tracked supervisor task.
struct ChainRun {
    token: CancellationToken,
    steps: Vec<ChainStepView>,
}

/// A live console notice, separate from archive state and worker reports.
pub(crate) struct WorkerRouteNotice {
    pub id: String,
    pub route: RouteRecord,
    pub changed: bool,
}

impl std::fmt::Debug for AgentRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRegistry")
            .field("run_id", &self.run_id)
            .field("max_live", &self.max_live)
            .finish()
    }
}

impl AgentRegistry {
    /// `run_id` is this process's own fresh id unless `NANOPI_RUN_ID` is
    /// set and shape-valid, in which case this process joins that run
    /// instead (CTL-06, D-05: "also works for agents from an earlier
    /// nanopi process in the same run").
    pub fn new(cfg: &AgentConfig) -> Arc<Self> {
        let run_id = Self::run_id_from_env_value(std::env::var("NANOPI_RUN_ID").ok().as_deref())
            .unwrap_or_else(archive::new_run_id);
        Self::with_run_id(cfg, run_id)
    }

    /// Build a registry bound to an explicit `run_id` (tests, and `new`'s
    /// env-join path).
    pub fn with_run_id(cfg: &AgentConfig, run_id: String) -> Arc<Self> {
        Arc::new(Self {
            run_id,
            counter: AtomicU64::new(0),
            entries: Mutex::new(Vec::new()),
            original_worktrees: Mutex::new(HashMap::new()),
            transfers: Default::default(),
            transfer_seq: AtomicU64::new(0),
            route_notices: Mutex::new(None),
            max_live: cfg.max_live,
            semaphore: Arc::new(Semaphore::new(cfg.max_concurrency.max(1))),
            account_semaphores: Mutex::new(HashMap::new()),
            frontier_semaphore: OnceLock::new(),
            worker_ledger: Mutex::new(WorkerLedger::default()),
            background: Mutex::new(HashMap::new()),
            reports: Mutex::new(Vec::new()),
            seeded: AtomicBool::new(false),
            background_default: AtomicBool::new(false),
            detach_foreground: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            run_pid_written: AtomicBool::new(false),
            agent_tools: Mutex::new(HashMap::new()),
            group_counter: AtomicU64::new(0),
            chains: Mutex::new(BTreeMap::new()),
            detached: Mutex::new(std::collections::HashSet::new()),
            reattached: Mutex::new(std::collections::HashSet::new()),
        })
    }

    /// Validate a candidate `NANOPI_RUN_ID` value (pure, env-mutation-free
    /// so it's directly unit-testable): `Some` only when shape-valid per
    /// `archive::is_run_id_shaped` (T-04-06-02 path-traversal mitigation —
    /// a malformed value is never trusted as a directory component).
    /// A non-empty, rejected value logs a debug note without echoing more
    /// than 64 chars of it back.
    pub fn run_id_from_env_value(v: Option<&str>) -> Option<String> {
        let v = v?.trim();
        if v.is_empty() {
            return None;
        }
        if archive::is_run_id_shaped(v) {
            return Some(v.to_string());
        }
        let shown: String = v.chars().take(64).collect();
        crate::note!("nanopi: debug: ignoring malformed NANOPI_RUN_ID: {shown:?}");
        None
    }

    fn bg_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Background>> {
        self.background.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn reports_lock(&self) -> std::sync::MutexGuard<'_, Vec<OutboxEntry>> {
        self.reports.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register a background dispatch's task + cancellation token
    /// (CTL-01). Called by `spawn_background` right after
    /// `tokio::spawn`, without awaiting the handle.
    pub fn track_background(&self, id: &str, handle: JoinHandle<()>, token: CancellationToken) {
        self.bg_lock()
            .insert(id.to_string(), Background { handle, token });
    }

    /// Cancel `id`'s background run and kill its process group.
    /// `Err` for an unknown id or one already terminal.
    pub fn stop(&self, id: &str) -> Result<(), String> {
        if let Some(token) = self.chain_token(id) {
            if token.is_cancelled() {
                return Err(format!("chain {id} has already finished"));
            }
            // A chain id: cancel the supervisor (later steps never start)
            // and stop whichever step is live.
            token.cancel();
            let live: Vec<String> = self
                .chain_views()
                .into_iter()
                .filter(|v| v.chain_id == id)
                .filter_map(|v| v.agent_id)
                .collect();
            for step in live {
                let _ = self.stop_agent_only(&step);
            }
            return Ok(());
        }
        self.stop_agent_only(id)?;
        // Stopping a chain step stops its chain: no later step starts.
        let chains = self.chains_lock();
        for c in chains.values() {
            if c.steps.iter().any(|s| s.agent_id.as_deref() == Some(id)) {
                c.token.cancel();
            }
        }
        Ok(())
    }

    /// Archive directory of agent `id`, if tracked.
    #[cfg(test)]
    pub fn dir_of(&self, id: &str) -> Option<PathBuf> {
        self.lock()
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.dir.clone())
    }

    /// Record who is about to stop `id` (`orchestrator` | `user`) as
    /// `stop_by` in the brief front matter, before [`stop`](Self::stop).
    /// A chain id marks its live step; `all` marks every live agent.
    /// Terminal or unknown agents are skipped. Best-effort: failures are
    /// debug-logged only.
    pub fn mark_stop_source(&self, id: &str, by: &str) {
        let targets: Vec<String> = if id.eq_ignore_ascii_case("all") {
            self.lock()
                .iter()
                .filter(|e| !e.state.is_terminal())
                .map(|e| e.id.clone())
                .collect()
        } else if self.chain_token(id).is_some() {
            self.chain_views()
                .into_iter()
                .filter(|v| v.chain_id == id)
                .filter_map(|v| v.agent_id)
                .collect()
        } else {
            vec![id.to_string()]
        };
        for t in targets {
            let dir = {
                let entries = self.lock();
                match entries.iter().find(|e| e.id == t) {
                    Some(e) if !e.state.is_terminal() => e.dir.clone(),
                    _ => continue,
                }
            };
            if let Err(e) = crate::agent::brief::update_front_matter(&dir, &[("stop_by", by)]) {
                crate::note!("nanopi: debug: stop_by({}): {e}", dir.display());
            }
        }
    }

    fn transfers_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, PendingTransfer>> {
        self.transfers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue a transfer for a live agent; one at a time.
    pub(crate) fn offer_transfer(
        &self,
        id: &str,
        switch: Switch,
        done: tokio::sync::oneshot::Sender<Result<(), String>>,
    ) -> Result<u64, String> {
        // The entry lock is held so the agent cannot end in between.
        let entries = self.lock();
        if !entries.iter().any(|e| e.id == id && !e.state.is_terminal()) {
            return Err("it just ended; transfer it again".into());
        }
        if self.is_detached(id) {
            return Err("its worker is detached from this process".into());
        }
        let mut transfers = self.transfers_lock();
        if transfers.contains_key(id) {
            return Err("another transfer is already pending".into());
        }
        let seq = self.transfer_seq.fetch_add(1, Ordering::SeqCst);
        transfers.insert(id.into(), PendingTransfer::new(seq, switch, done));
        Ok(seq)
    }

    pub(crate) fn take_transfer(&self, id: &str) -> Option<PendingTransfer> {
        self.transfers_lock().remove(id)
    }

    pub(crate) fn transfer_is(&self, id: &str, seq: u64) -> bool {
        self.transfers_lock()
            .get(id)
            .is_some_and(|t| t.seq() == seq)
    }

    /// `None` without a pending transfer.
    pub(crate) fn pending_transfer_stage(&self, id: &str) -> Option<TransferStage> {
        self.transfers_lock().get(id).map(|t| t.stage)
    }

    pub(crate) fn advance_transfer(&self, id: &str, seq: u64, stage: TransferStage) {
        if let Some(t) = self.transfers_lock().get_mut(id) {
            if t.seq() == seq {
                t.stage = stage;
            }
        }
    }

    fn stop_agent_only(&self, id: &str) -> Result<(), String> {
        // A stop wins over a pending transfer.
        self.take_transfer(id);
        let pid = {
            let entries = self.lock();
            let Some(e) = entries.iter().find(|e| e.id == id) else {
                return Err(format!("no such agent: {id}"));
            };
            if e.state.is_terminal() {
                return Err(format!("agent {id} is already {}", e.state.as_str()));
            }
            e.pid
        };
        if let Some(bg) = self.bg_lock().get(id) {
            bg.token.cancel();
        }
        if let Some(pid) = pid {
            kill_group(pid);
        }
        Ok(())
    }

    /// Stop every non-terminal entry (re-snapshotted under the lock).
    /// Returns the ids stopped. Races with agents that transition to
    /// terminal between the snapshot and the stop call are an accepted
    /// gap (research A3).
    pub fn stop_all(&self) -> Vec<String> {
        let chain_ids: Vec<String> = self
            .chains_lock()
            .iter()
            .filter(|(_, c)| !c.token.is_cancelled())
            .map(|(id, c)| {
                c.token.cancel();
                id.clone()
            })
            .collect();
        let ids: Vec<String> = self
            .lock()
            .iter()
            .filter(|e| !e.state.is_terminal())
            .map(|e| e.id.clone())
            .collect();
        let mut stopped: Vec<String> = ids
            .into_iter()
            .filter(|id| self.stop_agent_only(id).is_ok())
            .collect();
        stopped.extend(chain_ids);
        stopped
    }

    fn chains_lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ChainRun>> {
        self.chains.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Mint a supervisor id: `c<N>` for a chain, `b<N>` for a batch.
    pub fn next_group_id(&self, prefix: char) -> String {
        format!(
            "{prefix}{}",
            self.group_counter.fetch_add(1, Ordering::Relaxed) + 1
        )
    }

    /// Register a background chain's steps (all `queued`) and its cancel
    /// token, before its supervisor task starts.
    pub fn register_chain(&self, chain_id: &str, labels: Vec<String>, token: CancellationToken) {
        let total = labels.len();
        let steps = labels
            .into_iter()
            .enumerate()
            .map(|(i, label)| ChainStepView {
                chain_id: chain_id.to_string(),
                step: i + 1,
                total,
                label,
                state: "queued",
                agent_id: None,
            })
            .collect();
        self.chains_lock()
            .insert(chain_id.to_string(), ChainRun { token, steps });
    }

    /// Record a chain step's state (and its agent once it has one).
    pub fn set_chain_step(
        &self,
        chain_id: &str,
        step: usize,
        state: &'static str,
        agent_id: Option<&str>,
    ) {
        if let Some(s) = self
            .chains_lock()
            .get_mut(chain_id)
            .and_then(|c| c.steps.get_mut(step.wrapping_sub(1)))
        {
            s.state = state;
            if let Some(a) = agent_id {
                s.agent_id = Some(a.to_string());
            }
        }
    }

    /// Mark every still-`queued` step of `chain_id` skipped.
    pub fn skip_rest_of_chain(&self, chain_id: &str) {
        if let Some(c) = self.chains_lock().get_mut(chain_id) {
            for s in c.steps.iter_mut().filter(|s| s.state == "queued") {
                s.state = "skipped";
            }
        }
    }

    /// The chain step `agent_id` runs, if it is one: `(chain id, step, total)`.
    pub fn chain_step_of(&self, agent_id: &str) -> Option<(String, usize, usize)> {
        self.chains_lock()
            .values()
            .flat_map(|c| c.steps.iter())
            .find(|s| s.agent_id.as_deref() == Some(agent_id))
            .map(|s| (s.chain_id.clone(), s.step, s.total))
    }

    pub fn chain_token(&self, chain_id: &str) -> Option<CancellationToken> {
        self.chains_lock().get(chain_id).map(|c| c.token.clone())
    }

    /// Every step of every background chain, in chain then step order.
    pub fn chain_views(&self) -> Vec<ChainStepView> {
        self.chains_lock()
            .values()
            .flat_map(|c| c.steps.iter().cloned())
            .collect()
    }

    /// Remember the full `tools` list `id` was dispatched with (empty =
    /// default set); see the field's docs.
    pub fn record_agent_tools(&self, id: &str, tools: Vec<String>) {
        self.agent_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), tools);
    }

    /// What [`record_agent_tools`](Self::record_agent_tools) stored for
    /// `id`; `None` for an agent dispatched by an earlier process (the
    /// grants lived in that process's channel, so nothing is carried over
    /// in memory).
    pub fn recorded_agent_tools(&self, id: &str) -> Option<Vec<String>> {
        self.agent_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    /// Move a terminal entry back to `Queued` in place (same dir), so it
    /// can be re-dispatched under the same id. `Err` for an unknown or
    /// non-terminal id.
    pub fn reactivate(&self, id: &str) -> Result<(), String> {
        let mut entries = self.lock();
        let Some(e) = entries.iter_mut().find(|e| e.id == id) else {
            return Err(format!("no such agent: {id}"));
        };
        if !e.state.is_terminal() {
            return Err(format!("agent {id} is not terminal ({})", e.state.as_str()));
        }
        e.state = AgentState::Queued;
        e.pid = None;
        e.transcript_start = None;
        e.finished = None;
        Ok(())
    }

    /// Queue a finished-background report (D-06). `capped` must already
    /// be through `cap_report`.
    pub fn push_report(&self, id: &str, state: AgentState, capped: &str) {
        self.push_entry(Self::report_entry(id, state, capped));
    }

    /// The outbox text for a finished agent.
    pub fn report_entry(id: &str, state: AgentState, capped: &str) -> String {
        format!("[agent {id} finished: {}] {capped}", state.as_str())
    }

    /// Queue an already-formatted outbox entry (a detached `chain`'s
    /// combined result has no single agent id).
    pub fn push_entry(&self, entry: String) {
        self.reports_lock().push(OutboxEntry::Text(entry));
    }

    /// Queue a finished job's notice; it is worded when taken.
    pub fn push_job_notice(&self, notice: JobNotice) {
        self.reports_lock().push(OutboxEntry::Job(notice));
    }

    /// Drain every pending report as ONE blank-line-joined string
    /// (D-06 batching). `None` when nothing is pending.
    pub fn take_reports(&self) -> Option<String> {
        self.take_batch().map(|batch| batch.text())
    }

    /// [`take_reports`](Self::take_reports) for a caller that may have to
    /// hold the batch back: it is worded only when [`ReportBatch::text`]
    /// is called.
    pub fn take_batch(&self) -> Option<ReportBatch> {
        let mut reports = self.reports_lock();
        (!reports.is_empty()).then(|| ReportBatch(std::mem::take(&mut *reports)))
    }

    pub fn has_pending_reports(&self) -> bool {
        !self.reports_lock().is_empty()
    }

    /// Whether any background task is currently tracked (D-07: `-p`
    /// with zero background agents must skip the drain entirely rather
    /// than pay for a no-op `select!` and an unused `ctrl_c` listener).
    pub fn has_background(&self) -> bool {
        !self.bg_lock().is_empty()
    }

    /// Make background the default for single-mode dispatches.
    pub fn set_background_default(&self, on: bool) {
        self.background_default.store(on, Ordering::Relaxed);
    }

    pub fn background_default(&self) -> bool {
        self.background_default.load(Ordering::Relaxed)
    }

    /// Make foreground dispatches survive the cancellation of the call
    /// that awaits them (see the field's docs).
    pub fn set_detach_foreground(&self, on: bool) {
        self.detach_foreground.store(on, Ordering::Relaxed);
    }

    pub fn detach_foreground(&self) -> bool {
        self.detach_foreground.load(Ordering::Relaxed)
    }

    /// Await every tracked background task, including ones registered
    /// while this call is running (loops until the map stays empty).
    pub async fn wait_background(&self) {
        loop {
            let handles: Vec<JoinHandle<()>> = {
                let mut bg = self.bg_lock();
                bg.drain().map(|(_, b)| b.handle).collect()
            };
            if handles.is_empty() {
                break;
            }
            for h in handles {
                let _ = h.await;
            }
        }
    }

    /// Await the tracked tasks of exactly `ids` (a stop having been
    /// requested for them) and nothing else: `wait_background` would also
    /// wait for every other agent still running.
    pub async fn wait_stopped(&self, ids: &[String]) {
        let handles: Vec<JoinHandle<()>> = {
            let mut bg = self.bg_lock();
            ids.iter()
                .filter_map(|id| bg.remove(id))
                .map(|b| b.handle)
                .collect()
        };
        for h in handles {
            let _ = h.await;
        }
    }

    /// Run directory name (D-01: `YYYYMMDD-HHMMSS-<8 hex>`) shared by every
    /// child of this run.
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<AgentEntry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reserve a live slot: allocates the next id (`a1`, `a2`, ...) and
    /// creates `<agents_root>/<run_id>/<id>/` (mode 0700 on unix).
    ///
    /// On-disk aware (CTL-06): the first call seeds `counter` from the
    /// largest valid agent id already on disk under the run dir, so a
    /// process that joined an existing run (via `NANOPI_RUN_ID`) never
    /// mints an id that collides with one dispatched by an earlier
    /// process in the same run.
    pub fn reserve(&self, agents_root: &Path) -> Result<(String, PathBuf), String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("nanopi is shutting down".to_string());
        }
        let mut entries = self.lock();
        let live = entries.iter().filter(|e| !e.state.is_terminal()).count();
        if live >= self.max_live {
            return Err(format!(
                "agent limit reached: {} live agents (max_live)",
                self.max_live
            ));
        }
        let run_dir = agents_root.join(&self.run_id);
        self.seed_counter_from_disk(&run_dir);
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("a{n}");
        let dir = run_dir.join(&id);
        create_private_dir(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        self.write_run_pid_once(&run_dir);
        entries.push(AgentEntry {
            route: Default::default(),
            id: id.clone(),
            pid: None,
            transcript_start: None,
            state: AgentState::Queued,
            started: Instant::now(),
            finished: None,
            dir: dir.clone(),
        });
        Ok((id, dir))
    }

    /// Scan `run_dir`'s existing subdirs once and `fetch_max` the id
    /// counter past the largest valid agent id found. No-op if `run_dir`
    /// doesn't exist yet or this has already run once for this registry.
    fn seed_counter_from_disk(&self, run_dir: &Path) {
        if self.seeded.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(rd) = std::fs::read_dir(run_dir) else {
            return;
        };
        let mut max_n = 0u64;
        for e in rd.filter_map(|e| e.ok()) {
            if let Some(name) = e.file_name().to_str() {
                if let Some(n) = valid_agent_id(name) {
                    max_n = max_n.max(n);
                }
            }
        }
        self.counter.fetch_max(max_n, Ordering::SeqCst);
    }

    /// Write `run_dir/run.pid` exactly once per registry (first caller —
    /// `reserve` or `adopt_from_disk` — wins), so a process that only
    /// adopts (never reserves) still marks a joined run live (T-04-06-05).
    fn write_run_pid_once(&self, run_dir: &Path) {
        if self.run_pid_written.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Err(e) = archive::write_run_pid(run_dir) {
            crate::note!("nanopi: debug: write_run_pid({}): {e}", run_dir.display());
        }
    }

    /// Reconstruct an `AgentEntry` for a finished agent dispatched by an
    /// earlier process in this same run (CTL-06/D-05):
    /// `agents_root/<run_id>/<id>/brief.md` (falling back to
    /// `report.md`'s front matter for `state` if brief.md lacks it) must
    /// show a terminal, non-`Interrupted` state. Idempotent: an id
    /// already tracked in memory is returned unchanged, no disk access.
    ///
    /// `id` must match `a[1-9][0-9]{0,18}` (or bare `a0`, i.e. `valid_agent_id`)
    /// before any path is built from it (T-04-06-01): this is the only
    /// path through which a model-supplied string reaches a filesystem
    /// path here, so validation happens first and unconditionally.
    pub fn adopt_from_disk(&self, agents_root: &Path, id: &str) -> Result<AgentEntry, String> {
        if let Some(e) = self.lock().iter().find(|e| e.id == id) {
            return Ok(e.clone());
        }
        let Some(n) = valid_agent_id(id) else {
            return Err(format!("no such agent: {id}"));
        };
        let run_dir = agents_root.join(&self.run_id);
        let dir = run_dir.join(id);
        let Ok(brief) = std::fs::read_to_string(dir.join("brief.md")) else {
            return Err(format!("no such agent: {id}"));
        };
        if crate::agent::brief::front_matter_get(&brief, "id").as_deref() != Some(id) {
            return Err(format!("no such agent: {id}"));
        }
        let state_str = crate::agent::brief::front_matter_get(&brief, "state").or_else(|| {
            std::fs::read_to_string(dir.join("report.md"))
                .ok()
                .and_then(|r| crate::agent::brief::front_matter_get(&r, "state"))
        });
        let Some(state_str) = state_str else {
            return Err(format!("no such agent: {id}"));
        };
        let Some(state) = AgentState::from_disk_str(&state_str) else {
            return Err(format!("no such agent: {id}"));
        };
        if !state.is_terminal() || state == AgentState::Interrupted {
            return Err(format!(
                "agent {id} is not continuable (state: {state_str})"
            ));
        }
        // The process that ended may have died while recording a transfer.
        crate::tool::agent::undo_switch(&dir).map_err(|e| format!("agent {id}: {e}"))?;
        let brief = std::fs::read_to_string(dir.join("brief.md"))
            .map_err(|_| format!("no such agent: {id}"))?;

        let entry = {
            let mut entries = self.lock();
            if let Some(e) = entries.iter().find(|e| e.id == id) {
                e.clone()
            } else {
                let e = AgentEntry {
                    route: crate::worker_routing::RouteRecord {
                        model: crate::agent::brief::front_matter_get(&brief, "model")
                            .filter(|s| s != "(inherit)"),
                        account: crate::agent::brief::front_matter_get(&brief, "account"),
                        source: crate::agent::brief::front_matter_get(&brief, "route_source"),
                        reason: crate::agent::brief::front_matter_get(&brief, "route_reason"),
                    },
                    id: id.to_string(),
                    pid: None,
                    transcript_start: None,
                    state,
                    started: Instant::now(),
                    // Adopted already terminal; its real duration belongs
                    // to the earlier process and is not known here.
                    finished: Some(Instant::now()),
                    dir: dir.clone(),
                };
                entries.push(e.clone());
                e
            }
        };
        // Full disk scan (not just this id): a joined run dir may already
        // hold other on-disk ids (e.g. a1..a3) that were never adopted —
        // `reserve` must still never reuse any of them.
        self.seed_counter_from_disk(&run_dir);
        self.counter.fetch_max(n, Ordering::SeqCst);
        self.write_run_pid_once(&run_dir);
        Ok(entry)
    }

    /// Wait for a concurrency permit; hold it while the child runs.
    pub async fn acquire_run(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .expect("agent semaphore never closed")
    }

    /// Acquire in one order throughout this run. Dropping a queued future
    /// releases any earlier permits, and a retry releases all of them before
    /// going through the queue again on its newly selected route.
    pub(crate) async fn acquire_worker(
        &self,
        account: Option<(&str, usize)>,
        frontier: Option<usize>,
    ) -> Vec<OwnedSemaphorePermit> {
        let mut permits = vec![self.acquire_run().await];
        if let Some((id, limit)) = account {
            let sem = self
                .account_semaphores
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(id.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(limit.clamp(1, Semaphore::MAX_PERMITS))))
                .clone();
            permits.push(
                sem.acquire_owned()
                    .await
                    .expect("agent semaphore never closed"),
            );
        }
        if let Some(limit) = frontier {
            let sem = self
                .frontier_semaphore
                .get_or_init(|| Arc::new(Semaphore::new(limit.clamp(1, Semaphore::MAX_PERMITS))));
            permits.push(
                sem.clone()
                    .acquire_owned()
                    .await
                    .expect("agent semaphore never closed"),
            );
        }
        permits
    }

    fn worker_ledger(&self) -> std::sync::MutexGuard<'_, WorkerLedger> {
        self.worker_ledger.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn record_worker_usage(
        &self,
        account: &str,
        model: &str,
        usage: &serde_json::Value,
    ) {
        let count = |key: &str| usage[key].as_u64().unwrap_or(0);
        let mut ledger = self.worker_ledger();
        let input = count("input_tokens");
        let output = count("output_tokens");
        ledger.total = ledger.total.saturating_add(input).saturating_add(output);
        let row = ledger
            .usage
            .entry((account.into(), model.into()))
            .or_default();
        row.input = row.input.saturating_add(input);
        row.output = row.output.saturating_add(output);
        row.cache_read = row.cache_read.saturating_add(count("cache_read_tokens"));
        row.cache_write = row.cache_write.saturating_add(count("cache_write_tokens"));
        drop(ledger);
        // One call per finished worker run (its whole-run usage envelope);
        // worker processes never write usage_daily themselves.
        crate::stats::outcome::add_usage_in_background(account, model, input, output, 1);
    }

    pub(crate) fn trip_account(&self, account: &str) {
        self.worker_ledger()
            .down_until
            .insert(account.into(), Instant::now() + AUTH_COOLDOWN);
    }

    /// Live (Running or Queued) workers routed to `account`/`model`: the
    /// load term of scored routing.
    pub(crate) fn running_on(&self, account: &str, model: &str) -> usize {
        self.lock()
            .iter()
            .filter(|e| matches!(e.state, AgentState::Running | AgentState::Queued))
            .filter(|e| {
                e.route.account.as_deref() == Some(account)
                    && e.route.model.as_deref() == Some(model)
            })
            .count()
    }

    pub(crate) fn account_down(&self, account: &str) -> bool {
        self.worker_ledger()
            .down_until
            .get(account)
            .is_some_and(|until| *until > Instant::now())
    }

    pub(crate) fn remaining_tokens(
        &self,
        budget: &BudgetSection,
        account: &str,
        model: &str,
    ) -> Option<u64> {
        let ledger = self.worker_ledger();
        let key = crate::worker_routing::model_label(account, model);
        let model_remaining = budget
            .per_model_tokens
            .as_ref()
            .and_then(|caps| caps.get(&key))
            .map(|cap| {
                cap.saturating_sub(
                    ledger
                        .usage
                        .get(&(account.into(), model.into()))
                        .copied()
                        .unwrap_or_default()
                        .total(),
                )
            });
        let run_remaining = budget
            .max_tokens_per_run
            .map(|cap| cap.saturating_sub(ledger.total));
        model_remaining.into_iter().chain(run_remaining).min()
    }

    pub(crate) fn worker_usage(&self, budget: &BudgetSection) -> WorkerUsage {
        let ledger = self.worker_ledger();
        let mut accounts = BTreeMap::new();
        let mut model_totals = BTreeMap::new();
        for ((account, model), row) in &ledger.usage {
            let usage = accounts
                .entry(account)
                .or_insert_with(|| WorkerAccountUsage {
                    account: account.clone(),
                    total: WorkerTokens::default(),
                    models: Vec::new(),
                });
            let sum = &mut usage.total;
            sum.input = sum.input.saturating_add(row.input);
            sum.output = sum.output.saturating_add(row.output);
            sum.cache_read = sum.cache_read.saturating_add(row.cache_read);
            sum.cache_write = sum.cache_write.saturating_add(row.cache_write);
            usage.models.push((model.clone(), *row));
            model_totals.insert(
                crate::worker_routing::model_label(account, model),
                row.total(),
            );
        }
        WorkerUsage {
            total: ledger.total,
            run_remaining: budget
                .max_tokens_per_run
                .map(|cap| cap.saturating_sub(ledger.total)),
            accounts: accounts.into_values().collect(),
            model_remaining: budget
                .per_model_tokens
                .iter()
                .flatten()
                .map(|(id, cap)| {
                    (
                        id.clone(),
                        cap.saturating_sub(model_totals.get(id).copied().unwrap_or(0)),
                    )
                })
                .collect(),
        }
    }

    /// Observe future selections only; archive adoption never publishes.
    pub(crate) fn subscribe_route_notices(&self) -> mpsc::UnboundedReceiver<WorkerRouteNotice> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.route_notices.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        rx
    }

    pub(crate) fn record_route(&self, id: &str, route: RouteRecord, routed: bool) {
        self.record_route_with_note(id, route, routed, None);
    }

    /// A redacted console-only diagnostic can take precedence over the
    /// archived reason, e.g. a fallback after a blocked route.
    pub(crate) fn record_route_with_note(
        &self,
        id: &str,
        route: RouteRecord,
        _routed: bool,
        note: Option<&str>,
    ) {
        if let Some(entry) = self.lock().iter_mut().find(|e| e.id == id) {
            let changed = entry.route.model.is_some();
            if route.model.is_some()
                && (entry.route.model != route.model || entry.route.account != route.account)
            {
                if let Some(tx) = self
                    .route_notices
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    let mut route = route.clone();
                    if let Some(note) = note {
                        route.reason = Some(note.into());
                    }
                    let _ = tx.send(WorkerRouteNotice {
                        id: id.into(),
                        route,
                        changed,
                    });
                }
            }
            entry.route = route;
        }
    }

    pub(crate) fn record_original_worktree(
        &self,
        id: &str,
        worktree: Option<crate::worktree::Worktree>,
    ) {
        self.original_worktrees
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.into(), worktree);
    }

    pub(crate) fn original_worktree(&self, id: &str) -> Option<Option<crate::worktree::Worktree>> {
        self.original_worktrees
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn clear_pid(&self, id: &str) {
        if let Some(e) = self.lock().iter_mut().find(|e| e.id == id) {
            e.pid = None;
        }
    }

    pub fn set_pid(&self, id: &str, pid: u32) {
        if let Some(e) = self.lock().iter_mut().find(|e| e.id == id) {
            e.pid = Some(pid);
        }
    }

    pub fn set_state(&self, id: &str, state: AgentState) {
        // A detached child finishes on its own and writes its own report;
        // whatever this process sees (dropped future, dead pipes) is not
        // its outcome.
        if self.is_detached(id) {
            return;
        }
        let (dir, route, first_terminal) = {
            let mut entries = self.lock();
            let Some(e) = entries.iter_mut().find(|e| e.id == id) else {
                return;
            };
            if state == AgentState::Running && e.state != state {
                e.transcript_start = match std::fs::metadata(e.dir.join("transcript.jsonl")) {
                    Ok(m) => Some(m.len()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(0),
                    Err(_) => None,
                };
            } else if state != AgentState::Running {
                e.transcript_start = None;
            }
            let first_terminal = state.is_terminal() && !e.state.is_terminal();
            e.state = state;
            if state.is_terminal() {
                e.finished.get_or_insert_with(Instant::now);
            } else {
                e.finished = None;
            }
            (e.dir.clone(), e.route.clone(), first_terminal)
        };
        if let Err(e) = archive::set_agent_state(&dir, state.as_str()) {
            crate::note!("nanopi: debug: set_agent_state({}): {e}", dir.display());
        }
        if state.is_terminal() {
            // Dropping it tells the caller the agent ended first.
            self.take_transfer(id);
        }
        if first_terminal {
            record_outcome_in_background(dir, route);
        }
    }

    pub fn snapshot(&self) -> Vec<AgentEntry> {
        self.lock().clone()
    }

    /// Q2a: let every Running child with a pid outlive this process. Each
    /// is marked detached (its `ChildGuard`, `kill_all` and `set_state`
    /// then leave it alone), sent SIGUSR1, and given up to
    /// `DETACH_ACK_WAIT` (all in parallel) to write `detached.ack`, which
    /// it does only after clearing PDEATHSIG. Then `<dir>/detached.json`
    /// is written. Blocking. Entries stay `Running`; no outcome recorded.
    pub fn detach_all(&self, session_id: &str) -> Vec<DetachedAgent> {
        #[cfg(not(unix))]
        {
            let _ = session_id;
            Vec::new()
        }
        #[cfg(unix)]
        {
            let picked: Vec<(String, u32, PathBuf)> = self
                .lock()
                .iter()
                .filter(|e| e.state == AgentState::Running)
                .filter_map(|e| e.pid.map(|p| (e.id.clone(), p, e.dir.clone())))
                .collect();
            let reattached = self
                .reattached
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            for (id, pid, dir) in &picked {
                self.detached
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.clone());
                // The worker stays with its model: a pending transfer must
                // neither interrupt it nor leave it paused.
                if self.take_transfer(id).is_some() {
                    crate::tool::agent_ctl::clear_pause_request(dir);
                }
                DETACHED_PGIDS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert_with(Default::default)
                    .insert(*pid);
                if !reattached.contains(id) {
                    let _ = std::fs::remove_file(dir.join(DETACHED_ACK));
                }
            }
            let deadline = Instant::now() + DETACH_ACK_WAIT;
            let mut signalled = vec![false; picked.len()];
            let mut acked = vec![false; picked.len()];
            loop {
                for (i, (_, pid, dir)) in picked.iter().enumerate() {
                    // SIGUSR1's default action is to terminate: signal only
                    // once the child has installed its handler.
                    if !signalled[i] && usr1_caught(*pid) {
                        // SAFETY: plain syscall.
                        unsafe {
                            libc::kill(*pid as libc::pid_t, libc::SIGUSR1);
                        }
                        signalled[i] = true;
                    }
                    acked[i] = acked[i] || dir.join(DETACHED_ACK).is_file();
                }
                if acked.iter().all(|a| *a) || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let at = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
            picked
                .into_iter()
                .zip(acked)
                .map(|((id, pid, dir), acked)| {
                    let label = read_label(&dir);
                    let record = serde_json::json!({
                        "session_id": session_id,
                        "agent_id": id,
                        "run_id": self.run_id,
                        "pid": pid,
                        "proc_start": proc_start(pid),
                        "detached_at": at,
                        "label": label,
                        "acked": acked,
                    });
                    let bytes = format!("{record:#}\n");
                    let path = dir.join(DETACHED_JSON);
                    if let Err(e) = crate::util::fsx::atomic_write_private(&path, bytes.as_bytes())
                    {
                        crate::note!("nanopi: debug: write {}: {e}", path.display());
                    }
                    DetachedAgent {
                        id,
                        label,
                        dir,
                        pid,
                        acked,
                    }
                })
                .collect()
        }
    }

    /// Q2c: track an agent an earlier nanopi process kept running at its
    /// quit (`prev_id` was its id there, e.g. `a3`). It gets an id that
    /// cannot clash with this run's `a<N>`: `p<N>` (next free `p<M>` if
    /// taken). `dir` stays in the old run, `pid` is kept, state Running.
    /// `/quit` stop and `kill_all` kill it like any child; a keep-quit
    /// detaches it again without waiting for a second ack.
    pub fn reattach(&self, prev_id: &str, dir: PathBuf, pid: u32) -> String {
        let mut entries = self.lock();
        if let Some(e) = entries.iter().find(|e| e.dir == dir) {
            return e.id.clone();
        }
        let taken = |id: &str| entries.iter().any(|e| e.id == id);
        let mut n = prev_id
            .trim_start_matches(['a', 'p'])
            .parse::<u64>()
            .unwrap_or(1)
            .max(1);
        while taken(&format!("p{n}")) {
            n += 1;
        }
        let id = format!("p{n}");
        let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap_or_default();
        entries.push(AgentEntry {
            route: crate::worker_routing::RouteRecord {
                model: crate::agent::brief::front_matter_get(&brief, "model")
                    .filter(|s| s != "(inherit)"),
                account: crate::agent::brief::front_matter_get(&brief, "account"),
                source: crate::agent::brief::front_matter_get(&brief, "route_source"),
                reason: crate::agent::brief::front_matter_get(&brief, "route_reason"),
            },
            id: id.clone(),
            pid: Some(pid),
            transcript_start: None,
            state: AgentState::Running,
            started: Instant::now(),
            finished: None,
            dir,
        });
        drop(entries);
        self.reattached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone());
        id
    }

    /// Q2c: a re-attached agent ended (its own process wrote the report
    /// and state): update the in-memory entry only.
    pub fn finish_reattached(&self, id: &str, state: AgentState) {
        if let Some(e) = self.lock().iter_mut().find(|e| e.id == id) {
            if !e.state.is_terminal() {
                e.state = state;
                e.finished.get_or_insert_with(Instant::now);
                e.pid = None;
            }
        }
    }

    /// Whether `id` was handed off by [`Self::detach_all`].
    pub fn is_detached(&self, id: &str) -> bool {
        self.detached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id)
    }

    fn detached_ids(&self) -> std::collections::HashSet<String> {
        self.detached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// SIGKILL the process group of every Running child (used on exit).
    pub fn kill_all(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let detached = self.detached_ids();
        let mut entries = self.lock();
        for e in entries.iter_mut() {
            if e.state == AgentState::Running {
                if detached.contains(&e.id) {
                    continue; // still running, now on its own
                }
                if let Some(pid) = e.pid {
                    kill_group(pid);
                }
                e.state = AgentState::Stopped;
                e.finished.get_or_insert_with(Instant::now);
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn store_outcome_for_test(dir: &Path, path: &Path, route: &RouteRecord) {
    store_outcome(dir, path, route);
}

/// Ask a worker to stop as Ctrl-C would, so it still reports its usage.
pub(crate) fn interrupt_group(pgid: u32) {
    #[cfg(unix)]
    if let Ok(pgid) = i32::try_from(pgid) {
        if pgid > 1 {
            // SAFETY: plain signal to a process group this process started.
            unsafe { libc::killpg(pgid, libc::SIGINT) };
        }
    }
    #[cfg(not(unix))]
    let _ = pgid;
}

/// How long an outcome writer, always off the async runtime, waits for a
/// locked store before it gives the row up.
const OUTCOME_STORE_WAIT: Duration = Duration::from_secs(5);

/// A capability transfer counts as a failure of the model it left. The row
/// has its own key, so the agent's final outcome (the last model's) is not
/// counted twice.
pub(crate) fn record_transfer_outcome(dir: &Path, account: &str, model: &str, n: usize) {
    if cfg!(test) && crate::paths::base_override().is_none() {
        return;
    }
    #[cfg(test)]
    if !crate::owns_test_home() {
        return;
    }
    let Some(path) = crate::stats::db_path() else {
        return;
    };
    let name = |p: Option<&Path>| {
        p.and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap_or_default();
    let plan = crate::agent::brief::load_plan(dir);
    let row = crate::stats::outcome::OutcomeRow {
        run: name(dir.parent()),
        agent: format!("{}#t{n}", name(Some(dir))),
        at: chrono::Utc::now().timestamp_millis(),
        account: account.into(),
        model: model.into(),
        difficulty: crate::agent::brief::front_matter_get(&brief, "difficulty").unwrap_or_default(),
        steps_total: plan.as_ref().map_or(0, |p| p.steps.len() as u32),
        steps_done: std::fs::read_dir(dir.join("steps")).map_or(0, |d| d.count() as u32),
        state: "transferred".into(),
        worktree_outcome: None,
        checks_failed: 0,
        stop_by: None,
        provider_fault: false,
        superseded_by: None,
        score: Some(0.0),
        turns: 0,
        tokens: 0,
        duration_ms: 0,
        cache_hits: 0,
        cache_input: 0,
        tag: plan.and_then(|p| p.tag().map(str::to_owned)),
    };
    // Off the async runtime: a locked database must not stall it.
    let writer = std::thread::spawn(move || {
        let written =
            crate::stats::tool_durations::Store::open_with_timeout(&path, OUTCOME_STORE_WAIT)
                .and_then(|mut store| store.record_outcome(&row));
        if let Err(e) = written {
            crate::note!("nanopi: debug: transfer outcome: {e}");
        }
    });
    // Tests read the row back right away.
    if cfg!(test) {
        let _ = writer.join();
    }
}

/// Parse the finished archive at `dir` (identity from the live `route` when
/// it is complete, else from the brief) and upsert its outcome row into the
/// store at `path`. Failures are debug notes only.
fn store_outcome(dir: &Path, path: &Path, route: &RouteRecord) {
    let Some(row) =
        crate::stats::outcome_archive::outcome_from_archive_with_route(dir, Some(route))
    else {
        crate::note!(
            "nanopi: debug: outcome: no terminal report in {}",
            dir.display()
        );
        return;
    };
    if cfg!(test) && !path.parent().is_some_and(|d| d.exists()) {
        return; // the scratch home it belonged to is already gone
    }
    match crate::stats::tool_durations::Store::open_with_timeout(path, OUTCOME_STORE_WAIT) {
        Ok(mut store) => {
            if let Err(e) = store.record_outcome(&row) {
                crate::note!(
                    "nanopi: debug: outcome record {}/{}: {e}",
                    row.run,
                    row.agent
                );
                return;
            }
            if let Some(home) = path.parent() {
                crate::stats::calibration::after_outcome(&store, home);
            }
        }
        Err(e) => crate::note!("nanopi: debug: outcome store: {e}"),
    }
}

/// v0.19: parse the finished archive and store its outcome row in
/// `stats.db` on a background thread. Never blocks the caller, never
/// panics; failures are debug notes only. Under `cfg(test)` nothing is
/// written unless `NANOPI_HOME`/`NANOPI_BASE` points somewhere explicit,
/// so tests never touch the real `~/.nanopi`.
fn record_outcome_in_background(dir: PathBuf, route: RouteRecord) {
    if cfg!(test) && crate::paths::base_override().is_none() {
        return;
    }
    // Tests: only the thread owning the scratch home may write into it.
    #[cfg(test)]
    if !crate::owns_test_home() {
        return;
    }
    // The store path is resolved here, before the thread starts: a lookup
    // inside the thread read whatever `$NANOPI_HOME` was by then (in tests,
    // the next test's scratch home) and wrote into that test's store.
    let Some(path) = crate::stats::db_path() else {
        crate::note!("nanopi: debug: outcome: cannot resolve stats.db");
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("outcome-record".into())
        .spawn(move || store_outcome(&dir, &path, &route));
    if let Err(e) = spawned {
        crate::note!("nanopi: debug: outcome thread: {e}");
    }
}

/// Parse a registry agent id (`a` + 1-19 ASCII digits, no leading zero)
/// into its numeric suffix. `None` for anything else, including path
/// traversal attempts like `"../x"`, `"a1/../a2"`, bare `"a"`, or a
/// non-`a`-prefixed name (T-04-06-01): the only place a model-supplied
/// id is turned into a path component, so this must reject before any
/// `Path::join`.
fn valid_agent_id(id: &str) -> Option<u64> {
    let rest = id.strip_prefix('a')?;
    if rest.is_empty() || rest.len() > 19 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if rest.len() > 1 && rest.as_bytes()[0] == b'0' {
        return None;
    }
    rest.parse::<u64>().ok()
}

use crate::util::fsx::create_private_dir;

/// SIGKILL a process group. ESRCH (already gone) is ignored. The pid-reuse
/// window between child exit and this call is accepted (research A1).
fn kill_group(pgid: u32) {
    #[cfg(unix)]
    {
        if pgid > 1 {
            // The `bash` tool starts every command in its OWN process group
            // (so a timeout can kill it without touching the worker). Those
            // groups are not `pgid`, and a SIGKILLed worker cannot clean them
            // up itself, so collect them from the live process tree first.
            // The child is still unreaped here, so the walk cannot start from
            // a recycled pid.
            #[cfg(target_os = "linux")]
            let nested = descendant_groups(pgid as libc::pid_t);
            // SAFETY: plain syscall; no memory is touched.
            unsafe {
                libc::killpg(pgid as libc::pid_t, libc::SIGKILL);
                #[cfg(target_os = "linux")]
                for g in nested {
                    libc::killpg(g, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
    }
}

/// Process groups, other than the root's own and ours, that live descendants
/// of `root` belong to. Linux only (`/proc`); empty when `/proc` is unreadable.
/// Best effort and racy by nature: a process that forks after the scan is
/// missed, and a descendant that changed group is attributed by its group at
/// scan time. Never returns 0, 1 or the caller's own group.
#[cfg(target_os = "linux")]
fn descendant_groups(root: libc::pid_t) -> Vec<libc::pid_t> {
    use std::collections::{HashMap, HashSet};
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    // pid -> (ppid, pgrp)
    let mut procs: HashMap<libc::pid_t, (libc::pid_t, libc::pid_t)> = HashMap::new();
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // "pid (comm) S ppid pgrp ..." — comm may contain spaces/parens.
        let Some(rest) = stat.rsplit_once(") ").map(|(_, r)| r) else {
            continue;
        };
        let mut f = rest.split_whitespace();
        let (Some(_state), Some(ppid), Some(pgrp)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if let (Ok(ppid), Ok(pgrp)) = (ppid.parse(), pgrp.parse()) {
            procs.insert(pid, (ppid, pgrp));
        }
    }
    let mut seen: HashSet<libc::pid_t> = HashSet::from([root]);
    let mut frontier = vec![root];
    let mut groups: HashSet<libc::pid_t> = HashSet::new();
    // SAFETY: getpgrp has no preconditions.
    let ours = unsafe { libc::getpgrp() };
    while let Some(parent) = frontier.pop() {
        for (&pid, &(ppid, pgrp)) in &procs {
            if ppid == parent && seen.insert(pid) {
                frontier.push(pid);
                if pgrp > 1 && pgrp != root && pgrp != ours {
                    groups.insert(pgrp);
                }
            }
        }
    }
    groups.into_iter().collect()
}

/// Whether `pid` has a SIGUSR1 handler installed (Linux: `SigCgt` in
/// `/proc/<pid>/status`). Elsewhere assumed true.
#[cfg(unix)]
fn usr1_caught(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
            return false;
        };
        status
            .lines()
            .find_map(|l| l.strip_prefix("SigCgt:"))
            .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
            .is_some_and(|m| m & (1 << (libc::SIGUSR1 - 1)) != 0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        true
    }
}

/// The agent's `label:` (else `name:`) from its `brief.md` front matter.
#[cfg(unix)]
fn read_label(dir: &Path) -> Option<String> {
    let b = std::fs::read_to_string(dir.join("brief.md")).ok()?;
    crate::agent::brief::front_matter_get(&b, "label")
        .or_else(|| crate::agent::brief::front_matter_get(&b, "name"))
        .filter(|l| !l.is_empty())
}

/// Start time of `pid` in clock ticks since boot (`/proc/<pid>/stat`
/// field 22): with the pid it identifies the process across pid reuse.
/// `None` off Linux or when unreadable.
pub fn proc_start(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Fields after "pid (comm) " start at field 3, so 22 is index 19.
        let rest = stat.rsplit_once(") ")?.1;
        rest.split_whitespace().nth(19)?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Kills the child's whole process group when dropped.
#[derive(Debug)]
pub struct ChildGuard {
    pgid: Option<u32>,
}

impl ChildGuard {
    /// `pgid` is the child's pid when spawned with `process_group(0)`.
    pub fn new(pgid: Option<u32>) -> Self {
        Self { pgid }
    }

    /// Disarm after the child has been reaped normally.
    pub fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            if take_detached_pgid(pgid) {
                return; // handed off by `detach_all`: it outlives us
            }
            kill_group(pgid);
        }
    }
}

static GLOBAL: OnceLock<Arc<AgentRegistry>> = OnceLock::new();

/// File a detached worker writes once it no longer dies with its parent.
pub const DETACHED_ACK: &str = "detached.ack";
/// Where a detached worker's stdout/stderr go once the parent's pipes die.
pub const DETACHED_LOG: &str = "detached.log";
/// Parent-side record of a detach (Q2b/Q2c read it to reattach).
pub const DETACHED_JSON: &str = "detached.json";

/// Child side of a detach (Q2a), run once on SIGUSR1: clear PDEATHSIG,
/// ignore SIGHUP, point fd 1/2 at `<dir>/detached.log` (so later prints
/// cannot hit EPIPE), then write `<dir>/detached.ack`. Not for use inside
/// a signal handler (it does file I/O).
#[cfg(unix)]
pub fn detach_self(dir: Option<&Path>) {
    // SAFETY: plain syscalls; no memory is shared with Rust code.
    unsafe {
        #[cfg(target_os = "linux")]
        libc::prctl(libc::PR_SET_PDEATHSIG, 0 as libc::c_ulong, 0, 0, 0);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let Some(dir) = dir else { return };
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    if let Ok(log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join(DETACHED_LOG))
    {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // SAFETY: both fds are valid; dup2 atomically replaces 1 and 2.
        unsafe {
            libc::dup2(log.as_raw_fd(), 1);
            libc::dup2(log.as_raw_fd(), 2);
        }
    }
    let ack = format!("{}\n", std::process::id());
    let _ = crate::util::fsx::atomic_write_private(&dir.join(DETACHED_ACK), ack.as_bytes());
}

/// Install the process-wide registry (first call wins).
pub fn set_global(reg: Arc<AgentRegistry>) {
    let _ = GLOBAL.set(reg);
}

#[cfg(test)]
thread_local! {
    /// Stands in for the process-wide registry on this test's thread.
    pub(crate) static TEST_GLOBAL: std::cell::RefCell<Option<Arc<AgentRegistry>>> =
        const { std::cell::RefCell::new(None) };
}

/// Process-wide registry, if one was installed (for exit-time kill_all).
pub fn global() -> Option<Arc<AgentRegistry>> {
    #[cfg(test)]
    if let Some(reg) = TEST_GLOBAL.with_borrow(Clone::clone) {
        return Some(reg);
    }
    GLOBAL.get().cloned()
}

/// Kill every agent child of the process-wide registry, if one exists.
pub fn kill_all_global() {
    if let Some(reg) = global() {
        reg.kill_all();
    }
}

#[cfg(test)]
mod tests;
