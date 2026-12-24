# Agents

The `agent` tool runs each agent as a separate `nanopi -p` child process.
Modes: single, parallel (up to 8 tasks), chain. A child that crashes, panics,
is killed or times out comes back to the model as an in-band `status: failed`
result; the parent keeps running.

`background` is valid in all three modes (default true in the interactive TUI,
false in `-p`). In the background the call returns at once and never holds the
orchestrator's turn:

- single: `{id, state, archive_path}`.
- parallel: `{batch, agents: [{id, name, state, archive_path}, ...]}`; the
  routing decisions for the tasks run concurrently, and each agent's report is
  delivered on its own when it finishes. A batch-level integration check (if
  configured) runs once all have finished and arrives as a separate notice.
- chain: `{chain: "cN", steps: [...]}`. A registry-tracked supervisor runs the
  steps in order; step k+1 is prepared (routing decision included) and started
  only after step k ended `done`, with `{previous}` replaced by step k's
  report (write `{{previous}}` for the literal text). The first step that does
  not end `done` ends the chain. Each step's report is delivered as it
  finishes, then one
  `[chain cN finished: done | failed at step k/N (...) | stopped at step k/N]`
  notice. `stop_agent` on a running step, or on the chain id, stops the chain:
  later steps never start and show as `skipped`. `list_agents` lists steps not
  yet started with `state: queued`, their description and `chain step k/N`.

`background: false` keeps the blocking semantics: the call returns the
combined result.

In the TUI the model dispatches and steers agents through the tool, and you
watch and stop them with `/agents`: a picker over every agent of the run,
`/agents <id>` for one agent's panel, `/agents list`, `/agents stop` and
`/agents clean` (see "Inspecting agents" and "Esc and stopping agents"). While
agents are running or queued the TUI also shows a read-only agents strip — see
below.

## Child command line

```
nanopi -p --output json \
  --brief <agent dir>/brief.md \
  --session-file <agent dir>/transcript.jsonl \
  --max-turns N [--token-budget K] \
  [--model M] [--base-url U] [--api-kind K] [--tools a,b] \
  --approve | --distrust
```

- The child inherits the parent's model, base url and api kind.
- `--token-budget` is passed only when `[agent] token_budget` is set or an account `[budget]` applies (then the smaller of the two); otherwise the child has no token cap.
- Trust: an approved parent passes `--approve`; otherwise `--distrust`. A child never prompts.
- In agent mode the `agent` tool is removed, so children cannot recurse.
- stdin is null; the child runs in its own process group.

## Environment

| Variable | Meaning |
|----------|---------|
| `NANOPI_AGENT_ID` | agent id (`a1`, `a2`, ...); turns on agent mode |
| `NANOPI_PARENT_PID` | parent pid; the child exits at once if its parent differs |
| `OPENAI_API_KEY` | API key. Never passed in argv |

## Config

```toml
[agent]
max_live = 8          # tracked non-terminal children; beyond -> "agent limit reached"
max_concurrency = 4   # running at once; the rest queue
max_turns = 200            # per child
# token_budget = 10000000  # optional per-child cap, cumulative over all model calls;
                           # default: unlimited (account [budget] still applies)
timeout_secs = 10800       # per child wall clock (3 h)
```

## Agent dir layout

```
.nanopi/agents/<run>/<id>/     (0700)
  brief.md         (0600) task brief, amendments appended here
  transcript.jsonl child session (the parent session holds only the tool call and result)
  plan.json        (0600) dispatch goals and steps
  steps/NN.md      (0600) one file per step submitted with `step_done`
  report.md        (0600) final report stitched from the steps
```

## Brief and amendments

`brief.md` holds the role and the task. To amend a running child, append:

```
## Amendment 1
<text>
```

The child polls the brief (500 ms, size must be stable over two polls) and
injects each new amendment as a steering message at its next turn, exactly
once. After the task the child runs up to 2 self-check turns that re-read the brief.

### Pausing and resuming a live worker

- `pause_agent({"id":"a3"})` requests a cooperative pause. `list_agents`
  reports `pausing` until the worker reaches a safe boundary, then `paused`.
  Already launched operations can finish; pending tool calls from an outdated
  model response are discarded rather than run after resume.
- While paused, use `send_message` to append instructions or revise the brief.
  `resume_agent({"id":"a3","message":"optional update"})` saves the optional
  amendment before releasing the pause. The worker rereads the current brief
  before making another model request, even when no message is supplied.
  `resuming` means the release was requested but the context reload has not
  been acknowledged yet.

