# systemone-sync

Standalone tool that reports nanopi's locally recorded SystemOne decision
outcomes to the decision service (`POST <base-url>/v1/outcome`). nanopi itself
sends nothing over the network for outcomes; run this by hand or from cron.

Python 3 standard library only. Not part of the Cargo build; nanopi never
invokes it.

## Usage

```sh
export SYSTEMONE_URL=http://192.168.33.159:8765
export SYSTEMONE_TOKEN=...            # read only from the environment

./systemone_sync.py --dry-run         # print payloads as JSON lines, change nothing
./systemone_sync.py                   # send unsent outcomes
./systemone_sync.py --since 2026-12-01 --limit 50 --verbose
```

| option | default | meaning |
|---|---|---|
| `--db PATH` | `$NANOPI_HOME/feedback/ratings.db`, else `~/.nanopi/feedback/ratings.db` | ratings database |
| `--base-url URL` | `$SYSTEMONE_URL` (required unless `--dry-run`) | service base URL |
| `--token-env NAME` | `SYSTEMONE_TOKEN` | env var holding the bearer token |
| `--dry-run` | off | print payloads to stdout, send nothing, write nothing (DB opened read-only, no ledger table created) |
| `--since YYYY-MM-DD` | all | only decisions with `decisions.created_at` on/after this date |
| `--limit N` | unlimited | process at most N unsent payloads per run |
| `--timeout SEC` | 10 | per-request timeout |
| `--retries N` | 2 | retries for 5xx / timeout / connection errors (exponential backoff, capped at 8 s) |
| `--backoff SEC` | 0.5 | initial backoff, doubled per retry |
| `--verbose`, `-v` | off | progress on stderr (never the token) |

The token is sent as `Authorization: Bearer <token>`. It is never accepted on
the command line, printed, logged or stored. Redirects are not followed.

The last line of stdout is `sent N, skipped M (already sent or not final), failed K`
(in `--dry-run` it goes to stderr, so stdout is pure JSON lines).

## Exit codes

| code | meaning |
|---|---|
| 0 | ok (rows skipped as already sent or not final still count as ok) |
| 1 | some rows failed or were rejected by the service (4xx other than 401/403, or retries exhausted) |
| 2 | config, database or schema error (missing URL, bad `--since`, DB missing, `user_version` < 3, tables missing) |
| 3 | auth error: service answered 401/403; stopped at once, nothing more sent |
| 4 | service unreachable: 3 consecutive transport failures (after retries); stopped |

## Cron

```cron
*/30 * * * *  SYSTEMONE_URL=http://192.168.33.159:8765 SYSTEMONE_TOKEN=... /home/chris/workspace/nanopi/tools/systemone-sync/systemone_sync.py >>$HOME/.nanopi/systemone-sync.log 2>&1
```

Prefer a `0600` env file sourced by a wrapper script over putting the token in
the crontab. Running while nanopi is active is safe (`busy_timeout` 5 s; this
tool only writes its own ledger table).

## Schema contract

Reads `decisions`, `decision_attempts` and `ratings` as defined in
[`../../docs/systemone.md`](../../docs/systemone.md) (`PRAGMA user_version >= 3`).
It never modifies those tables. Its own ledger, created in the same database
outside `--dry-run`:

```sql
systemone_outbox_sent(key TEXT PRIMARY KEY, sent_at TEXT NOT NULL, http_status INTEGER, result TEXT)
```

Key = `<decision_id>:<attempt_index>:<signal>` (a revised rating appends
`:r<revised_count>`). Keys already in the ledger are skipped, so re-runs do
not resend. A 200 with `recorded: true` is stored with result `recorded`; a
non-auth 4xx is stored with its status and result `rejected` (so it is not
resent forever). 5xx / transport failures leave no ledger row and are retried on
the next run.

## Signal mapping

Attempts are processed in `attempt_index` order. `model_used` is that attempt's
model; `latency_ms` is included only when the DB has it; an attempt that has
`escalated_from` carries it in the payload.

| source | condition | signal | success |
|---|---|---|---|
| failed failover attempt | `failure_kind` set | `escalation` | false |
| final attempt | `done` + `verify_outcome` merged / removed | `tests_passed` | true |
| final attempt | `done` + `verify_outcome` verify_failed / conflict | `tests_passed` | false |
| final attempt | `failed` / `limit_reached` / `interrupted` | `retry` | false |
| final attempt | `stopped` | not reported | n/a |
| final attempt | `done` with no/other verify outcome (`pending`, `error`) | not reported by this signal | n/a |
| final attempt | `queued` / `running` / NULL | skipped, retried on a later run | n/a |
| latest rating (join `ratings.archive_dir = decisions.archive_dir`) | rater `user` | `user_feedback` | verdict |
| latest rating | rater `orchestrator` or starting with `reviewer` | `llm_judge` | verdict |

Rating verdict to success: `solved` true; `not_solved`, `solved_with_regressions`
false; `unsure` null (sent as JSON `null`). The rating's `model_used` is the final
attempt's model (or `decisions.chosen_model` when there are no attempts). Other
raters are ignored. A rating whose `revised_count` > 0 is keyed with
`:r<revised_count>`, so a revision is reported once more.

## Privacy

Only `decision_id`, model name, `success`, `signal`, `latency_ms` (and
`escalated_from`, a model name) are sent. Archive paths, prompts, rationales,
checklists, session/agent ids and the token are never sent.

## Tests

```sh
cd tools/systemone-sync && python3 -m unittest -v
```

Uses a temporary SQLite DB with the v3 schema and a local `http.server` mock.
