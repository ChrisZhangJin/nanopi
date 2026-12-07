# SystemOne decision history: local schema contract

nanopi asks an optional SystemOne decision service which worker to use for an
Auto dispatch. That request is the **only** online step. Outcomes are never
sent over the network by nanopi. They are recorded in the local ratings
database, and `tools/systemone-sync` (a separate tool, run manually or from
cron) reads them and reports them to the service.

This document is the stable contract for that database: table and column
names, types, what each state means, and how rows link together. Changing a
name or meaning is a breaking change; add columns instead.

## Location and versioning

- File: `<nanopi_home>/feedback/ratings.db` (SQLite; dir 0700, file 0600).
- Schema version: `PRAGMA user_version`. The decision tables were added in
  **v3**, `review_queue` in **v4**. Older databases (v1, v2, v3) migrate in
  place; existing rows are not changed.
- A database whose version is newer than the running nanopi is refused, so
  an older nanopi never writes to a schema it does not understand.

## Feedback switch

`/feedback off` (`[feedback] enabled = false` in `settings.toml`, or
`NANOPI_FEEDBACK=0`) pauses decision-history recording as well as ratings: no
`decisions` / `decision_attempts` rows are written while it is off, no agent is
queued for review and the background review pipeline pauses (pending
`review_queue` rows stay pending and resume when it is back on). Nothing
is deleted, so `tools/systemone-sync` simply finds no new rows for that
period.

## Ratings are per model

The `ratings` table evaluates **models**, not agents: agent ids (`a1`, `a11`)
are reused across runs and mean nothing on their own. Group ratings by the
model identity: the last `/`-separated segment of `model`
(`anthropic/claude-haiku-5-5` and `office/anthropic/claude-haiku-5-5` are both
`claude-haiku-5-5`). New rows store that segment; when reading, apply the same
rule to old rows so they land in the same group. `account` stays as recorded
and is not part of the identity. `/feedback models` does this grouping; each
`rating.json` carries the identity as `model_label`.

## Tables

### `decisions`: one row per SystemOne decision

| column | type | meaning |
|---|---|---|
| `decision_id` | TEXT PRIMARY KEY | `x_systemone.decision_id` returned by the service. |
| `created_at` | TEXT NOT NULL | Local time, RFC 3339, when the decision was recorded. |
| `session_id` | TEXT NULL | Parent session, when known. |
| `agent_id` | TEXT NULL | Agent id (the archive directory name, for example `a9`). |
| `archive_dir` | TEXT NULL | Absolute path of the agent's archive directory. |
| `service_host` | TEXT NULL | `host` or `host:port` of the service. **Never** a path, query, credentials or scheme. |
| `chosen_model` | TEXT NULL | The `choice` SystemOne returned (worker id, `account/model`). |
| `explore` | INTEGER NULL | `1` when SystemOne marked the decision as exploratory. |
| `needs_review` | INTEGER NULL | `1` when SystemOne asked for review. |
| `tier` | TEXT NULL | `x_systemone.tier` as returned (for example `cheap`). |

Rows are written with `INSERT OR IGNORE`: a repeated `decision_id` (a resumed
run, or `/agents continue`) never duplicates or overwrites the decision.

### `decision_attempts`: one row per provider attempt under a decision

| column | type | meaning |
|---|---|---|
| `id` | INTEGER PRIMARY KEY AUTOINCREMENT | Local row id. |
| `decision_id` | TEXT NOT NULL | Links to `decisions.decision_id`. |
| `attempt_index` | INTEGER NOT NULL | `1` for the first route, `2`, `3`, … for each failover. |
| `model_used` | TEXT NOT NULL | Worker id that ran this attempt (`account/model`). |
| `escalated_from` | TEXT NULL | On a failover attempt, the worker the previous attempt used. |
| `failure_kind` | TEXT NULL | Why the attempt ended early (see below). |
| `latency_ms` | INTEGER NULL | Worker execution time for the attempt, when known. |
| `end_state` | TEXT NULL | How the attempt ended (see below). |
| `verify_outcome` | TEXT NULL | Worktree outcome of the run, when known (see below). |
| `created_at` | TEXT NOT NULL | Local time the row was first written. |
| | UNIQUE(`decision_id`, `attempt_index`) | One row per attempt. Writes are upserts, so resumes never duplicate history. |

### `review_queue`: one row per finished agent queued for review (v4)

Every worker that reaches a terminal state after running at least 120 s is
queued here when feedback is on. A background pipeline takes one row at a
time (strictly serial, oldest `enqueued_at` first) and has a read-only
reviewer agent rate it; the result is a `ratings` row with rater
`reviewer:<model label>` and a `rating.json` in the agent's archive dir.
Reviewer runs and chain supervisors are never queued.