Pause/resume keeps the same worker, session and working directory; it does
not roll back completed operations or restart a terminal worker. Existing
worker timeouts still apply while paused.

## Report

`report.md` always gets written — when the worker finishes, and also when it
is stopped or fails (then nanopi writes a partial report from what was
submitted). Every dispatch carries `goals` (`{goal, acceptance}`, at most two)
and `plan.steps` (`{do, how, verify, goal?}`, 1–12). `do` is the action and its
exact target (at most 200 characters), `how` the method and limits (600) and
`verify` the check and its expected result (300); all three are required and an
over-long one is refused, never cut. The worker's brief shows all three, while
panels, lists and reports show only `do`. `plan.json` files with `text` steps
still load.

New dispatches also carry `plan.assessment`: fourteen yes/no questions,
`files_changed` (the expected number of files changed) and a one-line `reason`
(at most 200 characters). All are required; an answer that is missing or of the
wrong type is refused by name and nothing is dispatched. Code adds up the points
with the active rubric. These are the built-in defaults (version 1);
`/stats difficulty` shows the numbers now in force:

| Yes to | Points |
|---|---|
| `open_design`: a design choice is still open | 4 |
| `open_cause`: cause unknown, or an open investigation or review | 4 |
| `concurrency`: concurrency, shared state or process lifecycle | 4 |
| `data_safety`: data format, migration, deletion, permissions or secrets | 4 |
| `deploy`: deploys a service | 4 |
| `remote_access`: needs access to a remote server | 1 |
| `algorithm_or_refactor`: involves an algorithm or a refactoring | 3 |
| `cross_module`: crosses modules or changes a public interface | 2 |
| `large_context`: much code to understand for a safe change | 1 |
| `no_pattern`: no existing pattern to follow | 1 |
| `real_env_check`: test data is not enough: needs real data or environment | 4 |
| `no_single_check`: one command cannot verify the result | 3 |
| `external_tool_check`: needs a tool outside the toolchain (browser, device; not cargo, git) | 2 |
| `new_tests`: existing tests do not cover it | 1 |

`files_changed` adds 0 (0–3), 1 (4–9) or 2 (10 or more). Steps add 0 (1–2), 1
(3–4), 4 (5–8) or 9 (9–12). The score alone decides the level: 0–3 `easy`, 4–7
`medium`, 8 or more `hard`. So 5–8 steps are always at least `medium` and 9–12
steps `hard`. The optional `plan.difficulty` can only raise that level, for
example when redispatching after a capability failure; a lower value is
refused. Only worker models whose ceiling covers the result run the task, and a
refusal names the answers that added most points. A hard task is first a reason
to split: the orchestrator is told to settle the design, separate risky from
mechanical work and assess each piece on its own; what stays hard says why in
`reason`. `plan.json` keeps the answers, reason, score, rubric version and
level, and is never scored again; the Brief page of the agent panel shows them.
`plan.json` files without an assessment are rated as before: the higher of
their declared `difficulty`, if any, and the step band.

Each model's ceiling is set in `/account` and defaults to
`hard`. Start a weak model at `medium`, and lower it to `easy` only if it keeps
failing there. The orchestrator sees the ceilings in its worker table. It
dispatches a decided medium task of up to about 4 steps whole when its parts are
verified together, and splits only hard tasks, unrelated parts that can each be
verified alone, work over the step limit or available level, and the remainder
after a capability failure; never only to lower a score. When a worker fails for lack of capability
(limit reached, or ended with unsubmitted steps and no provider fault), its
report suggests splitting the remainder and redispatching with `supersedes`, or,
for an agent that was itself such a redo, `agent_transfer` with reason
`capability`. Nothing happens automatically. A worker started from such a brief
gets the worker-only `step_done` tool and calls it right after each step:
`step_done({step, summary, files?, checks?})` writes `steps/NN.md` (the step's `do` line,
goal and acceptance, UTC completion time, summary, files, checks) and a `step`
timeline event; resubmitting a step replaces it. The report is stitched from
those files:

```
---
id: a3
state: stopped
ended: 2026-12-10T14:30:00+08:00
turns: (unknown)
tokens: (unknown)
---

# Report

State: stopped · Completed 1/3.

steps_unreported: 1/3 planned steps submitted

## Goal 1: report from steps

Acceptance: done, stopped and failed reports list the steps

- Step 1: stitch the report — [submitted](steps/01.md)
  - Completed: 2026-12-10T06:07:00.000Z · stitched by goal
- Step 2: partial report on stop — incomplete

## Goal 2: watchdog

Acceptance: rule tests pass

- Step 3: step_stalled — incomplete

## Files changed
...
## Open issues
...
## Checklist
...

## Summary

stopped by parent
```

