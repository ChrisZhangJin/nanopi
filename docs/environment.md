# Environment variables

Every environment variable nanopi reads or sets, checked against the code
(source file in each row). Per-subsystem details stay in their own docs; this
is the one list.

**Precedence** is per variable; there is no single global rule. The ones that
matter: `NANOPI_BASE` > `NANOPI_HOME` > saved locator > `~/.nanopi`;
`--profile` > `NANOPI_PROFILE` > `active_profile` file > `default`;
`NANOPI_FEEDBACK` > `settings.toml` > on; at startup, `--model`/`--base-url`/
`--api-key` > `OPENAI_*` > the profile's config values (after `/profile use`
the profile wins and `OPENAI_*` only fill keys it leaves unset).
Whether a row trims whitespace or ignores empty values is stated in the row.

## User-settable

| Variable | Purpose | Accepted values / format | Default / when unset | Source |
|---|---|---|---|---|
| `NANOPI_BASE` | Data root (config, sessions, skills, MCP...). Names the root itself, not its parent. | Directory path; empty is ignored. | Falls through to `NANOPI_HOME`. | `src/paths.rs` |
| `NANOPI_HOME` | Legacy spelling of the data root; also what tests use. | Directory path; empty is ignored. Used only when `NANOPI_BASE` is unset or empty. | `~/.nanopi-base` locator if present, else `~/.nanopi` (OS home dir). | `src/paths.rs` |
| `NANOPI_PROFILE` | Active config profile. Agent children inherit it. | `[A-Za-z0-9_-]{1,64}`; whitespace trimmed; empty ignored. Unknown or invalid name is a startup error (exit 2). | `active_profile` file, then `default`. `--profile` wins over it. | `src/profile.rs`, `src/main.rs` |
| `NANOPI_SHELL` | Shell used by the bash tool and hooks (`<shell> -c`). | Any command name or path; blank (after trim) is ignored. Not checked for existence. | First of `bash`, `sh` found on `PATH` (absolute path used); `sh` if neither. Resolved once per process. | `src/util/shell.rs` |
| `NANOPI_FEEDBACK` | Turns feedback collection (review queue, decision history, ratings) on or off. | Trimmed, case-insensitive: `1`/`on`/`true`/`yes`, `0`/`off`/`false`/`no`. Anything else is ignored. | Falls back to `[feedback] enabled` in `settings.toml`, then on. A valid value wins over the file, and `/feedback on\|off` prints a note when it is overridden. | `src/feedback.rs`, `src/mode/tui.rs` |
| `NANOPI_GOAL_MODEL` | Model name for the `/goal` evaluator, on the same endpoint (base URL, key) as the session. | Model name; blank (after trim) ignored. | The session's model. Read by the TUI `/goal`, `-p "/goal ..."` and `--worker` goal checks. | `src/mode/print.rs`, `src/mode/tui.rs` |
| `NANOPI_GOAL_CRITERIA` | Exact goal criteria for a headless `nanopi -p "/goal <condition>"` run. | One criterion per line: `requirement => evidence`. Blank lines and `#` comments skipped. A malformed line aborts the run. | Criteria derived from the condition and printed on stderr. Not read by the TUI. | `src/mode/print.rs`, `src/goal.rs` |
| `NANOPI_INLINE_IMAGES` | Force iTerm2-protocol inline images on or off. | Exactly `iterm2` (force on) or `off` (force off), case-sensitive. Any other value is treated as unset. | Autodetect: not a TTY -> off; `TMUX` set -> off; `NEXUSTERM_INLINE_IMAGES=iterm2`, `TERM_PROGRAM` = `iTerm.app`/`WezTerm`, or `LC_TERMINAL=iTerm2` -> on; otherwise the terminal is queried (XTVERSION). | `src/mode/inline_image.rs` |
| `NANOPI_DNS` | Explicit DNS servers (for hosts with no usable `/etc/resolv.conf`, e.g. Android with the musl build). | Servers separated by comma, space, tab or `;`: `IP` or `IP:port` (port default 53; IPv6 must be bracketed to carry a port). `system` (case-insensitive) forces the platform resolver. An unparseable value falls through to the next source. | `<nanopi home>/resolv.conf` (`nameserver <ip>` lines), then the system resolver. A one-time note is printed if there is no `/etc/resolv.conf` and no `NANOPI_DNS`. | `src/net.rs` |
| `NANOPI_NO_RIPGREP` | Force the built-in `grep` tool instead of `rg`. | Any non-empty value other than `0`. | Use `rg` from `PATH` when present. Resolved once per process. | `src/tool/grep.rs` |
| `NANOPI_DEBUG` | Print otherwise-silent background failures. | Presence only: any value, including empty, enables it (docs use `1`). | Silent. Currently gates feedback-write failures and review-pipeline failures. | `src/feedback.rs`, `src/review_pipeline.rs` |
| `NANOPI_STREAM_IDLE_TIMEOUT_SECS` | Longest silence allowed between body chunks of a streamed provider response, after headers arrived. Data and SSE heartbeats (`: ping`) both reset it. On expiry the turn fails with `stream idle timeout`, classified as a transient network timeout (retried if nothing was streamed yet). | Whole seconds as a `u32`, whitespace trimmed. `0` disables the timer. Anything else (empty, negative, fractional, too large) is ignored. | 120 s. Read when a provider is built. Separate from the fixed 60 s wait for response headers and the fixed 2 s grace for EOF after the model's finish marker. | `src/provider/sse.rs`, `src/provider/openai.rs`, `src/provider/anthropic.rs` |
| `NANOPI_DIAGNOSTICS_DIR` | Turn on local performance and stall diagnostics, written under this directory (same as `--diagnostics DIR`; the flag wins). Off unless explicitly set; level `basic` once on. | A directory path. Created `0700` if missing; an existing one must be a real (non-symlink) directory with no group/other permissions. Empty counts as unset. | Off: no files, every hook is a no-op. If the directory cannot be used, nanopi prints `diagnostics disabled: …` and runs the command normally. One `run-<uuid>` subdirectory per process; 2 MiB x 3 rotating `events*.jsonl` files (`0600`) plus `summary.json`; the newest 8 completed and 8 abandoned runs are kept. Summarize with `nanopi --diagnostics-summary DIR`. | `src/main.rs`, `src/diagnostics/mod.rs` |
| `NANOPI_DIAGNOSTICS_LEVEL` | How much diagnostics record when enabled (same as `--diagnostics-level`; the flag wins). | `basic` or `detailed`, case-insensitive, whitespace trimmed. Anything else prints a warning and uses `basic`. | `basic`: fixed categories and numbers only (durations, bytes, counts, attempt, HTTP status, queue depths, RSS). `detailed` (opt-in, for local troubleshooting) adds bounded text with best-effort masking (each capped at 200 chars): tool name, bash command prefix (80 chars; URL tokens, Bearer/authorization values, key-like high-entropy runs and `NAME=value` values masked), model, account, provider error text, retry/auto-continue reason, file basename (the `file` field drops the directory), session id. Prompts, replies, tool output, file contents, credentials, env values and URLs are not deliberately collected, but can appear incidentally: truncation and masking do not guarantee removal of secrets, paths, quoted/positional command arguments, or user data echoed back in provider errors. This applies to `events*.jsonl`, `summary.json` and `--diagnostics-summary` output alike; review and redact before sharing, and turn `detailed` off after troubleshooting. Ignored when diagnostics are off. | `src/main.rs`, `src/diagnostics/mod.rs` |
| `NANOPI_RUN_ID` | Make this process join an existing agent run instead of starting a new one. | `YYYYMMDD-HHMMSS-<8 hex>` (a run id), trimmed. A malformed value is ignored with a debug note. | A fresh run id. nanopi never sets this itself; it removes it from child agents and MCP stdio servers. | `src/agent_registry.rs`, `src/archive.rs` |
| `HOME` | Home directory for `~` / `$HOME` expansion in config paths and the status line. | Path; empty ignored. | OS home directory (via the `dirs` crate; the only source on Windows). The default data root also comes from the OS home directory. | `src/paths.rs`, `src/render/status_line.rs`, `src/wasm/mod.rs` |
| `PATH` | Lookup of `bash`/`sh` and `rg`. | Standard. | Inherited. | `src/util/which.rs`, `src/util/shell.rs` |

