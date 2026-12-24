//! Move a dispatched agent to another model with its context unchanged
//! (`agent_transfer` and `/agents transfer`).
//!
//! A live agent is handed over inside its own dispatch task (`attempt_loop`),
//! so whoever waits for it (a foreground call, a chain, a batch) gets the
//! final result from the new model and nothing is finalized in between. An
//! ended agent is continued under the new route. The switch is recorded by the
//! parent in `tools.json`; continuation follows only that record.

use super::*;
use crate::session::SessionEntry;
use tokio::sync::oneshot;

/// Transfers allowed per agent, failed launches included.
pub(crate) const MAX_TRANSFERS: usize = 3;

/// How long a live worker gets to acknowledge the pause request, then to
/// exit after the interrupt, before its process group is killed.
#[cfg(not(test))]
const PAUSE_WAIT: Duration = Duration::from_secs(10);
#[cfg(test)]
const PAUSE_WAIT: Duration = Duration::from_millis(300);
#[cfg(not(test))]
const EXIT_WAIT: Duration = Duration::from_secs(3);
#[cfg(test)]
const EXIT_WAIT: Duration = Duration::from_millis(300);
const POLL: Duration = Duration::from_millis(20);

/// Why an agent is being moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferReason {
    Capability,
    Billing,
    Network,
    Other,
}

impl TransferReason {
    pub(crate) const NAMES: [&'static str; 4] = ["capability", "billing", "network", "other"];

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "capability" => Some(Self::Capability),
            "billing" => Some(Self::Billing),
            "network" => Some(Self::Network),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Capability => "capability",
            Self::Billing => "billing",
            Self::Network => "network",
            Self::Other => "other",
        }
    }
}

/// One parent-recorded route switch, stored in `tools.json`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct TransferRecord {
    pub(crate) from_account: String,
    pub(crate) from_model: String,
    pub(crate) from_base_url: String,
    pub(crate) to_account: String,
    pub(crate) to_model: String,
    pub(crate) to_base_url: String,
    pub(crate) reason: String,
    pub(crate) at: String,
}

impl TransferRecord {
    pub(crate) fn summary(&self) -> String {
        format!(
            "{} → {} ({})",
            crate::worker_routing::model_label(&self.from_account, &self.from_model),
            crate::worker_routing::model_label(&self.to_account, &self.to_model),
            self.reason
        )
    }
}

/// The transfers recorded for the agent in `dir`, oldest first.
pub(crate) fn transfer_records(dir: &Path) -> Vec<TransferRecord> {
    std::fs::read(dir.join(TOOLS_RECORD))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| serde_json::from_value(v.get("transfers")?.clone()).ok())
        .unwrap_or_default()
}

fn check_limit(records: &[TransferRecord]) -> Result<(), String> {
    if records.len() >= MAX_TRANSFERS {
        return Err(format!("it was already transferred {MAX_TRANSFERS} times"));
    }
    Ok(())
}

/// Present only while [`record_switch`] writes: what the files held before.
const SWITCH_JOURNAL: &str = "transfer.journal.json";

/// Held while a switch is recorded or undone, so this process never undoes
/// a switch it is still writing.
static SWITCH_LOCK: Mutex<()> = Mutex::new(());

#[derive(serde::Serialize, serde::Deserialize)]
struct SwitchJournal {
    pid: u32,
    proc_start: Option<u64>,
    brief: String,
    tools: String,
    transcript_len: u64,
}

/// Put back what an unfinished [`record_switch`] changed, whether it failed
/// or its process died halfway. Does nothing without a journal.
pub(crate) fn undo_switch(dir: &Path) -> Result<(), String> {
    let _guard = SWITCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    undo_switch_locked(dir)
}

