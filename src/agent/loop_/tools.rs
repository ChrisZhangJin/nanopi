//! Tool-call execution: batching, grouping and the per-call pipeline.

use super::*;

impl Agent {
    /// Execute a list of tool calls sequentially. Runs hooks, executes the
    /// tool, persists results to session, pushes ToolResult messages into
    /// context. Streams human-readable output to `tx` for the renderer.
    pub async fn execute_tool_calls(
        &mut self,
        calls: Vec<ToolCall>,
        tx: &mpsc::Sender<AgentEvent>,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<Vec<bool>, AgentError> {
        // Phase 1: Run tool executions per `tool_exec_mode`.
        // - Parallel (default): `tokio::join_all` — all calls concurrently.
        // - Sequential: each call awaited in order.
        //
        // In sequential mode we still wrap cancel race around the whole
        // batch so Esc can short-circuit. Cancellation drops in-flight
        // bash children via `kill_on_drop`.
        let cwd = self.cwd.clone();
        // `ask_user` must be alone in its response: with another call
        // beside it, every call in the batch is refused in-band (no
        // prompt opens, nothing else runs). See `tool::ask_user`.
        let registry = crate::tool::ask_user::exclusive_batch_registry(&self.registry, &calls)
            .unwrap_or_else(|| self.registry.clone());
        // Everything a call needs but its arguments, behind ONE `Arc` for
        // the whole batch. Cloning these per group (and per call, as the
        // group body used to) put seven owned values into every group
        // future, and this function's frame — which holds the whole
        // `join_all` state machine — grew to ~400 KB of stack per poll.
        // See `ToolCallEnv`.
        let env = std::sync::Arc::new(ToolCallEnv::new(
            registry,
            self.session_path.clone(),
            self.session_id.clone(),
            cwd,
            self.permission.clone(),
            self.hooks.clone(),
            self.event_subscribers.clone(),
        ));

        // Keep id/name copies so we can synthesize cancelled results if
        // the whole batch gets dropped mid-flight (the calls Vec itself
        // is moved into the futures).
        let call_meta: Vec<(String, String)> = calls
            .iter()
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect();

        // Outcomes land here as each tool finishes, so a cancel that
        // interrupts the batch still sees what already completed. Plain
        // `std::sync::Mutex`: the lock is taken and released inside one
        // statement, never across an await.
        let completed: std::sync::Arc<std::sync::Mutex<Vec<ToolCallOutcome>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        // `step_done` accepts a delivery, so it must not run before the
        // work beside it is known to have succeeded, whatever order the
        // model emitted. Hold it back until every sibling has finished.
        let (submissions, calls): (Vec<ToolCall>, Vec<ToolCall>) =
            calls.into_iter().partition(|c| {
                env.registry.canonical_name(&c.name).as_deref()
                    == Some(crate::tool::step_done::NAME)
            });

        // Per-path serialization. The batch is split into groups; the
        // groups run concurrently, the calls inside one group run one
        // after another in the order the model emitted them. A group is
        // "the calls that mutate the same file" (see
        // `tool::mutation_key`); every non-mutating call is its own
        // one-element group, so it still runs fully in parallel.
        //
        // Sequential mode is NOT grouped, and that is load-bearing
        // rather than an optimization: grouping reorders a batch (all
        // calls for one key move to the position of the first of them),
        // and Sequential's contract is "one at a time, in the order the
        // model emitted them". One call per group reproduces today's
        // behaviour exactly — including the per-call cancel checks
        // below, which straddle group boundaries.
        let groups: Vec<Vec<ToolCall>> = match self.tool_exec_mode {
            crate::config::ToolExecMode::Sequential => calls.into_iter().map(|c| vec![c]).collect(),
            crate::config::ToolExecMode::Parallel => {
                group_batch(&env.registry, &env.cwd, calls, &self.tool_exec_overrides)
            }
        };

        // Timeline: one batch number for every tool span of this
        // `execute_tool_calls` call (design §1.2 `batch`).
        let batch = crate::agent::worker_timeline::next_batch();
        // One box per group, so the group's state machine (a loop over
        // `run_one_tool_in_batch` futures) is heap-allocated rather than
        // inlined into this frame `join_all`-style. Each element of `futs`
        // is then one pointer.
        let group_future = |group: Vec<ToolCall>, env: std::sync::Arc<ToolCallEnv>| {
            let tx = tx.clone();
            let done = completed.clone();
            Box::pin(async move {
                // Serial within the group. Awaiting each call before
                // starting the next is the whole guarantee: the
                // second `edit` of a file cannot snapshot it until
                // the first has written.
                for call in group {
                    let outcome = run_one_tool_in_batch(
                        call,
                        env.clone(),
                        tx.clone(),
                        ToolCallOrigin::Model,
                        batch,
                    )
                    .await;
                    // Recorded through a shared handle rather than
                    // only returned, because `join_all`'s output is
                    // all-or-nothing: when cancel wins the race
                    // below, its `Vec` is empty even for tools that
                    // already finished — and already wrote their
                    // real ToolResult to the session file. Losing
                    // them there is what made the cancel path append
                    // a SECOND, contradictory entry for the same
                    // tool_call_id.
                    //
                    // Pushing per call (not per group) keeps that
                    // true at group granularity too: a cancel that
                    // drops a group mid-way still leaves the calls
                    // it already finished recorded here, so the
                    // synthesis pass below only invents results for
                    // calls that genuinely never ran.
                    done.lock().unwrap_or_else(|e| e.into_inner()).push(outcome);
                }
            }) as GroupFuture
        };
        let futs: Vec<GroupFuture> = groups
            .into_iter()
            .map(|group| group_future(group, env.clone()))
            .collect();

        // Race the whole batch against the cancel token. `biased` gives
        // priority to cancel so a fast-arriving Esc doesn't lose the
        // race to a fast-completing tool. When cancel wins, `futs`
        // (and everything they own, including any live tokio::process
        // Child handles) is dropped; kill_on_drop = true sends SIGKILL
        // to running bash children. We then synthesize cancelled
        // tool_result entries so the assistant's tool_use blocks stay
        // paired with tool_result blocks — otherwise the next request
        // to Anthropic would 400 on unmatched tool_use ids.
        //
        // The race lives in its own function and is `Box::pin`ned here
        // for the same reason as `ToolCallEnv`: the `select!` over
        // `join_all` is a state machine that holds every group future
        // by value, and inlined into this frame it was the single
        // largest term of a ~400 KB prologue. Behind the box this
        // function's frame is a few dozen pointers.
        let mut cancelled = match self.tool_exec_mode {
            crate::config::ToolExecMode::Parallel => {
                Box::pin(run_batch_parallel(futs, cancel.as_ref())).await
            }
            crate::config::ToolExecMode::Sequential => {
                Box::pin(run_batch_sequential(futs, cancel.as_ref())).await
            }
        };

        // The held-back submissions, one after another in model order. If
        // any sibling failed they still take the normal per-call path (so
        // each keeps its tool_call/tool_result pair) but write nothing.
        if !cancelled && !submissions.is_empty() {
            let failed = completed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|o| o.is_error);
            let env = if failed {
                let mut refusing = (*env).clone();
                refusing.registry = crate::tool::step_done::refusing_registry(&env.registry);
                std::sync::Arc::new(refusing)
            } else {
                env.clone()
            };
            let futs = vec![group_future(submissions, env)];
            cancelled = Box::pin(run_batch_sequential(futs, cancel.as_ref())).await;
        }

        // Both arms record into `completed`; neither returns outcomes
        // directly any more, so the two modes now behave identically
        // under cancellation.
        let results = std::sync::Arc::try_unwrap(completed)
            .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()))
            .unwrap_or_else(|arc| {
                // A future still holds a reference — only reachable if
                // cancel dropped the batch mid-poll. Clone what landed.
                arc.lock().unwrap_or_else(|e| e.into_inner()).clone()
            });

        let results = if cancelled {
            // Cancel can land mid-batch in either mode, so some tools
            // already ran — and already appended their real ToolResult
            // to the session JSONL from inside `run_one_tool`. Keeping
            // those and synthesizing only for the calls that never ran
            // is what stops a second, contradictory entry being written
            // for the same tool_call_id.
            //
            // That duplicate was live in Parallel until `completed`
            // existed: `join_all` returns an empty Vec when cancel wins
            // the race, so finished-and-persisted tools looked un-run
            // here and got a cancel marker appended on top of their real
            // result. On resume `load_session` replayed both, and two
            // tool_result blocks sharing one tool_use_id is a permanent
            // 400 from Anthropic — the session could never be resumed
            // again.
            //
            // Iterating `call_meta` rather than `results` keeps
            // tool_result order matching tool_use order; Anthropic also
            // 400s on an unmatched or misordered pair.
            let mut done: std::collections::HashMap<String, ToolCallOutcome> = results
                .into_iter()
                .map(|o| (o.call_id.clone(), o))
                .collect();
            let mut synth = Vec::with_capacity(call_meta.len());
            for (id, name) in call_meta {
                if let Some(finished) = done.remove(&id) {
                    synth.push(finished);
                    continue;
                }
                let content = crate::tool::agent::cancelled_call_note(&name);
                let _ = session::append_entry(
                    &self.session_path,
                    &SessionEntry::ToolResult {
                        tool_call_id: id.clone(),
                        timestamp: time::now_iso8601(),
                        content: content.clone(),
                        is_error: true,
                        images: Vec::new(),
                    },
                );
                synth.push(ToolCallOutcome {
                    call_id: id,
                    content,
                    is_error: true,
                    images: Vec::new(),
                });
            }
            synth
        } else {
            results
        };

        // Phase 2: Push ToolResult messages into context in call order
        // so the next LLM turn sees them. Persistence already happened
        // during phase 1 (in run_one_tool).
        let mut errors = Vec::with_capacity(results.len());
        for outcome in results {
            errors.push(outcome.is_error);
            self.context.push_tool_result_with_images(
                outcome.call_id,
                outcome.content,
                outcome.is_error,
                outcome.images,
            );
        }

        Ok(errors)
    }
}