`--dream-home <abs path>` (hidden flag, requires `--dream-schedule`, used by
scheduled Dream jobs; must be absolute) sets **both** `NANOPI_BASE` and
`NANOPI_HOME` in the process to that path, outranking inherited values
(`src/main.rs`). With either variable set, `nanopi` refuses to migrate the
data root (`src/base.rs`).

Terminal hints read only for `NANOPI_INLINE_IMAGES` detection:
`NEXUSTERM_INLINE_IMAGES`, `TERM_PROGRAM`, `LC_TERMINAL`, `TMUX`,
`SSH_CONNECTION`, `SSH_TTY` (`src/mode/inline_image.rs`).

## Provider credentials and dynamic names

| Variable | Purpose | Accepted values / format | Default / when unset | Source |
|---|---|---|---|---|
| `OPENAI_API_KEY` | API key. | Secret string. | At startup `--api-key`, then this, outrank the profile's `api_key`/`api_key_file` and a named account's key. With neither set, the profile or account key is used. Also set by the parent in each worker child to that worker's routed key (and removed from `verify` commands). | `src/main.rs`, `src/account.rs` |
| `OPENAI_BASE_URL` | Endpoint base URL. | URL. | `--base-url`, then this, then config `base_url` (legacy profiles: then `https://api.openai.com/v1`). For a named account, a URL different from the account's requires `--api-key` or `OPENAI_API_KEY`. | `src/main.rs`, `src/account.rs` |
| `OPENAI_MODEL` | Model id. | Model name. | `--model`, then this, then config `model` (at startup this outranks config; the first-run wizard starts only when model, key and base URL are all unresolved). | `src/main.rs`, `src/account.rs` |
| `key_env` in `accounts.toml` | Name of the variable holding an account's key. | Non-empty, no `=` or NUL. Exactly one of `key_file`, `key_env`, `keychain_service`, `key` per account. | Unset variable -> "credential variable NAME is unset". The name is removed from every worker child's environment. | `src/account.rs`, `src/tool/agent.rs` |
| `key_env` in `[orchestrator.decision]` | Bearer key for the decision service. | Letters, digits, `_`; must not start with a digit; a pasted secret is rejected. | Optional. Unset or blank at call time -> Auto routing falls back to random. | `src/config.rs`, `src/decision.rs` |
| `${NAME}` in `mcp.json` `url` / `headers` | Secrets for remote MCP servers. | `NAME` = `[A-Za-z_][A-Za-z0-9_]*`. Unset is an error; set but empty expands to nothing. `$NAME` is literal; `$${` escapes. | Names referenced are removed from child agents' environments, except `PATH`, `HOME`, `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `TMPDIR`, `TMP`, `TEMP`, `OPENAI_API_KEY` and `NANOPI_*`. | `src/mcp/credentials.rs`, `src/tool/agent.rs` |