fn undo_switch_locked(dir: &Path) -> Result<(), String> {
    let path = dir.join(SWITCH_JOURNAL);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot read the unfinished transfer: {e}")),
    };
    let old: SwitchJournal = serde_json::from_slice(&bytes)
        .map_err(|e| format!("the unfinished transfer record is invalid: {e}"))?;
    if old.pid != std::process::id()
        && old.proc_start.is_some()
        && crate::agent_registry::proc_start(old.pid) == old.proc_start
    {
        return Err("another nanopi process is recording a transfer".into());
    }
    (|| {
        write_private(&dir.join("brief.md"), &old.brief)?;
        write_private(&dir.join(TOOLS_RECORD), &old.tools)?;
        let transcript = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("transcript.jsonl"))?;
        if transcript.metadata()?.len() > old.transcript_len {
            transcript.set_len(old.transcript_len)?;
        }
        std::fs::remove_file(&path)
    })()
    .map_err(|e: std::io::Error| format!("cannot undo the unfinished transfer: {e}"))
}

#[cfg(test)]
thread_local! {
    /// Fail `record_switch` after this write; `true` dies without the undo.
    pub(super) static FAIL_AT: std::cell::Cell<Option<(u32, bool)>> =
        const { std::cell::Cell::new(None) };
}

fn fail_point(_write: u32) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_AT.get().is_some_and(|(at, _)| at == _write) {
        return Err(std::io::Error::other("simulated"));
    }
    Ok(())
}

/// The target of a transfer as `prepare_continue_with_channel` needs it.
pub(super) struct Target {
    pub(super) endpoint: ResolvedEndpoint,
    /// The agent's task is still running: no round lease of its own.
    pub(super) live: bool,
}

/// Parse a transcript, ignoring an unterminated last line (a live or killed
/// worker may be in the middle of writing it).
pub(super) fn read_transcript(
    path: &Path,
) -> Result<(crate::session::SessionHeader, Vec<SessionEntry>), ()> {
    let mut bytes = std::fs::read(path).map_err(|_| ())?;
    let end = bytes.iter().rposition(|&b| b == b'\n').ok_or(())? + 1;
    bytes.truncate(end);
    let (header, entries) =
        crate::session::parse_session(path, std::io::Cursor::new(bytes)).map_err(|_| ())?;
    Ok((header, entries.into_iter().map(|(_, e)| e).collect()))
}

/// Whether the transcript's endpoint is explained: it either is the recorded
/// route, or it leads there through exactly the parent-recorded transfers,
/// each marked by a matching `ModelChange`. `base_url` is `None` when the
/// recorded route can no longer be resolved (only a transfer allows that).
pub(super) fn route_explained(
    records: &[TransferRecord],
    header: &crate::session::SessionHeader,
    entries: &[SessionEntry],
    model: &str,
    base_url: Option<&str>,
) -> bool {
    let changes: Vec<(&str, &str)> = entries
        .iter()
        .filter_map(|e| match e {
            SessionEntry::ModelChange { from, to, .. } => Some((from.as_str(), to.as_str())),
            _ => None,
        })
        .collect();
    let recorded: Vec<(&str, &str)> = records
        .iter()
        .map(|r| (r.from_model.as_str(), r.to_model.as_str()))
        .collect();
    if changes != recorded {
        return false;
    }
    let (Some(first), Some(last)) = (records.first(), records.last()) else {
        return header.model == model && base_url.is_none_or(|b| header.base_url == b);
    };
    header.model == first.from_model
        && header.base_url == first.from_base_url
        && records.windows(2).all(|w| {
            w[0].to_account == w[1].from_account
                && w[0].to_model == w[1].from_model
                && w[0].to_base_url == w[1].from_base_url
        })
        && last.to_model == model
        && base_url.is_none_or(|b| last.to_base_url == b)
}

/// What a pending transfer asks the dispatch task to do to a live worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TransferStage {
    /// Let it reach its pause.
    Pause,
    /// Interrupt it, so it still reports its usage.
    Interrupt,
    /// It ignored both: kill its process group.
    Kill,
}

/// A transfer waiting for the agent's own dispatch task to apply it.
pub(crate) struct PendingTransfer {
    pub(super) seq: u64,
    pub(crate) stage: TransferStage,
    pub(super) switch: Switch,
    pub(super) done: oneshot::Sender<Result<(), String>>,
}