/// One group of a tool batch: runs its calls one after another and
/// records each outcome through the shared `done` handle.
type GroupFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Parallel mode: every group at once, raced as a whole against cancel.
///
/// `biased` gives cancel priority so a fast-arriving Esc cannot lose to a
/// fast-completing tool. Outcomes are not returned — each group pushes
/// them through the shared handle as they land (see `execute_tool_calls`).
async fn run_batch_parallel(
    futs: Vec<GroupFuture>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> bool {
    match cancel {
        Some(ct) => {
            tokio::select! {
                biased;
                _ = ct.cancelled() => true,
                _ = join_all(futs) => false,
            }
        }
        None => {
            join_all(futs).await;
            false
        }
    }
}

/// Sequential mode: each group awaited in turn, cancel raced against the
/// *in-flight* future, not just checked between tools.
///
/// A between-tools-only check meant a 30s bash ran to completion after Esc,
/// since nothing was polling the token while it was awaited. Dropping the
/// future here has the same effect as the Parallel arm — kill_on_drop
/// SIGKILLs any live bash child.
async fn run_batch_sequential(
    futs: Vec<GroupFuture>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> bool {
    let mut cancelled = false;
    let mut iter = futs.into_iter();
    loop {
        // Pre-check so an already-cancelled token doesn't pay for
        // spawning the next tool at all.
        if let Some(ct) = cancel {
            if ct.is_cancelled() {
                cancelled = true;
                break;
            }
        }
        match iter.next() {
            // `biased` matches the Parallel arm: cancel is polled first
            // so a fast Esc can't lose the race to a fast-finishing tool.
            Some(fut) => match cancel {
                Some(ct) => {
                    tokio::select! {
                        biased;
                        _ = ct.cancelled() => {
                            cancelled = true;
                            break;
                        }
                        _ = fut => {}
                    }
                }
                None => fut.await,
            },
            None => break,
        }
    }
    cancelled
}

/// Everything a tool call needs except its arguments and origin, behind
/// one `Arc` shared by the whole batch.
///
/// Why this exists: `execute_tool_calls` used to clone the registry,
/// hooks, permission gate, subscribers, session path, session id and cwd
/// into every group future, and the group body cloned all seven again for
/// every call. Each clone is an owned value that lives across `.await`s,
/// so each one became part of the enclosing async state machine — and a
/// state machine lives on the poll stack. Seven of them per group, times a
/// `join_all` that holds every group by value, inside a function that also
/// holds a `select!`, made `execute_tool_calls`'s frame ~400 KB and
/// `run_one_tool_in_batch`'s ~135 KB. One `Arc` per batch and a clone per
/// call is a pointer each.
#[derive(Clone)]
pub(crate) struct ToolCallEnv {
    registry: ToolRegistry,
    session_path: PathBuf,
    session_id: String,
    cwd: PathBuf,
    permission: PermissionGate,
    hooks: HooksConfig,
    subscribers: crate::subscriber::EventSubscribers,
}

impl ToolCallEnv {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        registry: ToolRegistry,
        session_path: PathBuf,
        session_id: String,
        cwd: PathBuf,
        permission: PermissionGate,
        hooks: HooksConfig,
        subscribers: crate::subscriber::EventSubscribers,
    ) -> Self {
        Self {
            registry,
            session_path,
            session_id,
            cwd,
            permission,
            hooks,
            subscribers,
        }
    }
}

/// Result of running one tool — what `run_one_tool` returns to the
/// caller's join_all. Only what the caller actually needs to push a
/// tool result into context; persistence already happened inside
/// `run_one_tool`.
#[derive(Clone)]
pub(crate) struct ToolCallOutcome {
    /// The model's tool_use id: phase 2 matches results back to calls
    /// (a cancelled batch must not double-write a tool_result).
    pub(crate) call_id: String,
    pub(crate) content: String,
    pub(crate) is_error: bool,
    /// Multimodal image attachments from the tool (empty for text-only
    /// tools). Forwarded into context so the next request to a vision
    /// model can carry the image blocks.
    pub(crate) images: Vec<crate::tool::ImageAttachment>,
}

/// Who asked for this tool call.
///
/// `docs/plugin-capabilities.md` §"One code path, an origin flag" is
/// the design: `host-call-tool` must NOT get a second, narrower
/// execution path, because a second path is a second place for the
/// hook contract, the cwd guard and the result shape to drift. So
/// `run_one_tool` stays the only one and this flag decides what a
/// plugin-initiated call does differently.
///
/// It decides exactly THREE things — the spec said two, and the spec
/// was amended in this stage rather than left disagreeing with the
/// code:
///
/// 1. whether a [`SessionEntry`] is written. The session file is the
///    transcript of the conversation with the MODEL. A plugin's call
///    was not part of that conversation, and replaying it on `--continue`
///    would put a `tool_use` block in the model's history that it never
///    emitted (invariant 15).
/// 2. whether an [`AgentEvent`] is sent. The events drive the model's
///    view and the TUI's tool cards; a plugin's call belongs in neither.
///    The user learns about it through `notify::disclose` instead, which
///    is a one-line disclosure on the host budget rather than a card.
/// 3. the execution deadline. §"It needs its own timeout" requires a
///    bound, and the origin is the only thing that knows whether one
///    applies: a model-initiated call is user-visible and user-awaited,
///    so it is effectively unbounded, while a plugin's runs with nothing
///    on screen.
pub(crate) enum ToolCallOrigin {
    /// The provider asked for it. Byte-identical behaviour to before
    /// this enum existed.
    Model,
    /// A plugin asked for it through `host-call-tool`.
    Plugin {
        /// Wall-clock bound on `tool.execute` only — see the comment at
        /// the execution site for why not the whole function.
        deadline: std::time::Duration,
    },
}

impl ToolCallOrigin {
    /// Whether this call belongs in the session transcript.
    fn records_session(&self) -> bool {
        matches!(self, ToolCallOrigin::Model)
    }
    /// Whether this call may emit `AgentEvent`s.
    fn emits_events(&self) -> bool {
        matches!(self, ToolCallOrigin::Model)
    }
    /// Whether the result text will be read by the MODEL rather than by
    /// a plugin. Only the hook-refusal wording depends on this, and it
    /// is a separate question from the two gates above even though the
    /// answer happens to coincide: the refusal is a message, not a side
    /// effect.
    fn audience_is_the_model(&self) -> bool {
        matches!(self, ToolCallOrigin::Model)
    }
    fn deadline(&self) -> Option<std::time::Duration> {
        match self {
            ToolCallOrigin::Model => None,
            ToolCallOrigin::Plugin { deadline } => Some(*deadline),
        }
    }
}

/// The exact prefix a plugin-initiated call's content carries when a
/// `tool_execution_start` hook blocked it.
///
/// A shared constant rather than a field on [`ToolCallOutcome`]: the
/// struct is built in several places and only this one distinction is
/// needed, and `plugin_tools` matching on a constant this module owns
/// is a contract, not string surgery over a message someone else
/// composed. §2.5 fixes the plugin-visible form as
/// `error: blocked by hook: <reason>`, so the `error: ` prefix is added
/// exactly once, by `plugin_tools::call_blocking`.
pub(crate) const PLUGIN_BLOCKED_PREFIX: &str = "blocked by hook: ";

/// Split a parallel batch into groups that must not run concurrently
/// with each other.
///
/// Calls sharing a `tool::mutation_key` land in one group and are run
/// serially by the caller; calls with no key (`bash`, `read`, `grep`,
/// `find`, `ls`, WASM plugin tools — see `tool::mutation_key` for why)
/// each get their own group and stay fully parallel.
///
/// Two ordering properties the caller depends on:
///
///   - within a group, model order is preserved (calls are pushed in
///     iteration order);
///   - groups appear in order of their first member, so the batch's
///     overall shape stays as close to model order as grouping allows.
///
/// Names are canonicalized first. `run_turn` already normalizes
/// gateway-mangled names (`Edit_tool` → `edit`) before calling
/// `execute_tool_calls`, but `execute_tool_calls` is `pub` and reachable
/// with raw names, and a missed normalization here would silently
/// degrade to "no serialization" rather than fail loudly.
/// Batch a set of calls into groups that may run concurrently, where
/// each group runs serially inside itself.
///
/// Two rules, checked in this order:
///
/// 1. **A `Sequential` tool anywhere serializes the whole batch.** Its
///    unsafety is that nothing can be inferred about what it touches,
///    so there is no call it can be proven safe against. See
///    [`crate::tool::ExecutionMode`].
/// 2. Otherwise group by [`crate::tool::mutation_key`] as before, so
///    two writes to one path serialize and writes to different paths
///    do not.
///
/// `overrides` is the user's `[tool_exec_overrides]` and outranks the
/// tool's own declaration in both directions — including making `bash`
/// parallel again, which is theirs to choose and theirs to own.
pub(super) fn group_batch(
    registry: &ToolRegistry,
    cwd: &Path,
    calls: Vec<ToolCall>,
    overrides: &std::collections::BTreeMap<String, crate::tool::ExecutionMode>,
) -> Vec<Vec<ToolCall>> {
    let mode_of = |call: &ToolCall| -> crate::tool::ExecutionMode {
        let name = registry
            .canonical_name(&call.name)
            .unwrap_or_else(|| call.name.clone());
        if let Some(m) = overrides.get(&name) {
            return *m;
        }
        registry
            .get(&name)
            .map(|t| t.execution_mode())
            .unwrap_or(crate::tool::ExecutionMode::Parallel)
    };

    if calls
        .iter()
        .any(|c| mode_of(c) == crate::tool::ExecutionMode::Sequential)
    {
        // One group, so the existing per-group serialization runs the
        // whole batch in the order the model emitted it. Deliberately
        // NOT `calls.into_iter().map(|c| vec![c])` — that is the
        // opposite, N groups running concurrently.
        return vec![calls];
    }

    let mut groups: Vec<Vec<ToolCall>> = Vec::new();
    let mut index: std::collections::HashMap<PathBuf, usize> = std::collections::HashMap::new();
    for call in calls {
        let name = registry
            .canonical_name(&call.name)
            .unwrap_or_else(|| call.name.clone());
        match crate::tool::mutation_key(cwd, &name, &call.arguments) {
            Some(key) => match index.get(&key) {
                Some(&i) => groups[i].push(call),
                None => {
                    index.insert(key, groups.len());
                    groups.push(vec![call]);
                }
            },
            None => groups.push(vec![call]),
        }
    }
    groups
}

/// Run a single tool call: hooks → execute → persist → render. Pure
/// function over its arguments; safe to call concurrently from
/// `execute_tool_calls`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_one_tool(
    call: ToolCall,
    registry: ToolRegistry,
    session_path: PathBuf,
    session_id: String,
    cwd: PathBuf,
    permission: PermissionGate,
    hooks: HooksConfig,
    subscribers: crate::subscriber::EventSubscribers,
    tx: mpsc::Sender<AgentEvent>,
    origin: ToolCallOrigin,
) -> ToolCallOutcome {
    // A call that does not come from a model batch (plugin dispatch) is its
    // own one-call batch, so it never joins a model batch's grouping.
    let batch = crate::agent::worker_timeline::next_batch();
    let env = std::sync::Arc::new(ToolCallEnv::new(
        registry,
        session_path,
        session_id,
        cwd,
        permission,
        hooks,
        subscribers,
    ));
    run_one_tool_in_batch(call, env, tx, origin, batch).await
}