The checklist has one `- [x]` or `- [ ]` line per task item and amendment.
The envelope's `report_path` points to it, and its text (capped at 8 KiB, with
a pointer to the full file) becomes the tool result.

The watchdog counts distinct `step` events as progress, so a submission
resets `no_progress`. For a live worker with steps remaining, `step_stalled`
is informational once the time since its last submission (or start) exceeds
`max(3 × expected step time, 20 minutes)`. Expected step time is elapsed time
divided by completed steps, or 15 minutes before the first submission. The
finding is scoped to the agent and becomes a warning if neither tool output
nor model content has arrived for at least 10 minutes. At termination,
`steps_unreported` is informational and uses the files on disk, so journal
drops do not make the final count disagree with the report.

### Difficulty calibration

Each dispatch also stores its answers, score, rubric version and `reason` in
`~/.nanopi/stats.db`; nothing else from the brief is stored. After every 30 new
results of weak models (ceiling below `hard`, or a smoothed clean rate below
0.85) a local analysis compares score and outcome. It never calls a model. A
result is *not clean* if the agent did not end `done`, left steps unsubmitted,
was redone, or failed a check; provider faults and user stops are left out.
Results are compared only within one account and model. A question needs 15 yes
and 15 no results. The oldest 70% suggest changes of one point, and the newest
30% must confirm them: the order must improve by at least 0.02 there, and by
clearly more than chance would give (2.33 standard deviations). A question
built in at 4 points is never proposed below 4, and `files_changed` points,
step points and bands are never proposed.

Routing keeps hard tasks away from weak models and hard work is split first, so
the harder questions get few results; many come from small pieces.

Commands, in the TUI:

| `/stats difficulty …` | Effect |
|---|---|
| (nothing) | active rubric, results per question, progress, last analysis, pending proposal, easy tasks that were not clean |
| `history` | every version with date, source and change |
| `apply`, `dismiss` | activate or drop the pending proposal |
| `set <key> <value>` | change one number: a question id, `files_changed.<from>`, `steps.<from>`, `medium_from` or `hard_from`, from 0 to 20 |
| `rollback` | return to the version the active one replaced |

Only the user can change the rubric: `nanopi stats difficulty` shows it and
`history`, but refuses the rest, because a model can run shell commands. Every
change is a numbered version, old versions are kept, and stored tasks keep their
rating. A pending proposal is dropped when the active version changes. Dispatches
use the new version at once. The orchestrator's prompt lists the points, so it is
rebuilt before the next turn and the prompt cache restarts once. Other running
nanopi processes score new dispatches with the change too, but may show the old
numbers until they dispatch or restart.

## Stale writes (ISO-03)

Each process tracks the files it has read. If another process (for example a
sibling child) changes a file after it was read, `edit`/`write` refuse with
"file changed since you read it" and the model must re-read first.

## Shutdown

Every child is killed (whole process group, SIGKILL) when:
- the parent turn is cancelled or the tool call is dropped,
- the TUI quits,
- print mode finishes,
- print mode receives SIGINT (exit 130) or SIGTERM (exit 143),
- a child times out.

## Agents strip (TUI)

A read-only strip shows every live agent at a glance while any are running or
queued. It sits at the bottom of the dock, under the footer (Claude Code
style), and is hidden whenever the current run has no live agents:

```
● main  3 agents working · ctrl+g details
○ yearning-dump        read raw.json                                 12s
○ msg-framework-dev    bash cargo test                             1m05s
○ write release notes  queued                                         0s
```

The first row is the main flow (the orchestrator) with a count of the agents
it is waiting on. Each worker row shows the agent's name (its `description`
label, else `#id`), its live status — the latest tool call while running,
refreshed about once a second, or `queued`/`starting…` — and its elapsed time.
The row colour carries the state (cyan running, grey queued). Once an agent
reaches a terminal state (done, failed, stopped, limit reached, interrupted)
it disappears from the strip on the next refresh — its report is still
delivered to the conversation through the normal injection path; the strip
itself is not where you read results.

There is no "waiting for permission" state: children run with `--approve` or
`--distrust` decided at dispatch and never prompt, so the strip has nothing to
approve or deny (display-only, UI-03).