| column | type | meaning |
|---|---|---|
| `archive_dir` | TEXT PRIMARY KEY | Absolute path of the reviewed agent's archive directory (links to `ratings.archive_dir`, `decisions.archive_dir`). Inserted with `INSERT OR IGNORE`, so an agent is queued at most once. |
| `agent_id` | TEXT NULL | Agent id at enqueue time (informational; reused across runs). |
| `enqueued_at` | TEXT NOT NULL | Local time, RFC 3339. FIFO key. |
| `state` | TEXT NOT NULL | `pending`, `running`, `done`, `failed`, `skipped` (CHECK constraint). |
| `attempts` | INTEGER NOT NULL DEFAULT 0 | Review attempts started. |
| `last_error` | TEXT NULL | Why the last attempt failed (timeout, unparseable output, validation). |
| `updated_at` | TEXT NULL | Local time of the last state change. |
| `owner_pid` | INTEGER NULL | Process running the review while `running` (crash recovery). |

States: `pending` waits for the pipeline; `running` is being reviewed; `done`
has a rating; `failed` used up all 3 attempts (a failed attempt goes back to
`pending` until then); `skipped` cannot be reviewed (for example its archive
dir is gone). A row left `running` by a process that is no longer alive goes
back to `pending` at the next start, without using up an attempt.

## Value meanings

`failure_kind` is set on the attempt that **failed** (the one a failover
moved away from):

| value | meaning |
|---|---|
| `rate_limit`, `server`, `auth`, `billing`, `connect`, `network`, `model_unavailable`, `other` | Provider failure kinds, as nanopi classifies them (`ErrorKind`, snake_case). |
| `blocked_budget` | Route blocked before running: budget exhausted. |
| `blocked_circuit` | Route blocked before running: account circuit open. |
| `blocked_disabled` | Route blocked before running: disabled by a profile rule. |
| `blocked_health` | Route blocked before running: any other health block. |

`end_state` is the agent's final state (`AgentState`), written on the last
attempt:

| value | meaning |
|---|---|
| `queued`, `running` | Not finished. Normally not seen; an interrupted run may leave one. |
| `done` | The worker completed. |
| `limit_reached` | The worker stopped at a turn or token limit. |
| `failed` | The worker failed. A failover attempt that failed is also `failed`. |
| `stopped` | Stopped by the user or parent. |
| `interrupted` | The process was interrupted (crash or kill). |

`verify_outcome` is the worktree outcome of the run, when isolation was used:

| value | meaning |
|---|---|
| `removed` | No changes; worktree removed. |
| `merged` | Changes merged cleanly into the main tree. |
| `conflict` | Merge conflict; nothing merged. |
| `pending` | Still waiting for the merge to be applied. |
| `verify_failed` | The verification step failed. |
| `error` | The worktree could not be finished. |

`NULL` means the value was not known when the row was written. A later write
that has no value never erases a stored one.

## Linkage

- `decision_attempts.decision_id` → `decisions.decision_id`.
- `ratings.archive_dir` = `decisions.archive_dir` links a human or
  reviewer rating to the decision that routed that agent. Use this join
  rather than `agent_id`, which is reused across projects.

```sql
SELECT d.decision_id, d.chosen_model, a.attempt_index, a.model_used,
       a.failure_kind, a.end_state, r.verdict
FROM decisions d
JOIN decision_attempts a ON a.decision_id = d.decision_id
LEFT JOIN ratings r ON r.archive_dir = d.archive_dir;
```

## Recording rules

- Written locally only, by nanopi's dispatch path. Points: dispatch (attempt 1),
  each provider or blocked failover (failed attempt updated, next attempt
  inserted with `escalated_from`), and the end of the run (`end_state`,
  `verify_outcome`).
- Best effort. Writes run on a background thread in order, with a 250 ms busy
  timeout. A locked, read-only or broken database is skipped; it never fails
  or delays dispatch or worker completion. Set `NANOPI_DEBUG=1` to print
  skipped writes.
- No credentials, reply bodies, prompts or URLs are stored. `service_host`
  holds only `host[:port]`.
- Nothing is written in unit tests unless a temporary `$NANOPI_HOME` is set.

## How `tools/systemone-sync` reads this

The sync tool is planned as a separate Python 3 standard-library script. It is
not part of the Cargo build, and nanopi never invokes it. It is **not yet
implemented**; this section is the contract it must follow. It reads
`decision_attempts` joined to `decisions` (and to `ratings` by `archive_dir`),
sends each unsent attempt to the service's outcome endpoint, and keeps its own
ledger table (`systemone_outbox_sent`) in the same database. It never changes
the tables above.

## Network

nanopi sends **nothing** over the network for outcomes. The decision request
is the only online call, and it happens only when Auto is configured with
`[orchestrator.decision]`.