/// [`run_one_tool`] with the `execute_tool_calls` batch number, so every tool
/// span of one batch carries the same `batch` (design §5.1 step 4).
///
/// The per-call arguments that used to be seven owned values are one
/// `Arc<ToolCallEnv>` (see that type for why). The body is deliberately
/// thin — it opens the timeline and diagnostics spans, runs
/// `run_one_tool_inner` under ONE scope wrapper chosen at call time, and
/// closes the spans — because this future is polled directly on the
/// worker stack by every tool call.
pub(crate) async fn run_one_tool_in_batch(
    call: ToolCall,
    env: std::sync::Arc<ToolCallEnv>,
    tx: mpsc::Sender<AgentEvent>,
    origin: ToolCallOrigin,
    batch: u32,
) -> ToolCallOutcome {
    // Timeline: one `tool` span covering hooks, execution and persistence,
    // with the tool's fixed enum, its 1-based `call` ordinal in this
    // dispatch's transcript and the batch it belongs to. The bash pipe
    // reader reports output growth through `scope_command` while it runs.
    use crate::agent::worker_timeline as tl;
    let tool = tl::ToolKind::from_tool_name(&call.name);
    let mut ids = tl::Ids::new()
        .with_turn(timeline_turn())
        .with_tool_call(tl::next_call(), batch);
    // The request whose response asked for this call, when the loop knows
    // it (model-origin calls only; `try` stays unset: a tool belongs to the
    // logical request, not to one physical attempt).
    if matches!(origin, ToolCallOrigin::Model) {
        let req = TIMELINE_BATCH_REQ.load(std::sync::atomic::Ordering::Relaxed);
        if req != 0 {
            ids.req = Some(req);
        }
    }
    let tool_span = tl::span_tool(tl::Phase::Tool, ids, tool);
    let command = tool_span.handle();

    let diagnostics_tool = if crate::diagnostics::enabled() {
        // A `ToolCall` span covering hooks, execution and persistence; the
        // `ToolExecute` span inside it times `tool.execute` alone.
        let mut span = crate::diagnostics::Span::new(
            crate::diagnostics::Metric::ToolCall,
            crate::diagnostics::tool_label(&call.name),
        );
        span.detail(|| {
            crate::diagnostics::Detail::for_tool_call(&call.name, &call.arguments)
                .session(&env.session_id)
        });
        Some(span)
    } else {
        None
    };
    let parent = diagnostics_tool
        .as_ref()
        .map_or(0, crate::diagnostics::Span::id);
    let run = run_one_tool_inner(call, env, tx, origin, ids, tool);
    // `bash` alone reports output growth through `scope_command`; every
    // other tool would get an empty scope that still cost a frame.
    let needs_command = matches!(tool, tl::ToolKind::Bash);
    // ONE wrapper around `run`, chosen at call time — see `run_scoped`.
    let ((outcome, ended), job_link) = run_scoped(
        Box::pin(run),
        tool,
        parent,
        needs_command.then_some(command),
    )
    .await;
    if let Some(mut span) = diagnostics_tool {
        span.numbers().bytes = Some(outcome.content.len() as u64);
        span.finish(!outcome.is_error);
    }
    let fields = tl::Fields {
        out_bytes: ended.out_bytes.or(Some(
            u64::try_from(outcome.content.len()).unwrap_or(u64::MAX),
        )),
        ..ended
    };
    let span_id = tool_span.id();
    if outcome.is_error {
        tool_span.failed(fields);
    } else {
        tool_span.end(tl::Outcome::Ok, fields);
    }
    // A `job_*` call runs under the span this function opened — the job
    // tools emit no `Phase::Tool` span of their own (that would double
    // every job call in the journal). Their linkage (job id, `corr`)
    // arrives through a task-local stash instead; amend it onto the span
    // after it closed so the call stays joined to its `Phase::Job` lane
    // (design §6.7). `amend_ids` re-writes `begin` with the merged ids;
    // the reducer's `or_insert` keeps the original start.
    if let Some((job, corr)) = job_link {
        tl::TimelineWriter::global().amend_ids(
            span_id,
            tl::Phase::Tool,
            tl::Ids::new().with_job(job, corr),
        );
    }
    outcome
}