At most 3 worker rows are shown — running agents first, then queued. With more
than 3 live agents the last row folds the rest into `+K more (R running)`.

`Ctrl+G` prints a full detail block (activity history, turns/tokens,
worktree/branch, report path) for the live agents into scrollback; `Ctrl+G` or
`Esc` closes it.

On narrow terminals (under 40 columns) the status text drops first, then the
name is truncated; on short terminals (under ~15 rows) the strip shows only
its `● main` row (D-08).

The `Ctrl+G` binding (`ActionId::ToggleAgentsStrip`) is configurable through
the same keybindings/settings menu as every other action — see `src/keys.rs`.

### Manual test

See `docs/v0.13-manual-test-plan.md` for the consolidated manual E2E plan
(QA-01), which includes this strip's Ctrl+G rows alongside orchestrator
mode, worktree merge, and the dispatch/amend/stop/continue control flow.

## Inspecting agents (`/agents`)

The strip briefly keeps agents that just finished before dropping them.
`/agents` covers every agent of the current run, finished ones included, for as
long as the session lasts (the registry keeps them). All of it is read-only and works while
a turn is streaming.

- **`/agents`** opens a picker over all agents, including finished ones.
  `Up`/`Down` move, typing filters by name, id or state, and `Enter`
  opens the selected agent's read-only panel. `Esc` closes the picker without
  cancelling the turn or touching an agent. Active agents appear first, then
  finished agents. With no agents it prints `no agents in this session`.
- **`/agents <id>`** opens the same panel directly, for example `/agents a3`.
  Unknown IDs produce a one-line message. The panel is read-only and starts on
  the agent's **dispatch brief**: the task exactly as it was dispatched (the
  `## Task` body of the archived `brief.md`; front matter — model, account,
  routing fields — is never shown) plus the `plan.json` steps when the dispatch
  carried a plan, with a plain line when the archive or the plan is missing.
  Steps are grouped under their goal (`goal 1: … · k/n`), with a note that
  progress counts plan steps 1–N; submitted steps are ticked with their time
  and the first line of their summary, and the current (first unsubmitted)
  step is highlighted. Only `plan.json` and the at most 12 step-file headers
  are read, and only when they change.
  `Tab` cycles **brief → model calls → activity → timeline → timeline · detail
  → brief**: the first `Tab` opens this agent's own per-request response page
  (one entry per provider request of *this* agent — total request time, wait
  for response headers, receive response body, retries, in flight and unknown;
  no global averages), then the live transcript and the post-run timeline.

  On that per-request page each request row shows its number, its time point
  (`+12.4s` from the first request), the total request time and the result;
  `try` rows are indented under it and tool rows deeper still and marked
  `tool …`, so a model request and a bash call are told apart at a glance
  (tool errors stay red). The HTTP status and the stream result are separate
  facts — `HTTP 200 · body 2.5s`, and a body that did not finish says
  `stream cancelled` / `stream error` / `stream timeout` — never a combined
  `failed HTTP 200`. An old archive whose request ended `ok` while its body
  span was recorded `cancelled` (a writer bug of those days) reads
  `ended, not recorded (old journal)` and is not marked as an error. A
  request with no linked tools says `text-only reply` only when its own
  process recorded the tool→request links; when the journal is capped, holds
  unlinked tool calls, or that process recorded no links, it says
  `tool linkage unknown` instead. The ETA is unknown while the journal is
  capped, and a worker the panel already knows is finished — even when the
  journal never recorded a `run_end` — never reads as `in flight` or
  `running`, but as `end not recorded`.

  `PgUp`/`PgDn` scroll whatever is shown (on a Mac keyboard those are
  <kbd>Fn</kbd>+<kbd>↑</kbd>/<kbd>↓</kbd>), `Shift+↑`/`Shift+↓` page and
  `Home`/`End` jump to the top/bottom. The panel has a focus: opening it
  gives the keyboard to the panel (double border, `● focus` in the title,
  the input box shows no cursor). While the panel is focused `Esc` only
  closes it — it never interrupts a running turn — and `[` / `]` switch to the
  previous / next agent in the same panel. <kbd>F2</kbd> (rebindable in
  `/settings` → Keybindings as "Switch focus") returns the keyboard to the
  prompt, where every key behaves as without a panel. `/agents close-panel`
  (hidden old spelling: `/agents close`) also closes it, and `/agent` is
  accepted as an alias of `/agents`. Some terminals never report F-keys;
  rebind the key then.