impl PendingTransfer {
    pub(crate) fn new(seq: u64, switch: Switch, done: oneshot::Sender<Result<(), String>>) -> Self {
        Self {
            seq,
            stage: TransferStage::Pause,
            switch,
            done,
        }
    }

    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }
}

/// Everything needed to write the switch and launch the new route.
pub(crate) struct Switch {
    /// Account and model the gates were checked against.
    from: (String, String),
    endpoint: ResolvedEndpoint,
    plan: WorkerPlan,
    reason: TransferReason,
    message: Option<String>,
    from_base_url: Option<String>,
}

/// What a started transfer reports back.
pub(crate) struct Started {
    pub(crate) from: String,
    pub(crate) to: String,
    /// `Some` for a live agent: resolves when the new model takes over.
    pub(crate) done: Option<oneshot::Receiver<Result<(), String>>>,
}

/// The one entry point of the tool and the command. Every refusal happens
/// before the agent is touched.
pub(crate) fn transfer_agent(
    reg: &Arc<AgentRegistry>,
    id: &str,
    reason: TransferReason,
    model: Option<&str>,
    message: Option<&str>,
    cwd: &Path,
) -> Result<Started, String> {
    let mut l = AgentTool::new().launcher();
    l.registry = reg.clone();
    transfer_with(
        &l,
        id,
        reason,
        model,
        message,
        cwd,
        #[cfg(unix)]
        crate::mcp::ipc::global(),
    )
}

pub(super) fn transfer_with(
    l: &Launcher,
    id: &str,
    reason: TransferReason,
    model: Option<&str>,
    message: Option<&str>,
    cwd: &Path,
    #[cfg(unix)] server: Option<Arc<crate::mcp::ipc::IpcServer>>,
) -> Result<Started, String> {
    let reg = &l.registry;
    let refuse = |why: String| format!("Cannot transfer agent {id}: {why}");
    let entry = match reg.snapshot().into_iter().find(|e| e.id == id) {
        Some(e) => e,
        None => reg
            .adopt_from_disk(&crate::paths::project_agents_dir(cwd), id)
            .map_err(refuse)?,
    };
    if entry
        .dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        != Some(reg.run_id())
    {
        return Err(refuse("it belongs to another run".into()));
    }
    if reg.is_detached(id) {
        return Err(refuse("its worker is detached from this process".into()));
    }
    let dir = entry.dir.clone();
    if entry.state.is_terminal() {
        undo_switch(&dir).map_err(refuse)?;
    }
    let records = transfer_records(&dir);
    check_limit(&records).map_err(refuse)?;
    let brief = std::fs::read_to_string(dir.join("brief.md"))
        .map_err(|_| refuse("original brief unavailable".into()))?;
    let front = |key: &str| {
        crate::agent::brief::front_matter_get(&brief, key)
            .filter(|s| !s.is_empty() && s != "(inherit)")
    };
    let (Some(account), Some(current)) = (
        entry.route.account.clone().or_else(|| front("account")),
        entry.route.model.clone().or_else(|| front("model")),
    ) else {
        return Err(refuse("original account/model not recorded".into()));
    };
    let (_, transcript) = read_transcript(&dir.join("transcript.jsonl")).map_err(|_| {
        refuse("it has no readable transcript yet, so there is no context to move".into())
    })?;
    let original = dir
        .ancestors()
        .nth(4)
        .and_then(|p| p.canonicalize().ok())
        .ok_or_else(|| refuse("original project directory unavailable".into()))?;
    let (tokens, images) = crate::agent::loop_::transcript_needs(&transcript);
    let needs = BriefNeeds {
        vision: images,
        estimated_tokens: tokens.saturating_add((brief.len() as u64).div_ceil(4)),
    };
    let endpoint = choose_target(
        l,
        &dir,
        &original,
        (&account, &current),
        reason,
        model,
        needs,
        front("difficulty").as_deref(),
    )
    .map_err(refuse)?;
    let live = !entry.state.is_terminal();
    let from = crate::worker_routing::model_label(&account, &current);
    let to = crate::worker_routing::model_label(&endpoint.account_id, &endpoint.model);
    let from_base_url = old_base_url(l, &account, &current);
    let target = Target {
        endpoint: endpoint.clone(),
        live,
    };
    let mut prepared = prepare_continue_with_channel(
        l,
        id,
        &dir,
        Some(&target),
        #[cfg(unix)]
        server,
    )?;
    let Some(plan) = prepared.plan.clone() else {
        return Err(refuse("no worker plan for the new route".into()));
    };
    let switch = Switch {
        from: (account, current),
        endpoint,
        plan,
        reason,
        message: message.map(str::to_string),
        from_base_url,
    };
    if live {
        let (done, rx) = oneshot::channel();
        let seq = reg.offer_transfer(id, switch, done).map_err(refuse)?;
        tokio::spawn(interrupt_worker(Arc::clone(reg), id.to_string(), dir, seq));
        return Ok(Started {
            from,
            to,
            done: Some(rx),
        });
    }
    // Atomic claim: of two concurrent transfers only one gets past this.
    reg.reactivate(id).map_err(refuse)?;
    match record_switch(reg, id, &dir, &switch) {
        Ok(route) => reg.record_route(id, route, true),
        Err(e) => {
            reg.set_state(id, entry.state);
            return Err(refuse(e));
        }
    }
    prepared.command = switch.plan.command(
        &switch.endpoint,
        &dir,
        prepared
            .worktree
            .as_ref()
            .map_or(original.as_path(), |w| w.path.as_path()),
        id,
        reg.remaining_tokens(
            &l.spec.budget,
            &switch.endpoint.account_id,
            &switch.endpoint.model,
        ),
    );
    spawn_continue_background(reg, prepared);
    Ok(Started {
        from,
        to,
        done: None,
    })
}