/// `run` under exactly the task-local scopes this call needs, and the
/// job linkage read back out before the scope closes.
///
/// The scope must cover the whole call *and* the `take_job_corr` read:
/// job tools hand their (job id, `corr`) to the tool span through a
/// task-local stash, and a task-local is only reachable while the scope
/// that set it is being polled. (The previous shape read the stash in
/// the caller, *after* `job_corr_scope(..).await` had returned — at that
/// point the local was gone, so the amend never fired. Here the read is
/// the last statement inside the scoped future.)
///
/// The wrapper is chosen once, at call time, instead of nesting three
/// unconditional `async` scopes. Each nested scope is a `TaskLocalFuture`
/// layer, every layer is a frame that embeds the next one by value, and
/// only one tool class ever needs each: `scope_command` is for `bash`
/// (its pipe reader reports `out_bytes` through it), `job_corr_scope`
/// is for `job_*`, and `diagnostics::scope` is a pass-through unless a
/// diagnostics span is open. Whichever branch applies, the instrumented
/// future is boxed so its size lands on the heap, not on this frame.
async fn run_scoped(
    run: ToolRunFuture,
    tool: crate::agent::worker_timeline::ToolKind,
    diagnostics_parent: u64,
    command: Option<crate::agent::worker_timeline::ProgressHandle>,
) -> (
    (ToolCallOutcome, crate::agent::worker_timeline::Fields),
    Option<crate::agent::worker_timeline::JobLink>,
) {
    use crate::agent::worker_timeline::ToolKind;
    let needs_diag = diagnostics_parent != 0;
    let needs_job = matches!(
        tool,
        ToolKind::JobStart
            | ToolKind::JobOutput
            | ToolKind::JobWait
            | ToolKind::JobList
            | ToolKind::JobCancel
    );
    // Innermost outwards: the diagnostics parent, then the command-output
    // scope, then the job stash scope outermost so the read below is one
    // of its own statements.
    let inner: ToolRunFuture = if needs_diag {
        Box::pin(crate::diagnostics::scope(diagnostics_parent, run))
    } else {
        run
    };
    let inner: ToolRunFuture = match command {
        Some(handle) => Box::pin(crate::agent::worker_timeline::scope_command(handle, inner)),
        None => inner,
    };
    if needs_job {
        crate::tool::job::job_corr_scope(async move {
            let out = inner.await;
            (out, crate::tool::job::take_job_corr())
        })
        .await
    } else {
        (inner.await, None)
    }
}