## Internal (set by nanopi — do not set manually)

| Variable | Set by | Read by | Notes | Source |
|---|---|---|---|---|
| `NANOPI_AGENT_ID` | Parent, for every agent child. | Agent-mode detection, hook payloads, MCP child channel, read-only memory in children. | Removed for background workers (`--worker`) and `verify` commands, so they behave like a user's terminal. | `src/tool/agent.rs`, `src/main.rs`, `src/mcp/ipc.rs`, `src/memory/tools.rs`, `src/agent/hook.rs`, `src/background.rs`, `src/worktree.rs` |
| `NANOPI_ROLE` | Parent: `worker` for agent children; `reviewer` for review-pipeline children. | `worker` makes a child skip migration/account loading, require an explicit model, base URL and key, and mark replay-unsafe tool calls. `reviewer` is only set, never read. | Removed for `verify` commands. | `src/tool/agent.rs`, `src/review_pipeline.rs`, `src/main.rs`, `src/agent/loop_.rs`, `src/worktree.rs` |
| `NANOPI_PARENT_PID` | Parent: its own pid. | Child (unix): exits with code 1 if its parent pid differs (a parent-death guard). | Removed for MCP stdio servers, background workers and `verify` commands. | `src/tool/agent.rs`, `src/main.rs`, `src/mcp/stdio.rs`, `src/background.rs`, `src/worktree.rs` |
| `NANOPI_PROFILE` | Parent, for agent children and background workers: the parent's active profile. | Startup profile resolution (see above). | Always overwritten for children. | `src/tool/agent.rs`, `src/background.rs`, `src/profile.rs` |
| `NANOPI_MCP_SOCKET` | Parent, unix only, when the session has an MCP channel. | Child's MCP proxy client. | Absent without MCP servers; a child then fails fast with a clear error. | `src/mcp/ipc.rs`, `src/tool/agent.rs` |
| `NANOPI_WORKER_DIR` | Parent: the worker's own directory. | Worker: appends retry-wait events to `events.jsonl` there. | Unset -> telemetry skipped. | `src/agent/worker_events.rs`, `src/tool/agent.rs` |