/// The recorded route's base URL, when it can still be resolved.
pub(super) fn old_base_url(l: &Launcher, account: &str, model: &str) -> Option<String> {
    let parent = l.spec.parent.as_ref()?;
    if parent.account_id == account && parent.model == model {
        return Some(parent.base_url.clone());
    }
    let routing = l.spec.routing.as_ref()?;
    let m = routing.metadata(account, model)?;
    routing
        .endpoint(parent, m, |k| std::env::var(k).ok())
        .ok()
        .map(|ep| ep.base_url)
}

/// Pick the new route and pass it through every gate of a fresh dispatch.
/// No idle-rotation slot is used.
#[allow(clippy::too_many_arguments)]
fn choose_target(
    l: &Launcher,
    dir: &Path,
    cwd: &Path,
    (account, model): (&str, &str),
    reason: TransferReason,
    requested: Option<&str>,
    needs: BriefNeeds,
    difficulty: Option<&str>,
) -> Result<ResolvedEndpoint, String> {
    let (Some(routing), Some(parent)) = (&l.spec.routing, &l.spec.parent) else {
        return Err("no worker pool is configured, so there is no other model".into());
    };
    let additional = crate::config::project_worker_pool(cwd)?;
    let additional = additional.as_ref();
    let plan = crate::agent::brief::load_plan(dir);
    // The plan says why the task is rated so; the brief's recorded value
    // still counts when there is no plan to read.
    let mut task = dispatch_difficulty(plan.as_ref());
    if let Some(recorded) = difficulty.and_then(Difficulty::parse) {
        if recorded > task.effective() {
            // Keep the real step count; only the rating itself is higher.
            task.declared = Some(recorded);
        }
    }
    let difficulty = task.effective();
    let gate = |m: &WorkerModel| -> Result<ResolvedEndpoint, String> {
        if let Some(block) = worker_block(&l.registry, &l.spec, &m.account, &m.model) {
            return Err(format!("{}: {block}", m.id));
        }
        routing
            .endpoint(parent, m, |k| std::env::var(k).ok())
            .map_err(|_| format!("{}: endpoint unavailable", m.id))
    };
    let is_current = |m: &WorkerModel| m.account == account && m.model == model;
    if let Some(raw) = requested {
        let allowed: Vec<&WorkerModel> = routing
            .models
            .iter()
            .filter(|m| routing.allows(m, additional))
            .collect();
        let found = allowed.iter().find(|m| m.id == raw).or_else(|| {
            let mut bare = allowed.iter().filter(|m| m.model == raw);
            bare.next().filter(|_| bare.next().is_none())
        });
        let Some(m) = found else {
            let ids: Vec<&str> = allowed.iter().map(|m| m.id.as_str()).collect();
            return Err(format!(
                "model {raw} is not in the active worker pool. Allowed models: {}",
                ids.join(", ")
            ));
        };
        if is_current(m) {
            return Err(format!("it already runs on {}", m.id));
        }
        if m.max_difficulty < difficulty {
            return Err(crate::worker_routing::pinned_difficulty_error(
                &m.id,
                m.max_difficulty,
                task,
            ));
        }
        needs.check_pinned(m)?;
        needs.context_gate(m)?;
        return gate(m);
    }
    let mut excluded = Vec::new();
    let mut candidates = Vec::new();
    for m in routing.eligible(additional, difficulty) {
        if is_current(m) || (reason == TransferReason::Billing && m.account == account) {
            continue;
        }
        match needs.check(m).and_then(|()| gate(m).map(|_| ())) {
            Ok(()) => candidates.push(m),
            Err(e) => excluded.push(e),
        }
    }
    let now = chrono::Utc::now().timestamp_millis();
    let tag = plan.as_ref().and_then(|p| p.tag());
    let scored = routing.score_tagged_with_idle(
        &candidates,
        difficulty,
        &routing.latency(),
        &crate::worker_routing::load_outcomes(now).unwrap_or_default(),
        tag,
        &crate::worker_routing::network_stats(now).unwrap_or_default(),
        None,
        now,
        |m| {
            let cap = l
                .spec
                .account_limits
                .get(&m.account)
                .copied()
                .filter(|&n| n > 0)
                .unwrap_or(4);
            (l.registry.running_on(&m.account, &m.model) as f64 / cap as f64).min(1.0)
        },
    );
    scored
        .first()
        .and_then(|s| candidates.iter().find(|m| m.id == s.id))
        .ok_or_else(|| {
            if excluded.is_empty() {
                "no other model in the worker pool can take this task".to_string()
            } else {
                format!("no eligible target model: {}", excluded.join("; "))
            }
        })
        .and_then(|m| gate(m))
}