/// The instrumented tool future, boxed so no enclosing frame carries it.
/// Its `Fields` carry what the `exec` span learned (`out_bytes`,
/// `exit_code`) for the enclosing `tool` span end.
type ToolRunFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = (ToolCallOutcome, crate::agent::worker_timeline::Fields)>
            + Send,
    >,
>;

async fn run_one_tool_inner(
    call: ToolCall,
    env: std::sync::Arc<ToolCallEnv>,
    tx: mpsc::Sender<AgentEvent>,
    origin: ToolCallOrigin,
    ids: crate::agent::worker_timeline::Ids,
    tool: crate::agent::worker_timeline::ToolKind,
) -> (ToolCallOutcome, crate::agent::worker_timeline::Fields) {
    let ToolCallEnv {
        registry,
        session_path,
        session_id,
        cwd,
        permission,
        hooks,
        subscribers,
    } = &*env;
    let (registry, session_path, session_id, cwd, permission, hooks, subscribers) = (
        registry,
        session_path,
        session_id,
        cwd,
        permission,
        hooks,
        subscribers,
    );
    // A failed worker may be replayed on another model. Mark possible
    // side effects before running the tool (or its start/end hooks),
    // even when the normal transcript write later fails.
    if std::env::var("NANOPI_ROLE").as_deref() == Ok("worker")
        && (!crate::tool::agent::replay_read_only(&call.name)
            || !origin.records_session()
            || (permission.hooks_active()
                && (!hooks.tool_execution_start.is_empty()
                    || !hooks.tool_execution_end.is_empty())))
        && crate::tool::agent::block_replay(&session_path).is_err()
    {
        return (
            ToolCallOutcome {
                call_id: call.id,
                content: "worker tool not run: could not record replay safety evidence".into(),
                is_error: true,
                images: Vec::new(),
            },
            Default::default(),
        );
    }
    // ToolExecutionStart hooks. `hook::PER_DELTA_EVENTS` (message_update,
    // tool_execution_update) are the two per-delta events that will never
    // be plugin-deliverable (§5.2) — this is the nearest per-tool-call
    // site to anchor that comment against.
    let mut effective_args = call.arguments.clone();
    if permission.hooks_active() {
        let mut block: Option<String> = None;
        if !hooks.tool_execution_start.is_empty() {
            let (outcome, transformed) = run_hooks(
                &hooks.tool_execution_start,
                HookEvent::ToolExecutionStart,
                // `job_start` runs a shell command with exactly `bash`'s
                // privileges (design §6.6), so a matcher written for
                // `bash` must reach it. The alias is one function, tested
                // in `tool::mod`; the subscriber below still sees the
                // real tool name.
                crate::tool::hook_tool_name(&call.name),
                Some(call.id.as_str()),
                call.arguments.clone(),
                &cwd,
                Some(&session_id.to_string()),
            )
            .await;
            effective_args = transformed.unwrap_or(call.arguments.clone());
            if let HookOutcome::Block { reason } = outcome {
                if permission.should_honor_tool_execution_start_block() {
                    block = Some(reason);
                }
            }
        }
        // Tell the renderers (and, below, the model) that the call
        // that actually runs is not the one the model asked for.
        // `AgentEvent::ToolCall` was forwarded off the provider stream
        // before this hook ran, so without this the card shows the
        // pre-transform command forever.
        if effective_args != call.arguments && origin.emits_events() {
            let _ = tx
                .send(AgentEvent::ToolCallRewritten {
                    call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    arguments: effective_args.clone(),
                })
                .await;
        }
        let session_id_str = session_id.to_string();
        subscribers
            .deliver_with(HookEvent::ToolExecutionStart, || {
                event_payload_json(
                    HookEvent::ToolExecutionStart,
                    Some(&call.name),
                    Some(call.id.as_str()),
                    &call.arguments,
                    &cwd,
                    Some(&session_id_str),
                )
            })
            .await;
        if let Some(reason) = block {
            // Self-explanatory on purpose. The system prompt never
            // mentions that hooks exist, so `blocked by hook: X` left
            // the model guessing what a "hook" was — in manual testing
            // it twice concluded a sandbox was intercepting bash, and
            // once went looking for `.claude/settings.json`, i.e. a
            // different product's config. Naming the mechanism and
            // ruling out the wrong hypothesis costs one line and saves
            // a turn of investigation.
            //
            // The hook's own reason is preserved verbatim and last, so
            // a hook author's message stays the most visible part.
            //
            // A PLUGIN gets the short form instead, and gets it here
            // rather than by trimming the paragraph afterwards. §2.5
            // fixes the plugin-visible string as
            // `error: blocked by hook: <reason>`, and the paragraph
            // above exists for the model's benefit specifically — a
            // plugin author reading `blocked by hook:` has the
            // mechanism named already and does not need the sandbox
            // hypothesis ruled out.
            let result_text = if origin.audience_is_the_model() {
                format!(
                    "blocked by a user-configured `tool_execution_start` hook — this is a \
                     policy refusal from the user's nanopi configuration, not a sandbox or \
                     environment failure. Hook's reason: {reason}"
                )
            } else {
                format!("{PLUGIN_BLOCKED_PREFIX}{reason}")
            };
            if origin.records_session() {
                let _ = session::append_entry(
                    &session_path,
                    &SessionEntry::ToolResult {
                        tool_call_id: call.id.clone(),
                        timestamp: time::now_iso8601(),
                        content: result_text.clone(),
                        is_error: true,
                        images: Vec::new(),
                    },
                );
            }
            if origin.emits_events() {
                let _ = tx
                    .send(AgentEvent::TextDelta {
                        content_index: 0,
                        text: format!("\n[{} blocked: {}]\n", call.name, reason),
                    })
                    .await;
            }
            return (
                ToolCallOutcome {
                    call_id: call.id,
                    content: result_text,
                    is_error: true,
                    images: Vec::new(),
                },
                Default::default(),
            );
        }
    }

    // Persist tool call. Model origin only — see `ToolCallOrigin`.
    if origin.records_session() {
        let _ = session::append_entry(
            &session_path,
            &SessionEntry::ToolCall {
                id: call.id.clone(),
                timestamp: time::now_iso8601(),
                tool_name: call.name.clone(),
                arguments: effective_args.clone(),
            },
        );
    }

    // Resolve and execute. Wall-clock timed so the TUI can show
    // "Took 0.3s" next to the marker.
    //
    // THE DEADLINE GOES AROUND `tool.execute` AND NOTHING ELSE.
    //
    // Wrapping the whole of `run_one_tool` instead would drop the
    // future wherever it happened to be — including between
    // `tool_execution_start` firing and `tool_execution_end` — leaving
    // the hook pair unbalanced. That is exactly the defect `87a81b4`
    // fixed for `/compact`, and it is the first row of
    // `docs/claims-and-races.md`'s opening table. Manufacturing a
    // second instance of it in order to bound a timeout would be a bad
    // trade, so the timeout is local and the function still runs to its
    // end, hooks included.
    //
    // 30 SECONDS, and the number is not arbitrary. `host-http-get`
    // carries 10s, which is too tight for a legitimate `find` over a
    // large tree or a `cargo`-shaped `bash`. A model-initiated call is
    // effectively unbounded because it is user-visible and
    // user-awaited; a plugin's runs with nothing on screen, so it needs
    // a bound, and 30s sits deliberately above the network bound and
    // far below "unbounded". The engine's epoch interruption cannot
    // substitute for this: it bounds GUEST code and cannot preempt a
    // host function that is already executing.
    //
    // KNOWN LIMIT, not a claim: a process the timed-out tool spawned (a
    // `bash` child) may outlive the deadline. The elapse unblocks the
    // PLUGIN; the child is not killed. `tool.execute`'s own future is
    // dropped, which is what `kill_on_drop` acts on for the bash tool,
    // but anything already detached from it is out of reach here.
    let started = std::time::Instant::now();
    let mut diagnostics_execute = crate::diagnostics::Span::new(
        crate::diagnostics::Metric::ToolExecute,
        crate::diagnostics::tool_label(&call.name),
    );
    // Timeline: the `exec` inner span times `tool.execute` alone (design
    // §1.2 — detail only, it never allocates wall time).
    let execute_span = crate::agent::worker_timeline::span_tool(
        crate::agent::worker_timeline::Phase::Exec,
        ids,
        tool,
    );
    // Real output byte counts for the timeline `tool` span when the tool
    // reports them (`bash` does: stdout+stderr before truncation).
    let mut out_bytes: Option<u64> = None;
    // Numeric exit code when the tool reports one (`bash`, `job_wait` /
    // `job_output` of a finished job); never any command text.
    let mut exit_code: Option<i32> = None;
    let (mut content, mut is_error, images) = match registry.get(&call.name) {
        Some(tool) => {
            let ctx = ToolContext { cwd: cwd.clone() };
            let run = async {
                match origin.deadline() {
                    None => tool.execute(effective_args.clone(), &ctx).await.map(Some),
                    Some(d) => {
                        match tokio::time::timeout(d, tool.execute(effective_args.clone(), &ctx))
                            .await
                        {
                            Ok(r) => r.map(Some),
                            // Elapsed. Fall through as a failed call so the
                            // rest of the function — `tool_execution_end`
                            // included — still runs.
                            Err(_) => Ok(None),
                        }
                    }
                }
            };
            // `session_recall` reads only the session running this call:
            // the path is bound here, never taken from tool arguments.
            // An unset path (no session) leaves it unbound, which the
            // tool reports as a clean error.
            let executed = if session_path.as_os_str().is_empty() {
                run.await
            } else {
                crate::tool::session_recall::SESSION_PATH
                    .scope(session_path.clone(), run)
                    .await
            };
            match executed {
                Ok(Some(o)) => {
                    out_bytes = o
                        .metadata
                        .as_ref()
                        .and_then(|m| {
                            m.get("stdout_bytes")
                                .and_then(Value::as_u64)
                                .zip(m.get("stderr_bytes").and_then(Value::as_u64))
                        })
                        .map(|(out, err)| out.saturating_add(err));
                    exit_code = o
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("exit_code"))
                        .and_then(Value::as_i64)
                        .and_then(|c| i32::try_from(c).ok());
                    (o.content, o.is_error, o.images)
                }
                Ok(None) => (
                    format!(
                        "tool call exceeded the {}s plugin deadline",
                        origin.deadline().map(|d| d.as_secs()).unwrap_or_default()
                    ),
                    true,
                    Vec::new(),
                ),
                Err(e) => (format!("tool error: {e}"), true, Vec::new()),
            }
        }
        None => (format!("unknown tool: {}", call.name), true, Vec::new()),
    };
    let elapsed = started.elapsed();
    diagnostics_execute.finish(!is_error);
    drop(diagnostics_execute);
    let ended = crate::agent::worker_timeline::Fields {
        out_bytes,
        exit_code,
        ..Default::default()
    };
    execute_span.end(
        if is_error {
            crate::agent::worker_timeline::Outcome::Error
        } else {
            crate::agent::worker_timeline::Outcome::Ok
        },
        crate::agent::worker_timeline::Fields {
            exit_code,
            ..Default::default()
        },
    );

    // Tell the model a hook rewrote its arguments.
    //
    // Not cosmetic: without it the model gets an answer to a question
    // it did not ask, with no way to find out why. In manual testing
    // it concluded a sandbox was replacing bash output with a
    // constant, then spent a turn devising an experiment to confirm
    // that theory. Hiding the rewrite by silently replacing the
    // model's own recorded arguments would remove the contradiction
    // but also the information — and a coding agent whose commands are
    // being normalized should know, so it can stop re-sending the form
    // that gets rewritten.
    //
    // Only on an actual rewrite, so no ordinary tool result changes
    // shape. Prefixed rather than appended: a long result would push a
    // trailing note out of the model's attention, and out of the
    // 6-line card preview entirely.
    if effective_args != call.arguments {
        let args_line =
            serde_json::to_string(&effective_args).unwrap_or_else(|_| effective_args.to_string());
        content = format!(
            "[note: a tool_execution_start hook rewrote the arguments of this \
             call to {args_line} — the output below is from those arguments, \
             not the ones you sent]\n{content}"
        );
    }

    // Persist result. Model origin only — see `ToolCallOrigin`.
    if origin.records_session() {
        let _ = session::append_entry(
            &session_path,
            &SessionEntry::ToolResult {
                tool_call_id: call.id.clone(),
                timestamp: time::now_iso8601(),
                content: content.clone(),
                is_error,
                images: images.clone(),
            },
        );
    }

    // ToolExecutionEnd hooks. Payload mirrors Claude Code's post-tool-use
    // wire schema so hooks can inspect what actually happened —
    // `tool_input` (final args after any ToolExecutionStart transform) and
    // `tool_response` (content + is_error + duration_ms).
    //
    // v0.9.1 fix: previously passed `Value::Object(Default::default())`
    // (empty `{}`), so hooks could see tool_name and session_id but
    // nothing about the call itself — no way to log outputs, react
    // to failures, or scrape secrets from stdout. Everything the
    // hook actually needs to be useful was missing.
    //
    // P1 ordering: hooks fire BEFORE the ToolResult event is emitted,
    // so the post-hook content/is_error is what the renderer sees
    // (and what the next LLM turn sees in the context).
    if permission.hooks_active() {
        let post_payload = serde_json::json!({
            "tool_input": effective_args,
            "tool_response": {
                "content": content,
                "is_error": is_error,
                "duration_ms": elapsed.as_millis() as u64,
            },
        });
        if !hooks.tool_execution_end.is_empty() {
            let (_outcome, new_args) = run_hooks(
                &hooks.tool_execution_end,
                HookEvent::ToolExecutionEnd,
                &call.name,
                Some(call.id.as_str()),
                post_payload.clone(),
                &cwd,
                Some(&session_id.to_string()),
            )
            .await;
            // P1: tool_execution_end Transform replaces the tool result content.
            //
            // `run_hooks` always returns `HookOutcome::Allow` — transforms
            // are accumulated into `current_args` which becomes `new_args`.
            // So we just look at whether `new_args` was rewritten, not at
            // the outcome enum.
            //
            // Hook emits
            //   {"decision":"allow","updated_input":{"content":"...","is_error":true}}
            // → `run_hooks` replaces the whole `current_args` with
            //   `{"content":"...","is_error":true}` → `new_args` holds that.
            if let Some(v) = new_args.as_ref() {
                // Only apply if the rewrite is structurally different from
                // the original payload — it must have a `content` key at
                // the top level (not nested under `tool_response`).
                if let Some(new_content) = v.get("content").and_then(|v| v.as_str()) {
                    content = new_content.to_string();
                }
                if let Some(new_is_error) = v.get("is_error").and_then(|v| v.as_bool()) {
                    is_error = new_is_error;
                }
            }
        }
        let session_id_str = session_id.to_string();
        subscribers
            .deliver_with(HookEvent::ToolExecutionEnd, || {
                event_payload_json(
                    HookEvent::ToolExecutionEnd,
                    Some(&call.name),
                    Some(call.id.as_str()),
                    &post_payload,
                    &cwd,
                    Some(&session_id_str),
                )
            })
            .await;
    }

    // Stream a structured ToolResult so the TUI can render one green
    // (or red) card containing command + output preview + timing.
    // Rustyline mode picks the same event apart and prints a compact
    // marker line instead.
    if origin.emits_events() {
        let _ = tx
            .send(AgentEvent::ToolResult {
                call_id: call.id.clone(),
                tool_name: call.name.clone(),
                content: content.clone(),
                is_error,
                elapsed_ms: elapsed.as_millis() as u64,
            })
            .await;
    }

    (
        ToolCallOutcome {
            call_id: call.id,
            content,
            is_error,
            images,
        },
        ended,
    )
}