Other variables nanopi sets on helper processes: `LC_ALL=C` on the
`crontab -l` call used for Dream scheduling (`src/memory/schedule/cron.rs`).
The profile editor and the decision-service status line also check whether a
configured key variable is set (presence only, never the value) and show
"set in this environment" / "key from $NAME" (`src/mode/profile_editor.rs`,
`src/mode/tui.rs`).

## Hook scripts

Hook commands run as `<shell> -c <command>` with a **cleared** environment:
the parent's whole environment is re-added, then the variables below
(`src/agent/hook.rs`). Because of that, hooks in an agent child also see the
Internal variables above.

| Variable | Value | Set for |
|---|---|---|
| `NANOPI_EVENT` | Event name, PascalCase: `ToolExecutionStart`, `ToolExecutionEnd`, `Input`, `BeforeAgentStart`, `TurnStart`, `TurnEnd`, `MessageEnd`, `SessionStart`, `SessionShutdown`, `SessionBeforeCompact`, `SessionCompact`. | All events. |
| `NANOPI_CWD` | The agent's working directory. | All events. |
| `NANOPI_SESSION_ID` | Session id. | Session events always; turn/tool events when a session id is known (the agent loop always passes one). |
| `NANOPI_TOOL_NAME` | Tool name for `ToolExecution*`; for `BeforeAgentStart`/`TurnStart`/`TurnEnd`/`MessageEnd` it carries the turn number; empty for `Input`. | Not set for the four session events. |
| `NANOPI_TOOL_CALL_ID` | Provider's tool call id. | `ToolExecutionStart`/`ToolExecutionEnd` only. |

## Build-time

Not runtime configuration; baked into the binary and shown by `--version`.

| Variable | Meaning | Source |
|---|---|---|
| `NANOPI_COMMIT` | `git rev-parse --short=7 HEAD`, plus `-dirty` if `src`, `assets`, `Cargo.toml`, `Cargo.lock`, `VERSION` or `build.rs` have uncommitted edits; `unknown` without git. | `build.rs`, `src/lib.rs` |
| `NANOPI_BUILD_DATE` | `YYYY-MM-DD` (UTC) of the build. Honors `SOURCE_DATE_EPOCH` for reproducible builds. | `build.rs`, `src/lib.rs` |

`build.rs` also reads `SOURCE_DATE_EPOCH` (seconds since the epoch) and
Cargo's `CARGO_MANIFEST_DIR`; neither is read by the running binary.

## Testing notes

Integration tests that spawn `nanopi` must not inherit the developer's or a
parent agent's environment. Use `env -u` / `.env_remove(...)` for every
inherited `NANOPI_*` (in particular `NANOPI_BASE`, which **outranks**
`NANOPI_HOME`, plus `NANOPI_PARENT_PID`, `NANOPI_PROFILE`, `NANOPI_AGENT_ID`,
`NANOPI_ROLE`, `NANOPI_MCP_SOCKET`, `NANOPI_RUN_ID`, `NANOPI_FEEDBACK`,
`NANOPI_DNS`, `NANOPI_SHELL`) and the `OPENAI_*` variables, then set
`NANOPI_HOME` to an empty temp dir. A leaked `NANOPI_PARENT_PID` together
with `NANOPI_AGENT_ID` (or `--brief`) makes the spawned process exit at
startup because its parent pid does not match; a leaked `NANOPI_AGENT_ID`
alone puts it in agent mode.
Unit tests use `crate::TempNanopiHome` (`src/lib.rs`): it takes the
process-wide test lock, points `NANOPI_HOME` at a fresh temp dir, and restores
the previous value on drop, even after a panic. Do not hand-roll
`set_var("NANOPI_HOME", ...)`.

## Security

Never log or print the value of a key variable (`OPENAI_API_KEY`, any
`key_env` / `${NAME}` variable). Diagnostics name the variable only
("credential variable NAME is unset"); `ResolvedEndpoint`'s `Debug` omits the
key, and the MCP layer shows templates or masked forms, never expanded values.
Child agents do not inherit account `key_env` variables or `mcp.json`-referenced
secrets; they receive only their routed endpoint's key as `OPENAI_API_KEY`.
This is hygiene, not a sandbox: a child with `bash` can still read files.

## Unverified

None. Every row above was read from its code path. `NANOPI_TEST_*` and
`NANOPI_M7_*` are test-only and intentionally not listed.