/// Ask a live worker to pause at a safe boundary, then have its own task
/// interrupt it (so it reports its usage) and finally kill its process group.
/// Only that task signals: it holds the unreaped child, so the pid is its own.
async fn interrupt_worker(reg: Arc<AgentRegistry>, id: String, dir: PathBuf, seq: u64) {
    let pid = |reg: &AgentRegistry| reg.snapshot().into_iter().find(|e| e.id == id)?.pid;
    // No process yet (queued, or cooling down): the dispatch task applies
    // the transfer itself before it spawns again.
    let (worker, since) = loop {
        if !reg.transfer_is(&id, seq) {
            return;
        }
        if let Some(p) = pid(&reg) {
            break (p, Instant::now());
        }
        tokio::time::sleep(POLL).await;
    };
    crate::tool::agent_ctl::request_pause(&dir);
    if !reg.transfer_is(&id, seq) {
        // Taken meanwhile: the next worker must not find the request.
        crate::tool::agent_ctl::clear_pause_markers(&dir);
        return;
    }
    while since.elapsed() < PAUSE_WAIT && !dir.join("pause.ack").exists() {
        if !reg.transfer_is(&id, seq) {
            return;
        }
        tokio::time::sleep(POLL).await;
    }
    if !reg.transfer_is(&id, seq) || pid(&reg) != Some(worker) {
        return;
    }
    reg.advance_transfer(&id, seq, TransferStage::Interrupt);
    let since = Instant::now();
    while since.elapsed() < EXIT_WAIT {
        if !reg.transfer_is(&id, seq) {
            return;
        }
        tokio::time::sleep(POLL).await;
    }
    reg.advance_transfer(&id, seq, TransferStage::Kill);
}