- **`/agents list`** lists all agents in this run under `── active ──`
  (running or queued) and `── finished ──`. Each appears once, with its ID,
  codename if present, state, elapsed time, and a short task label. Known
  historical codenames have a short Chinese biography on the following line.

The selected agent's transcript and report remain in its archive directory;
profile routing decisions are recorded in its `brief.md`.

## Esc and stopping agents

In the TUI, `Esc` (and `Ctrl-C` while a turn is streaming) interrupts **the
orchestrator's own turn and nothing else**. Dispatched agents keep running,
whichever way they were dispatched: `background: true`, `background: false`,
`parallel` and `chain` all run the agent on a task of its own that the tool
call merely waits for, so cancelling the turn drops the wait and not the agent.
A `chain` keeps going too: later steps still start. When the agents finish,
their reports reach the conversation like any background agent's, as a new
turn. The cancelled `agent` call itself returns nothing to the model; what the
model reads in its place says the agents were **not** stopped and will report
(so it does not dispatch them again).

If agents are running when you press `Esc`, the `Operation aborted` line says
so: `Operation aborted  (2 agents still running — /agents stop to stop them)`.

Agents are stopped only by:

- **`/agents stop <id|name-prefix>`** — stop one agent. An id is `a3`; a name is
  a prefix of the name the strip shows, case-insensitive, and must match
  exactly one live agent (otherwise nothing is stopped and the candidate ids
  are listed). Works while a turn is streaming.
- **`/agents stop all`** — stop every live agent.
- **The orchestrator's `stop_agent`**, when you ask it to.
- **Quitting nanopi** (`/quit`, `Ctrl-D`, SIGTERM/SIGHUP): the orderly shutdown
  kills every agent's process group.

`/agents stop` prints which ids it stopped. An unknown or already-finished id
(or a name that matches nothing, or several agents) is a one-line message, not
an error: the TUI carries on. A stopped agent ends `stopped` with a partial
report, which is delivered like any other. `/agents clean` still prunes the
on-disk archive. `/agents` (the picker) and `/agents <id>` are how you look at
an agent before deciding to stop it.

Non-interactive runs are unchanged: in `nanopi -p`, `Ctrl-C` stops every agent,
and a foreground dispatch dies with the process that is waiting for it.

## Orchestrator mode

The default main flow of the TUI (ORC-01..05): the main agent is a hybrid
orchestrator. It scouts the code and environment to scope each job and write a
precise brief, handles small lookups and checks itself when that is faster
than dispatching, and delegates everything that changes files or is
substantial to dedicated agents created via the `agent` tool, which it
monitors and whose results it synthesises. Its prompt caps solo work at about
eight tool calls before it should hand the rest to an agent.

- **Toggle:** `/orchestrator on|off` sets it explicitly; bare `/orchestrator`
  shows the current mode, and anything else prints `Usage: /orchestrator [on | off]`
  without changing state. Profiles are chosen and inspected with
  `/profile use [name]` and `/profile show`. Toggling mid-session takes effect from the next turn and
  never touches already-running agents.
- **Config key:** `[experimental] orchestrator = true` (default) sets the
  startup value; set it to `false` to start in the classic single-agent mode.
  TUI only — print mode (`-p`) ignores it entirely, so a scripted run is never
  restricted.
- **Exact toolset:** `agent`, `list_agents`, `stop_agent`, `send_message`,
  `pause_agent`, `resume_agent`, plus `read`, `grep`, `find`, `ls` and `bash` — hand-registered (never
  derived by filtering a broader set; a test asserts the exact name list).
  `write` and `edit` are not registered, and plugin and MCP tools never enter
  this set. `bash` is unrestricted at the tool level; the prompt confines it
  to inspection and quick checks (no redirects into files, `sed -i`, commits
  or installs), so this is a prompt-level boundary, not a sandbox.
- **Off-mode guarantee:** with the mode off, the system prompt and tool
  specs sent to the provider are byte-identical to the pre-orchestrator
  (v0.12) behavior — pinned by a snapshot test.
- **Status line:** the badge marks the deviation, not the default. In
  orchestrator mode (the default) there is no badge; turning it off shows
  `⎈ solo` next to `think:` and the vendor name.

## Known gaps

- If the parent nanopi is itself SIGKILLed (or crashes hard), children die via
  `PR_SET_PDEATHSIG` (SIGKILL), but bash grandchildren they started may be
  orphaned and keep running.
- `PDEATHSIG` is Linux-only. On other unix targets the child polls
  `getppid()` instead, which is slower to notice.