/// Resolves once a transfer is pending and has reached `stage`.
pub(super) async fn transfer_signal(reg: &AgentRegistry, id: &str, stage: TransferStage) {
    loop {
        if reg
            .pending_transfer_stage(id)
            .is_some_and(|reached| reached >= stage)
        {
            return;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Apply a pending transfer inside the dispatch task, with no worker process
/// running. Returns whether the run now uses the new route.
#[allow(clippy::too_many_arguments)]
pub(super) fn hand_over(
    reg: &AgentRegistry,
    id: &str,
    dir: &Path,
    pending: PendingTransfer,
    endpoint: &mut Option<ResolvedEndpoint>,
    plan: &mut Option<WorkerPlan>,
    notes: &mut Vec<String>,
) -> bool {
    crate::tool::agent_ctl::clear_pause_markers(dir);
    let switch = pending.switch;
    match record_switch(reg, id, dir, &switch) {
        Ok(route) => {
            if let Some(last) = transfer_records(dir).last() {
                notes.push(format!("transferred: {}", last.summary()));
            }
            archive_attempt_report(dir, "transferred");
            reg.record_route(id, route, true);
            *endpoint = Some(switch.endpoint);
            *plan = Some(switch.plan);
            let _ = pending.done.send(Ok(()));
            true
        }
        Err(e) => {
            notes.push(format!("transfer failed: {e}"));
            let _ = pending.done.send(Err(e));
            false
        }
    }
}

/// Record the switch: brief and `tools.json` (the parent's authorisation),
/// the `ModelChange` in the transcript, the amendment for the new model, the
/// event, and for a capability transfer the old model's failed outcome. The
/// file changes happen together or not at all (see [`undo_switch`]).
fn record_switch(
    reg: &AgentRegistry,
    id: &str,
    dir: &Path,
    switch: &Switch,
) -> Result<RouteRecord, String> {
    let io = |what: &str, e: std::io::Error| format!("cannot {what}: {e}");
    let transcript = dir.join("transcript.jsonl");
    let _guard = SWITCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    undo_switch_locked(dir)?;
    drop_partial_line(&transcript).map_err(|e| io("repair the transcript", e))?;
    let (header, entries) =
        read_transcript(&transcript).map_err(|_| "transcript is unreadable".to_string())?;
    let entry = reg
        .snapshot()
        .into_iter()
        .find(|e| e.id == id)
        .ok_or_else(|| "agent disappeared".to_string())?;
    let mut records = transfer_records(dir);
    // Checked again here: another transfer may have been applied since.
    check_limit(&records)?;
    let brief_path = dir.join("brief.md");
    let brief = std::fs::read_to_string(&brief_path).map_err(|e| io("read the brief", e))?;
    let front = |key: &str| crate::agent::brief::front_matter_get(&brief, key);
    let from_account = entry
        .route
        .account
        .or_else(|| front("account"))
        .unwrap_or_default();
    let from_model = entry
        .route
        .model
        .or_else(|| front("model"))
        .unwrap_or_default();
    if (from_account.as_str(), from_model.as_str()) != (&*switch.from.0, &*switch.from.1) {
        return Err("it was moved to another model meanwhile; transfer it again".into());
    }
    let front_stop = front("stop_by").is_some();
    let from_base_url = records
        .last()
        .map(|r| r.to_base_url.clone())
        .unwrap_or_else(|| header.base_url.clone());
    if switch
        .from_base_url
        .as_ref()
        .is_some_and(|b| *b != from_base_url)
    {
        return Err("the transcript endpoint does not match the recorded route".into());
    }
    let to = &switch.endpoint;
    records.push(TransferRecord {
        from_account: from_account.clone(),
        from_model: from_model.clone(),
        from_base_url,
        to_account: to.account_id.clone(),
        to_model: to.model.clone(),
        to_base_url: to.base_url.clone(),
        reason: switch.reason.as_str().into(),
        at: crate::util::time::now_iso8601(),
    });
    let route = RouteRecord {
        account: Some(to.account_id.clone()),
        model: Some(to.model.clone()),
        source: Some("transfer".into()),
        reason: records.last().map(TransferRecord::summary),
    };
    let tools_path = dir.join(TOOLS_RECORD);
    let mut text = format!(
        "You are a new model ({}) continuing this task from the transcript above; the previous \
         model was replaced ({}). Do not redo finished steps. A command may have been \
         interrupted: check the tree for its effect before repeating it.",
        to.model,
        switch.reason.as_str()
    );
    if let Some(m) = switch.message.as_deref().filter(|m| !m.trim().is_empty()) {
        text.push_str("\n\n");
        text.push_str(m);
    }
    let journal = SwitchJournal {
        pid: std::process::id(),
        proc_start: crate::agent_registry::proc_start(std::process::id()),
        tools: std::fs::read_to_string(&tools_path).map_err(|e| io("read tools.json", e))?,
        transcript_len: std::fs::metadata(&transcript)
            .map_err(|e| io("read the transcript", e))?
            .len(),
        brief,
    };
    write_private(&dir.join(SWITCH_JOURNAL), &json!(journal).to_string())
        .map_err(|e| io("record the transfer", e))?;
    let written = (|| -> std::io::Result<()> {
        let mut previous = to.clone();
        previous.account_id = from_account.clone();
        previous.model = from_model.clone();
        persist_fallback_route(dir, &route, &previous)?;
        fail_point(1)?;
        let mut data: Value = serde_json::from_slice(&std::fs::read(&tools_path)?)?;
        data["transfers"] = json!(records);
        write_private(&tools_path, &data.to_string())?;
        fail_point(2)?;
        let append = |e: &SessionEntry| {
            crate::session::append_entry(&transcript, e).map_err(std::io::Error::other)
        };
        for call in interrupted_calls(&entries) {
            append(&SessionEntry::ToolResult {
                tool_call_id: call,
                timestamp: crate::util::time::now_iso8601(),
                content: "Interrupted by a model transfer before a result was recorded. The \
                          outcome is UNKNOWN: check the current state before acting."
                    .into(),
                is_error: true,
                images: Vec::new(),
            })?;
        }
        append(&SessionEntry::ModelChange {
            timestamp: crate::util::time::now_iso8601(),
            from: from_model.clone(),
            to: to.model.clone(),
        })?;
        fail_point(3)?;
        crate::agent::brief::append_next_amendment(&brief_path, &text)?;
        fail_point(4)?;
        // The commit point: from here on the switch stands.
        std::fs::remove_file(dir.join(SWITCH_JOURNAL))
    })();
    if let Err(e) = written {
        #[cfg(test)]
        if FAIL_AT.get().is_some_and(|(_, crash)| crash) {
            return Err(io("record the transfer", e));
        }
        let undone = undo_switch_locked(dir);
        return Err(match undone {
            Ok(()) => io("record the transfer", e),
            Err(u) => format!("{}; {u}", io("record the transfer", e)),
        });
    }
    // A stop before the transfer must not score the new model's run.
    if front_stop {
        let _ = crate::agent::brief::update_front_matter(dir, &[("stop_by", "")]);
    }
    let _ = crate::agent::worker_events::append_transfer(
        dir,
        &crate::agent::worker_events::Event {
            diag: Default::default(),
            at: crate::util::time::now_millis(),
            kind: crate::agent::worker_events::Kind::Transfer,
            category: None,
            count: Some(records.len() as u32),
            wait_secs: None,
            attempt: None,
        },
        &crate::worker_routing::model_label(&from_account, &from_model),
        &crate::worker_routing::model_label(&to.account_id, &to.model),
        switch.reason.as_str(),
    );
    if switch.reason == TransferReason::Capability {
        crate::agent_registry::record_transfer_outcome(
            dir,
            &from_account,
            &from_model,
            records.len(),
        );
    }
    Ok(route)
}

/// Calls with no result at the end of the transcript. An unanswered call with
/// a later message is left to the session loader, which places its stand-in
/// result next to the call.
fn interrupted_calls(entries: &[SessionEntry]) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    for entry in entries {
        match entry {
            SessionEntry::Message { .. } => open.clear(),
            SessionEntry::ToolCall { id, .. } => open.push(id.clone()),
            SessionEntry::ToolResult { tool_call_id, .. } => open.retain(|c| c != tool_call_id),
            _ => {}
        }
    }
    open
}

/// A killed worker may leave half a line; no later append may follow it.
fn drop_partial_line(path: &Path) -> std::io::Result<()> {
    let bytes = std::fs::read(path)?;
    if bytes.is_empty() || bytes.ends_with(b"\n") {
        return Ok(());
    }
    let start = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    if serde_json::from_slice::<SessionEntry>(&bytes[start..]).is_ok() {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
        file.write_all(b"\n")
    } else {
        file.set_len(start as u64)
    }
}

/// The one next-step line a finished worker's report may carry: moving it
/// after a provider failure ([`transfer_hint`]), or else, after a capability
/// failure, splitting the remainder (moving it once it was itself a redo).
pub(super) fn failure_hint(
    id: &str,
    dir: &Path,
    status: &str,
    kind: Option<ErrorKind>,
    endpoint: Option<&ResolvedEndpoint>,
) -> Option<String> {
    let moved = kind
        .zip(endpoint)
        .and_then(|(kind, ep)| transfer_hint(id, dir, kind, ep));
    if moved.is_some() {
        return moved;
    }
    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap_or_default();
    let front = |key| crate::agent::brief::front_matter_get(&brief, key);
    if front("stop_by").as_deref() == Some("user") {
        return None;
    }
    let unsubmitted = || {
        crate::agent::brief::load_plan(dir).is_some_and(|p| {
            let done = crate::agent::brief::submitted_steps(dir, p.steps.len());
            (done.count_ones() as usize) < p.steps.len()
        })
    };
    let provider_fault = || {
        kind.is_some_and(|k| k != ErrorKind::Other)
            || crate::stats::outcome_archive::had_provider_failure(dir)
    };
    let incapable = match status {
        "limit_reached" => true,
        "completed" => !provider_fault() && unsubmitted(),
        // A worker that never started has shown nothing about its ability.
        "failed" => !provider_fault() && worked(dir) && unsubmitted(),
        _ => false,
    };
    if !incapable {
        return None;
    }
    Some(if front("supersedes").is_some_and(|v| !v.is_empty()) {
        format!(
            "This agent already redid another one and did not finish either. Move it to a \
             stronger model: agent_transfer {{\"id\": \"{id}\", \"reason\": \"{}\"}}. Nothing \
             was transferred automatically.",
            TransferReason::Capability.as_str()
        )
    } else {
        format!(
            "Check the tree, then split the remaining steps into smaller tasks and redispatch \
             them with \"supersedes\": \"{id}\". Nothing was redispatched automatically."
        )
    })
}

fn worked(dir: &Path) -> bool {
    std::fs::metadata(dir.join("transcript.jsonl")).is_ok_and(|m| m.len() > 0)
}

/// The provider case: a billing, authentication or connection failure after
/// work was done.
fn transfer_hint(
    id: &str,
    dir: &Path,
    kind: ErrorKind,
    endpoint: &ResolvedEndpoint,
) -> Option<String> {
    let reason = match kind {
        ErrorKind::Billing => TransferReason::Billing,
        ErrorKind::Auth => TransferReason::Other,
        ErrorKind::Network | ErrorKind::Connect => TransferReason::Network,
        _ => return None,
    };
    (worked(dir) && replay_check(dir, endpoint).is_err()).then(|| {
        format!(
            "This agent did work before it failed. It can be moved to another model with its \
             context: agent_transfer {{\"id\": \"{id}\", \"reason\": \"{}\"}} (or /agents \
             transfer {id}). Nothing was transferred automatically.",
            reason.as_str()
        )
    })
}
