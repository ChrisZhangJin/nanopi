<div align="center">

# nanopi

**No Node. No Python. No `node_modules`.**

A coding-agent CLI you can `scp` onto a box that has no runtime —
a single ~4 MB static Rust binary, ported from [Pi](https://github.com/earendil-works/pi).
Runs on Alpine, on CentOS 6, and anywhere `npm install` isn't an option.

[![Release](https://img.shields.io/github/v/release/ChrisZhangJin/nanopi?style=flat-square&color=blue)](https://github.com/ChrisZhangJin/nanopi/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square)](LICENSE)
![Binary](https://img.shields.io/badge/binary-~4%20MB-brightgreen?style=flat-square)
![Static musl](https://img.shields.io/badge/static-musl-informational?style=flat-square)
![Rust](https://img.shields.io/badge/rust-stable-orange?style=flat-square&logo=rust&logoColor=white)
[![CI](https://img.shields.io/github/actions/workflow/status/ChrisZhangJin/nanopi/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/ChrisZhangJin/nanopi/actions/workflows/ci.yml)

**English** · [简体中文](README_zh.md)

<br>

<img src="https://raw.githubusercontent.com/ChrisZhangJin/nanopi/main/img/tui.png" alt="nanopi TUI screenshot" width="760">

<p><em>TUI on Linux (macOS / Linux terminal)</em></p>

<img src="https://raw.githubusercontent.com/ChrisZhangJin/nanopi/main/img/tui_win.png" alt="nanopi TUI screenshot (Windows)" width="760">

<p><em>TUI on Windows — captured from <code>nanopi.exe</code> on Windows 10/11</em></p>

</div>

---

## Why nanopi?

- 🚫 **Zero runtime dependencies** — no Node, no Python, no package manager.
  Download one file, `chmod +x`, run.
- 🖥 **Runs on ancient boxes** — glibc 2.12+ (CentOS 6), or the fully static
  musl build on Alpine and anything else
- 🪶 **~4 MB static binary** — musl + LTO + strip (the download is 1.6 MB,
  UPX-packed)
- 🧬 **PI-parity** — mirrors [Pi](https://github.com/earendil-works/pi)'s surface: JSONL sessions, hooks, skills, `-p`, `/fork`, `/resume`
- 🔌 **Multi-provider** — any OpenAI-compatible endpoint (DeepSeek, ollama, vLLM, …) plus native Anthropic; `provider` / `api_kind` in `config.toml` pick the vendor and wire protocol explicitly when the base_url sniff isn't enough. A **leading** `<think>…</think>` block in the reply text (R1-lineage models — R1, its distills, QwQ, GLM, etc. — served through any OpenAI-compatible endpoint) is split out and rendered as thinking; a `<think>` appearing after other text is left literal. `inline_think_tags = true | false` overrides the default (on).
- 🛠 **Streaming tool calls** — `read` / `write` / `edit` / `bash`, rendered live in a ratatui TUI
- 🪝 **Claude Code-protocol hooks** — JSON-on-stdin, exit-2-to-block shell hooks, using PI's event names (`tool_execution_start` / `tool_execution_end` / `input` / …)
- 🧠 **Agent Skills** — [spec-compliant](https://agentskills.io/specification) `SKILL.md` discovery + `/skill:name` expansion
- 🎛 **Orchestrator by default** — in the TUI the main agent scouts the code, handles quick lookups itself, and delegates real work to dedicated agents shown live under the input box

## Background — why nanopi exists

Pi is a great coding agent, but its upstream chose not to support
certain environments that real users need:

| Upstream issue | User request | Upstream status |
|---|---|---|
| [pi#8591](https://github.com/earendil-works/pi/issues/8591) | musl-linked builds for Alpine | not planned |
| [pi#6546](https://github.com/earendil-works/pi/issues/6546) | Avoid glibc version mismatch on older Linux | not planned |
| [pi#6075](https://github.com/earendil-works/pi/issues/6075) | Startup time is too slow | not planned |

Three separate people asked for musl builds, old-glibc compatibility and
a lighter startup; upstream closed all three as *not planned*. That is a
reasonable call for them — Pi targets modern machines — but it leaves the
old-hardware case unserved. **nanopi is a Rust rewrite for exactly that
case:**

- **Static musl build** — zero runtime deps, runs in Alpine containers
  (see [`release.yml`](https://github.com/ChrisZhangJin/nanopi/blob/main/.github/workflows/release.yml) for the CI matrix)
- **glibc 2.12+ (CentOS 6)** — the dynamic build covers old servers;
  the musl build covers everything else
- **~4 MB** — Rust + LTO + `opt-level = "z"` + `panic = abort` + strip;
  the published binary is UPX-packed down to 1.6 MB
- **Prebuilt for** `linux-x86_64`, `linux-x86_64-musl`,
  `linux-aarch64-musl`, `android-aarch64`, `macos-aarch64` and
  `windows-x86_64`. Each Linux and Android target also ships a `-wasm`
  variant with the plugin runtime compiled in.

## Install

### Prebuilt binaries

Grab a build from [Releases](https://github.com/ChrisZhangJin/nanopi/releases/latest):

```bash
# Adjust VERSION to the tag you want (e.g. v0.9.1)
VERSION=v0.9.1
curl -L -o nanopi \
  "https://github.com/ChrisZhangJin/nanopi/releases/download/${VERSION}/nanopi-${VERSION}-linux-x86_64-musl"
chmod +x nanopi
./nanopi --version
```

Per release, prebuilt binaries ship for:
- `nanopi-<ver>-linux-x86_64-musl` — fully static Linux, works on anything (recommended)
- `nanopi-<ver>-linux-x86_64` — dynamic glibc Linux, slightly smaller
- `nanopi-<ver>-linux-aarch64-musl` — static arm64: Raspberry Pi and
  arm64 servers
- `nanopi-<ver>-android-aarch64` — Android (Termux or `adb shell`).
  Prefer this over the musl build on a phone: it links bionic, so DNS
  resolves through the system resolver with no extra setup
- `nanopi-<ver>-macos-aarch64` — Apple Silicon (M1+)
- `nanopi-<ver>-windows-x86_64.exe` — Windows 10/11

Every Linux and Android asset above also has a `-wasm` twin (e.g.
`nanopi-<ver>-linux-x86_64-musl-wasm`) built with `--features wasm`. Take it
only if you use `[[extensions]]` WASM plugins — it carries the wasmtime
runtime and is ~7.2 MiB against the stock build's ~4 MB.

macOS and Windows are stock-only; for plugin support there, build from source with `cargo build --release --features wasm`.

### DNS on hosts without `/etc/resolv.conf`

nanopi resolves names with the bundled hickory resolver, which reads
`/etc/resolv.conf` and nothing else. Android has no such file — DNS is
done by netd — so a **static musl** build on a phone fails every request
with `error reading DNS system conf for hickory-dns: io error: os error 2`.

The `android-aarch64` asset handles this for you: on Android nanopi
switches off hickory and resolves through libc `getaddrinfo`, which on a
bionic-linked binary reaches netd. (Linking bionic is not sufficient on
its own — reqwest picks the resolver from a compile-time feature flag,
so the switch has to be made at runtime. See `src/net.rs`.) The static
musl build cannot do this: musl's own resolver reads the same missing
file and then defaults to `127.0.0.1:53`.

So on a phone, prefer `android-aarch64`. If you are on the musl build
instead, give it nameservers explicitly:

```bash
export NANOPI_DNS=223.5.5.5,119.29.29.29     # or any IP[:port] list
# or, persistently:
printf 'nameserver 223.5.5.5\nnameserver 119.29.29.29\n' > ~/.nanopi/resolv.conf
```

`NANOPI_DNS=system` forces the default behaviour, for a host that has a
working `/etc/resolv.conf` but a stale `~/.nanopi/resolv.conf`. Note that
explicit nameservers bypass any VPN's resolver, which can matter for
split-horizon DNS.

macOS Intel isn't prebuilt (GitHub runner supply is scarce); build from source with `cargo build --target x86_64-apple-darwin`.

On macOS the download is unsigned, so Gatekeeper blocks it. Clear the
quarantine attribute and ad-hoc sign it:

```bash
xattr -d com.apple.quarantine ./nanopi-<ver>-macos-aarch64 2>/dev/null || true
codesign --force --sign - ./nanopi-<ver>-macos-aarch64
```

### Build from source

```bash
# One-time host setup
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal
source "$HOME/.cargo/env"
rustup target add x86_64-unknown-linux-musl
sudo apt install -y musl-tools build-essential   # Debian/Ubuntu

# Build
cargo build --release --target x86_64-unknown-linux-musl
./target/x86_64-unknown-linux-musl/release/nanopi --version
```

## Quick start

```bash
export OPENAI_API_KEY=sk-...
export OPENAI_BASE_URL=https://api.deepseek.com/v1
export OPENAI_MODEL=deepseek-v4-flash

# Interactive TUI: resume the most recent session in this directory
nanopi

# One-shot -p mode (Claude Code semantics)
nanopi -p "read /etc/hostname and tell me what you see"

# JSON output for scripting
nanopi -p --output json "say hi"

# Prompt piped on stdin
echo "explain this error" | nanopi -p

# Resume: last session / by id / fork
nanopi --continue
nanopi --session <id>
nanopi --fork <id>
```

## CLI

`nanopi` with no arguments behaves like `nanopi --continue`: it resumes the
most recent session for the current directory, or starts a fresh one if there
is no history. Explicit arguments keep their normal meaning; use `nanopi --`
to start a fresh interactive session without other flags.

| Flag | Default | Purpose |
|---|---|---|
| `--base-url` | `https://api.openai.com/v1` | OpenAI-compatible API root |
| `--model` | (required) | Model id |
| `--api-key` | `$OPENAI_API_KEY` | Bearer token |
| `-m`, `--message` | (piped stdin) | User message; first positional arg also accepted. In `-p` mode, falls back to piped stdin |
| `-p`, `--print` | false | Non-interactive mode |
| `--output` | `text` | `-p` output: `text` \| `json` |
| `--continue` | On only with no arguments | Resume the most recent session for this directory |
| `--session <id>` | — | Resume by session id |
| `--fork <id>` | — | Fork an existing session |
| `--no-hooks` | false | Disable all hooks (and `[[watch]]` pollers) |
| `--no-watch` | false | Do not start `[[watch]]` pollers |
| `-a`, `--approve` | false | Trust project resources for this run |
| `-N`, `--distrust` | false | Distrust project resources |
| `--skill <path>` | — | Load a skill file/dir (repeatable) |
| `-S`, `--no-skills` | false | Disable skill discovery |
| `-C`, `--no-context-files` | false | Disable AGENTS.md / CLAUDE.md discovery |
| `--system-prompt <text\|path>` | — | Replace the built-in system prompt |
| `--append-system-prompt <text\|path>` | — | Append to the system prompt (repeatable) |
| `--profile <name>` | active profile | Use a config profile for this run only (see [Profiles](#profiles)) |
| `--foreground [id]` | — | Bring a session working in the background back to the TUI (see [Background mode](#background-mode-background-nanopi---foreground)) |
| `--background` | — | List the sessions working in the background and exit |

Environment variables (`NANOPI_*`, `OPENAI_*`, per-account `key_env`) are listed in [docs/environment.md](docs/environment.md).

## Live preview and the Trace panel

While a turn runs, a preview of at most two rows sits above the status row: a
`┊` line with the latest thinking (grey italic), and, while a tool runs,
`┊ ▸ <tool> <argument> <seconds>`. It is empty while idle and hidden under a menu
or form. The status row shows `Ctrl+T for details` once the turn has thinking
or calls to inspect.

The conversation has no tool-call lines. Each call, its status and its output
live in the Trace panel; <kbd>Ctrl+O</kbd> still prints the last call's full
output. Thinking is never written to the conversation or the session file, and
`/export` is unaffected.

<kbd>Ctrl+T</kbd> opens and closes a right-hand column with two tabs.
**Tools** lists every tool call of the session, one line each; <kbd>↑</kbd>/<kbd>↓</kbd>
select a call and <kbd>Enter</kbd> expands its command and output. **Think**
shows the reasoning by turn; it is kept in memory only, so a resumed session
starts with none. <kbd>Tab</kbd> or <kbd>←</kbd>/<kbd>→</kbd> changes tab,
<kbd>PgUp</kbd>/<kbd>PgDn</kbd>/<kbd>Home</kbd>/<kbd>End</kbd> scroll,
<kbd>F2</kbd> moves the keyboard between console and panel, and <kbd>Esc</kbd>
closes the focused panel. The column is shared with the agent panel (one at a
time); under 80 columns the focused side takes the whole screen. The key can
be rebound in `/settings` → Keybindings (`toggle_trace_panel`).

## Long pastes and images in the input box

A pasted block of 5 or more lines, or 1000 or more characters, shows in the
input box as one `[paste#N · N lines]` chip; pasting the path of an existing
image file (PNG, JPEG, GIF or WebP, judged by file header) shows
`[image#N]`. A chip moves, deletes and is selected as a single character,
and expands to the exact pasted text when you press Enter, in the prompt
history, when Esc withdraws a prompt that has not started, and when ↑ takes
waiting messages back — nothing is lost.

## Prompt history

↑/↓ in an empty input box recall earlier prompts. History is kept per
workspace — the git repository root (a linked worktree shares its main
repository's history), or the current directory outside a repository — in
`~/.nanopi/history/<dir>-<hash>.jsonl` (folder mode 700, file mode 600), so
prompts typed in one project never come back in another. Every session in the
same workspace shares it, across restarts and `/new`. The older global
`~/.nanopi/history.jsonl` is no longer read and is left in place; delete it if
you like.

## Global data directory (`/base`)

In the TUI, `/base` shows the active global data directory. To move it, enter
`/base migrate ~/NanoPi Data` and press **y** when prompted (Enter or Esc cancels).
The path is the exact new directory, not a parent to put `.nanopi` under. Spaces
are allowed, with or without surrounding quotes. Relative paths start at the
current project; `~/` means your OS-user home, not the redirected data directory.

Stop other NanoPi clients, background workers, and scheduled Dream jobs first.
Once confirmed, NanoPi shuts down, moves the entire global directory (sessions,
config, models, MCP, etc.), and exits. Restart to use the new location. The old
directory is gone on success; no backup is left and project-local `.nanopi`
directories are not moved. The destination must not already exist and its parent
must exist on the same filesystem. Migration requires an atomic no-overwrite
rename (Linux, Android, or macOS, on a filesystem that supports it). Links inside
the tree are moved as-is, not followed; review links and literal absolute paths
that point to the old location, and reinstall Dream schedules pinned to it.

On launch, the first nonempty override wins: `NANOPI_BASE`, then legacy
`NANOPI_HOME`. Without either, NanoPi uses the location saved in the private
`~/.nanopi-base` locator (in the OS home), or `~/.nanopi` if there is no locator.
Migration is disabled when either environment override is active; unset both
and relaunch to migrate the default or previously saved directory. If interrupted
between the directory move and locator update, the private `~/.nanopi-base-*.pending`
file records the intended destination; if the data is there, set `NANOPI_BASE`
to that path for recovery. This is separate from legacy `nanopi migrate`.

## Session files (`/sessions`)

Every session is a JSONL file in the active global data directory’s `sessions/` subdirectory. The files are append-only, since compaction adds a
summary and never rewrites what came before. A bare `nanopi` also resumes the
directory's last session, so the files would otherwise grow without bound.

At startup (TUI and `-p`), once the run's session is known, nanopi prunes them
best-effort. A failure here never stops startup.

1. Sessions not modified for `keep_days` days are deleted (default **30**).
2. If the directory is still over `max_total_mb` MiB (default **500**), the
   oldest sessions are deleted until it is under the cap.

These are never deleted: the session in use, each project's last session (the
one `nanopi` resumes), sessions you named with `/name`, and any file modified in
the last hour (another nanopi may be writing it). Only `<id>.jsonl` regular files
are touched; symlinks and other files are left alone. Age is the file's mtime,
because every turn appends to the file, so a session you resume daily stays young.

The model can search its own session with the read-only `session_recall` tool
(in every tool set, sub-agents included): `{query}` returns up to 10 ranked
excerpts (case-insensitive OR terms) with their JSONL entry numbers, and
`{entry, offset}` pages one entry 900 characters at a time. It can only read
the session running the call, refuses files over 64 MiB, and names the session
by id, never by path. A `--no-session` run searches its temporary transcript
(deleted when the run ends); with no session bound at all it returns an error.

```toml
[session]
keep_days = 30       # 0 disables the age rule
max_total_mb = 500   # 0 disables the size cap
```

In the TUI:

- `/sessions` (or `/sessions list`) lists every session on this machine, newest
  first. Each row shows the short id, size, age, a `current` / `active` /
  `named` / `recent` marker for protected sessions, the project dir and the name.
  A total ends the list.
- `/sessions clean` applies the configured policy now. `--older-than <N>d`
  deletes unprotected sessions idle for N days, and `--all-but-active` deletes
  every unprotected session. It prints each removed session and the bytes freed.

```text
0199e3a1    1.2 MiB  just now  current  ~/workspace/nanopi
0199d0f7  310.4 KiB        2d  active   ~/src/blog
0199a2c4   88.0 KiB       12d  named    ~/workspace/nanopi  "retention design"
01989b10    4.1 MiB       41d           ~/tmp/scratch
4 session(s), 5.7 MiB total, 3 protected · policy: keep 30d, cap 500 MiB
```

## Accounts and profiles

nanopi separates **where a key works** from **how you work**:

- An **account** (`~/.nanopi/accounts.toml`) is one provider endpoint and its
  credential: URL, protocol, and where the key lives. Accounts are
  user-level only. A project config can never add one.
- A **profile** (`~/.nanopi/config.toml`, or `profiles/<name>/config.toml`) is
  how you work: which account/model the orchestrator uses, which models
  workers may use (the *pool*, possibly across several accounts), routing,
  budget and merge verification.

Quick tour:

```sh
nanopi account add work          # wizard: URL, protocol, key source; no model needed, probes the model list
nanopi account add               # same, but the wizard also asks for the id (default e.g. `deepseek`)
nanopi account list              # vendor, host, key source, discovery status (never key values)
nanopi account show work         # protocol, adapter, credential source, offline discovery snapshot
nanopi account edit work         # interactive edit or key rotation; no network probe
nanopi models --refresh          # discover each account's models
nanopi migrate --dry-run         # preview importing legacy profiles into accounts
nanopi                           # then /profile edit → configure routing
```

In the TUI: `/account` (no argument opens the [settings panel](#the-account-settings-panel)), `/model` (session-only orchestrator model; `/model refresh` re-runs discovery),
`/usage` (worker tokens by account and model, budget left, balances), `/agents`
(`show`, `merge`, `resolve`, `stop`).

Use `/account show <id>` or `nanopi account show <id>` for a single account. Discovery status describes a cache or catalogue, not live health. `/account edit <id>` and `nanopi account edit <id>` keep the ID and profile references. Enter keeps the saved value; the endpoint and credential inputs are hidden. A different URL origin requires a new key or a different environment variable/Keychain item. Nothing is written until you confirm, and no network probe is sent. Restart open nanopi sessions to apply the change; running workers are not modified.

### Profiles

A profile is a complete, independent global config in its own folder, so you
can keep e.g. a work gateway, a personal key and a local model side by side and
switch between them without restarting. Everything that belongs to a profile
(its key file, an unfinished wizard draft) lives in that folder.

```text
~/.nanopi/config.toml                 the "default" profile (the usual config file)
~/.nanopi/api_key                     default's key file, as `nanopi init` writes it
~/.nanopi/profiles/work/config.toml   profile "work"
~/.nanopi/profiles/work/api_key       work's key file (mode 600; folder is mode 700)
~/.nanopi/profiles/local/config.toml  profile "local"
~/.nanopi/active_profile              the profile chosen with /profile use (absent = default)
```

Profiles written as flat files by an earlier build (`profiles/<name>.toml`)
still work in place. If both layouts exist for one name, the folder wins.

Nothing changes if you never create a profile: `default` *is*
`~/.nanopi/config.toml`, and there is no `profiles/` directory or
`active_profile` file until you make one.

In the TUI:

| Command | Effect |
|---|---|
| `/profile` or `/profile list` | List saved profiles and mark the active one |
| `/profile use [name]` | Open the picker, or switch now **and** remember the selection for the next start |
| `/profile show` | Show the active profile and its effective routing (offline, no network probe) |
| `/profile create <name>` | Set up a new profile using models from configured accounts |
| `/profile edit [name]` | Edit the specified profile (defaults to the active profile) |
| `/profile create <name> --copy` | New profile as a copy of the active one's `config.toml`, to edit by hand |
| `/profile copy_as_new <source> <new>` | Copy a saved profile without activating it; Tab completes the source |
| `/profile rename <old> <new>` (alias `mv`) | Rename a saved profile and move its private files; Tab completes the old name |
| `/profile delete <name>` (alias `rm`) | Ask in place before deleting an inactive profile; Cancel is selected by default. `--yes` deletes without the prompt |

When no named accounts exist, `/profile create <name>` falls back to the
first-run connection wizard: provider (OpenAI, DeepSeek, Anthropic, Gemini, Kimi, GLM, MiniMax,
Qwen, or Custom — use Custom with `http://localhost:11434/v1` for Ollama), model, and API key (skipped for localhost; shown masked in the
scrollback). It then sends one tiny test request, and only when that succeeds
writes `profiles/<name>/config.toml` and `profiles/<name>/api_key`. On a failed
test you can retry, edit the answers, or abort. Esc or Ctrl-C cancels; answers
already tested are kept as a draft in the folder and offered as defaults next
time. The same wizard runs outside the TUI with `nanopi --profile <name> init`,
which also creates the profile if it does not exist yet.

`/profile use` checks the target first (it must parse and resolve a model and
an API key) and changes nothing if it does not. Then it swaps the model,
`base_url`, API key, `api_kind` and `provider` on the live session — the
conversation continues — and reloads hooks, skills and extensions from the new
profile. Agents started afterwards use the new profile too. A large conversation
is first compacted by the outgoing model (see
[When nanopi compacts](#when-nanopi-compacts)). Switching works
with delegation off and does not toggle it. Use `/orchestrator on` or `off`
to change the live mode (bare `/orchestrator` shows it); `[experimental] orchestrator` sets the startup default.

`copy_as_new` refuses an existing destination or a source without a saved
config file (including an unconfigured `default`). It copies only the saved
config, including account references, routing, preference and disabled-model
rules. It does not copy project overrides or credential files. Legacy key paths
are unchanged: relative paths still resolve from the invocation directory,
and paths that reference the source's key file still depend on that file.
An existing inline key remains inline in the owner-only config copy.

`rename` cannot rename `default` or overwrite another profile. It moves the
profile directory (including wizard key files), or moves a legacy flat config
into a private directory under the new name. If both layouts exist for the old
name, move the shadowed flat file out of `profiles/` first. A saved
`api_key_file` pointing into the moved directory is updated. The saved startup
selection follows the rename if it named the old profile. To rename the active
profile, wait for turns, compaction, and queued or running agents to finish.
Other sessions using the old name must restart or select the new name.

Which profile is used, highest priority first: `--profile <name>` (this run
only, never saved) → `NANOPI_PROFILE` → `~/.nanopi/active_profile` → `default`.
An unknown `--profile` is an error (except with `init`, which creates it); a
saved profile whose config was deleted falls back to `default` with a warning.

Only the global config is per-profile. The project's `./.nanopi/config.toml`
is still merged on top of whichever profile is active, and `settings.toml`,
sessions, skills, trust decisions and `mcp.json` are shared. At startup CLI
flags and `OPENAI_*` env vars still override the profile, as they always have;
on a `/profile use` the profile wins and those env vars only fill keys the
profile leaves out. Names may use `A-Z a-z 0-9 - _` (up to 64 characters).

### Accounts

Define reusable provider accounts in `~/.nanopi/accounts.toml` (see
[`accounts.toml.example`](accounts.toml.example)). Each account keeps its URL,
protocol and credential source together. Choose exactly one source:

| Source | Setting | Notes |
|---|---|---|
| Key file | `key_file = "accounts/<id>.key"` | Under the nanopi home; file mode 0600, folder 0700. The default from `account add`. |
| Environment | `key_env = "GATEWAY_API_KEY"` | Read at startup; removed from every worker's environment. |
| macOS Keychain | `key_source = "keychain"`, `keychain_service = "nanopi.work"` | Read with `/usr/bin/security`; nothing on disk. macOS only. |
| Inline | `key = "ollama"` | Only for loopback/localhost endpoints. |

Opt into a named account by setting `[orchestrator] model = "account/model"`
in a global profile. Project configs cannot define accounts or change that
selection. Startup flags and `OPENAI_*` variables still override the endpoint;
a change to a named account's URL requires an override key, so the account's
credential cannot silently be sent to a different URL.

Startup imports eligible legacy profiles automatically. Run `nanopi migrate
--dry-run` to preview or `nanopi migrate` to import without starting a session.
Migration backs up rewritten files as `.bak`, copies key files without moving
them, and keeps the top-level settings authoritative (including legacy env and
project overrides and key rotation). Imports take a snapshot of account
settings and credentials. To adopt the imported account as the live endpoint,
remove `legacy_compat = true` from the generated `[orchestrator]` section.
Profiles without a stored credential or with a cwd-relative credential path
continue to work through the legacy settings without being imported.

#### Balances and usage limits

Accounts on DeepSeek, Moonshot, SiliconFlow and OpenRouter are queried for
their balance with their own key; nothing else is probed unless configured.
A self-hosted gateway must name its provider (LiteLLM uses `/key/info`).
Accounts without a balance endpoint can track usage instead: this period's
recorded tokens and requests against limits you set. No prices are involved;
amounts show in the provider's own currency.

```toml
[accounts.gateway.balance]
provider = "litellm"        # deepseek | moonshot | siliconflow | openrouter | litellm | zhipu | usage
limit_tokens = 50000000     # optional (usage needs at least one limit)
limit_requests = 5000       # optional
period = "month"            # day | week | month | total; default month
low = 0.2                   # "low" below this remaining fraction
low_amount = 10.0           # endpoint providers: "low" below this amount
```

The profile editor's account rows and `/usage` show the balance or usage
(`$42.10`, `12.3M / 50M tokens this month`): yellow when low, red when
exhausted, grey when stale. Opening either refreshes the cache in the
background. A billing error marks the account exhausted; an exhausted account
is skipped for workers (`balance exhausted`) and a low one scores lower.

#### Enabling, disabling and token quotas

Accounts and single models can be switched off globally (for every profile),
and a model can get a token quota. A disabled account disables all of its
models; the orchestrator never gives worker tasks to a disabled model or to
one that has used up its quota (until the next period). Quotas count input +
output tokens recorded in `usage_daily`.

```toml
[accounts.glm]
enabled = true              # optional, default true; false disables every model

[accounts.glm.models."glm-5.3-flash"]
enabled = true              # optional, default true
token_limit = 20000000      # optional, 0 or unset = unlimited
period = "month"            # day | week | month | total; default month
```

#### The `/account` settings panel

`/account` without arguments opens a panel with the accounts on the left and
three tabs on the right. Tab/Shift+Tab or 1/2/3 switch tabs, ←/→ move between the
list and the tab, `e` edits the selected account, Esc closes. Every change is
written to `accounts.toml` at once.

| Tab | Shows | Keys |
|---|---|---|
| **Settings** | Account switch and balance | Space toggles the account; Enter confirms it is already saved and returns to the list; ↑↓ changes the account |
| **Models** | Chat models only, with switch, limit, period and usage | ↑↓ model; Space toggles; Enter edits the quota (`20M`, `500k`, `0` = unlimited), Tab cycles the period, Enter saves, Esc cancels. An expanded model has a **Vision** row: Space/Enter/→ cycles automatic → on → off |
| **Stats** | Per model: calls, success rate, avg/p50/p90 response time, time to first byte, retries, tokens this period and in total, task success and samples | ↑↓ scroll; narrow terminals drop columns |

If a save fails, the edit stays open; fix it and press Enter again.

**Vision** decides whether images (e.g. from the `read` tool) are sent to a
model or replaced with a "model does not support vision" note. The row shows
`Vision: yes|no` and its source: `models.json` (the bundled catalogue or your
`~/.nanopi/models.json`), `name rule` (guessed from the model name) or `manual`.
A manual choice is saved per account and model, and wins over both:

```toml
[accounts.office.models."glm-5.3-flash"]
vision = true   # remove the key for automatic
```

### Worker routing

Each model has a difficulty ceiling, set in `/account` (Models tab, expanded
model); **every model defaults to `hard`**. Set a weak model to `medium`, or it
still receives hard tasks; lower it to `easy` only if it keeps failing there. A task's difficulty is computed from
questions the orchestrator answers and the step count (see
[docs/agents.md](docs/agents.md#report)); a declared difficulty can only raise
it. The orchestrator sees the ceilings, dispatches a decided medium task of up
to about 4 steps whole when its parts are verified together, splits hard,
unrelated or oversized work, and after a capability failure splits the
remainder before transferring it to a stronger model.

Use `/profile create <name>` or `/profile edit [name]` to pick an
**Orchestrator**, a multiselect **Workers** roster, and a work preference. In the TUI this opens an editor
overlay: a home screen lists each section with its current value; Enter opens
a section and "Review changes" shows old → new with warnings before
`Back`/`Cancel`/`Save`. Both model pickers list account-qualified chat models
from cached discovery or the offline catalogue, grouped by account with tier,
latency or catalogue speed, context and capability tags. Non-chat models
(image, video, 3D, speech, search/deep-research only) never appear in a
picker, even when a gateway labels them chat; vision/VL chat models do.
Type to filter; Tab
shows dated snapshots (an exact ID always finds one). The Workers and disabled
models checklists toggle with Space; Ctrl+A selects and Ctrl+R clears what the
filter shows, and an empty Workers pool inherits the saved Orchestrator. Esc
asks before discarding unsaved changes.
`/account add` manages connections;
`/model refresh` updates discovery. `/model` changes the chat model for the
session without rewriting the profile or changing its inherited routes.

`/profile use` opens the profile picker; `/profile use <profile>` selects one
by name, and `/profile show` inspects the effective settings offline.
`/orchestrator on` and `off` toggle delegation; bare `/orchestrator` shows the
current mode. The former `/orchestrator use` and `/orchestrator show` were removed.
The footer shows the active profile alongside the live session model and usage.
The interactive scrollback explains worker model choices and route changes;
use `/profile show` for the full roster and availability details.

| Work preference | Worker selection |
|---|---|
| **Auto** | Balanced (default). Success, tag match and health lead; cost and speed count less. |
| **High Quality** | Capability first: success is half the score, cost and speed barely count. |
| **Economy** | Cost first: cost is the largest part of the score. Replaces Fast; `preference = "fast"` in an old profile is read as `economy`. |

Every preference scores only workers that pass every guard (pool, project
restriction, capabilities, disabled rules, health, account circuit, budget,
exhausted balance). The score is local — no model call or service — and
deterministic: the same inputs always give the same pick. It is the weighted
sum of five components, each from 0 to 1 (higher is better):

- `success`: the smoothed success for the model, a prior from its tier
  (frontier 0.85, mid 0.70, small 0.55, unknown 0.65; strength 4) updated with
  recorded dispatch outcomes, each weighted by a 30-day half-life.
- `cost`: cheapest estimated cost ÷ this one (list price × mean tokens, cached
  input at the cache price). An unknown cost scores a neutral 0.5.
- `speed`: fastest mean time ÷ this one; 0.5 without samples.
- `tag`: 1 if the model has the task's preference tag, else 0.

  Built-in task-type suggestions, offered to the orchestrator and in the
  `/account` tag picker even with no history: `browser`, `file-management`,
  `research`, `ui-design`, `web-frontend`, `mobile-app`, `hardware`,
  `algorithm-research`, `performance`, `bugfix`, `backend`, `refactor`,
  `testing`, `code-inspection`, `devops`, `data-analysis`, `docs`, `release`,
  `coding`. The most specific primary deliverable is preferred; `coding` is
  the fallback. Your own tags are kept, and nothing is tagged automatically.
- `health`: 1 minus load, network slowdown and low balance, multiplied together.

A model whose running and queued workers fill the account's concurrency, or
whose network is badly degraded in the last hour, ranks behind every healthy
candidate whatever its score. Ties go to higher success, then the model id.

A dispatch outcome scores 1.0 for a fully completed run, `0.5 × k/n` for a
partial one, 0.2 for a failed verify or merge conflict and 0 for a failure;
a run that a later dispatch `supersedes` keeps 0.3 of its score. User stops,
interrupted runs and account-level provider faults (billing, auth, connect)
are not counted. Outcomes and daily usage per account are stored in
`~/.nanopi/stats.db` (schema v3). `nanopi stats backfill-outcomes [dir]`
(or `/stats backfill-outcomes`) imports finished agent archives, default
`.nanopi/agents`, once; `nanopi stats outcomes [filter]` (or `/stats outcomes`)
shows the smoothed success per account/model × difficulty. `/stats difficulty`
shows the points that rate a task and, after enough results of weak models,
proposes small changes that only you can `apply`; `set`, `rollback` and `history`
are described in [docs/agents.md](docs/agents.md#difficulty-calibration).

Each pick records a one-line reason in `brief.md` and the scrollback, for
example `Auto: org/coder — score 0.82, success 0.91 (n=14, account/model) · over org/big 0.74 (costlier)`;
`(severe load)`, `(severe network)` and `(low balance)` mark health problems.
`/profile edit` and the roster show each model's success rate.

The weights are `[success, cost, speed, tag, health]`: five numbers that are not
negative and sum to 1. Every key is optional; these are the defaults:

```toml
[orchestrator.routing]
idle_rotation = true

[orchestrator.routing.auto]
weights = [0.30, 0.10, 0.10, 0.25, 0.25]
idle_hours = 24
rotation_interval = 20

[orchestrator.routing.economy]
weights = [0.20, 0.40, 0.10, 0.10, 0.20]
idle_hours = 24
rotation_interval = 20

[orchestrator.routing.high_quality]
weights = [0.50, 0.05, 0.05, 0.20, 0.20]
idle_hours = 48
rotation_interval = 40
```

With `idle_rotation` on, every `rotation_interval`-th accepted dispatch of a
preference may go to a healthy, idle worker that was never used or not used for
`idle_hours`, instead of the best ranked one. Auto and Economy count Easy and
Medium tasks, High Quality only Easy ones; Hard tasks, pinned models and
`supersedes` redos never count. Economy rotates only to a model with a known
estimated cost of at most twice the cheapest healthy candidate's. The decision
is archived under `rotation` in the agent's `route.json`. The old `auto_explore`, `economy_explore` and
`auto_strategy` keys still load and are ignored.

The agent panel's Brief tab leads with what decided the pick (score, health or
rotation), then lists the archived weights, components, total and idle age;
nothing is recalculated. Archives from earlier versions still show what they
recorded.

To change one preference, set only its keys; for example, to let cost count for
more in Auto and rotate less often:

```toml
[orchestrator.routing.auto]
weights = [0.25, 0.25, 0.10, 0.20, 0.20]
rotation_interval = 50
```

A preference never selects the Orchestrator. The orchestrator model never picks
worker models either: the agent tool has no `model` field while worker routing
is active, and passing one is refused. Worker pins (profile
overrides by name then role, then agent-file `model:`) still take precedence
when allowed by the pool. A project may narrow a nonempty worker pool, never
widen it. An unset or empty profile pool inherits only the saved Orchestrator.
`account/*` offers annotated chat models; an exact `account/model` can opt in
to an unannotated model. Bare IDs are relative to the Orchestrator account.

```toml
[orchestrator]
model = "anthropic/claude-opus-4-7"
preference = "auto"                    # high_quality | economy | auto

[workers]
pool = ["anthropic/claude-sonnet-4-5", "gateway/org/coder"]
```

`/profile edit` also accepts profile-only `disabled_models` rules. Tick
`account/model` rows (the model part may contain `/`), an `account/*` row, or
type a rule and tick it; clearing every rule removes them, and rules for models missing from today's discovery remain saved. A rule
is checked before any worker pin, override, Auto pick or fallback. A disabled
or temporarily unavailable fixed Orchestrator is refused, not silently
replaced; preferences fall back through the remaining eligible workers.

```toml
disabled_models = ["office/*", "gateway/org/model"]
```

Real requests to named endpoints update `~/.nanopi/model-health.json`, shared
by the TUI and workers. It stores only scope, a short reason and expiry:
402/auth and connection failures cool down an account; structured
model-not-found, 429, 5xx and interrupted responses cool down one model.
Discovery refreshes never clear a cooldown. A later successful request clears it.
`/account status`, `/profile show` and `/model` show disabled or unavailable
models.

For named chat endpoints, `~/.nanopi/model-latency.json` holds counts and
cumulative microseconds by exact account/model. It measures successful provider
responses from request start to first nonblank visible text (if any) and to
complete response. Tool-only responses can contribute to completion time;
private reasoning does not count as visible text. It stores no credentials,
prompts or response content. Workers share the file safely. Delete the JSON file to reset the averages.

The roster uses relative scores, not prices. Worker model, account, selection
source and reason are recorded in
`brief.md`, along with the policy and the eligible count. The worker receives
its selected credential through
`OPENAI_API_KEY`, not command arguments; account `key_env` variables are
removed from its environment. This does not sandbox files or tools.

Workers queue in this order: `agent.max_concurrency`, the account's optional
`max_concurrency`, then `budget.max_frontier_parallel` for frontier models.
`[budget]` counts the input and output tokens that children report. Input
already includes cache reads and writes. When a model or run budget is exhausted,
new work and queued work try the next eligible model (profile preference order,
or `workers.fallback` for legacy or pinned routes) and the
result says `downgraded: budget`. If the run cap or every fallback is exhausted,
the worker is not started. Cached tokens are shown separately in `/usage`, which
lists tokens by account and model, plus the remaining run and model budget.

A worker that fails with a provider rate-limit, 5xx, auth or network error is
started once more on the next fallback model with the same brief, and records
`route_source: fallback` and `route_previous`. The first attempt's transcript
and report are kept in `first-attempt/`. Fallback may cross accounts unless
`workers.fallback_cross_account = false`. A worktree worker is not retried
unless git confirms the checkout is unchanged. An auth failure blocks that
account for this run for 10 minutes. Vision/tool capability conflicts are
refused, and a brief estimated above 60% of known context gets a warning.

#### Without a preference

Without `preference`, `[workers]` routes fixed: overrides, agent-file
`model:`, then `[workers] default` (or the Orchestrator's model), with
`workers.fallback` for failover. The old `[orchestrator] routing`,
`triage_model`, `judge_model` and `judger_model` settings were removed; a
profile that still has them fails to load with an error naming the file and
line. Older account imports wrote `routing = "fixed"`: delete that line. The
agent tool's `model` field exists only in single-endpoint mode (no
`[workers]` and no preference). Without `[workers]` or a preference, delegation keeps its
single-endpoint behavior.

#### Worktrees, merge queue and verify

Parallel writers can each work in their own git worktree. See
[Orchestrator mode](#orchestrator-mode) for `isolation`, `scope`,
`auto_worktree`, `[verify]`, pending merges and `/agents merge|resolve`.

### Account and model commands

| TUI | CLI | What it does |
|---|---|---|
| `/account` | — | Open the settings panel (Settings / Models / Stats tabs; see [above](#the-account-settings-panel)). |
| `/account list` | `nanopi account [list]` | Show vendor, host, credential source and discovery status, never credential values. |
| `/account add [id]` | `nanopi account add [id]` | Create an account without changing the profile. Without an id, the wizard asks for one after the provider (default derived from the provider or endpoint host, e.g. `deepseek`, `ollama`). No model is asked for: the wizard prints `Probing GET <url> …` (no query or credentials) and probes the model-list endpoint. On success it reports the number of chat models found; on failure it shows the status, a redacted and truncated response body and a hint, and offers retry / edit / save anyway (`s`) / abort. |
| `/account show <id>` | `nanopi account show <id>` | Show a single account and its offline discovery snapshot. |
| `/account edit <id>` | `nanopi account edit <id>` | Edit endpoint, protocol, adapter and credentials without probing or changing the account ID. |
| `/account test <id>` | `nanopi account test <id>` | Test the account's model-list endpoint; this does not test chat. |
| `/account remove <id>` | `nanopi account remove <id>` | Remove the definition, retaining credential files and profile references. Update any profiles that still use it. |
| `/account import [--dry-run]` | `nanopi account import [--dry-run]` | Import eligible legacy profiles (same as `nanopi migrate`). |
| — | `nanopi models [account]` | Browse cached or catalogue models and see which match the current worker pool. |
| `/model refresh [account]` | `nanopi models [account] --refresh` | Force discovery for one account or all configured accounts, then open the `/model` picker. |
| `/model` | — | Pick the current session's orchestrator model across configured accounts, without changing the profile or worker pool. |

Interactive startup refreshes stale or missing account listings in the
background. Listings expire after 24 hours by default; set
`discovery_ttl_hours` per account to override. Failed discovery preserves the
last successful list (even if stale), or falls back to the local catalogue
when no successful listing exists. `api`, `cache`, and `catalogue` distinguish
these sources; a catalogue entry alone does not prove the account can serve it.

The `/model` picker and profile model editor show Frontier or Non-frontier and
latency, not prices. Frontier is a curated list of exact model IDs and aliases,
not a gateway-supplied tier. Latency is the local mean time to finish a successful
response for that exact account/model. Without measurements, the catalogue
speed score is labelled as such; it is not a timing.

Selecting a different model with `/model` runs one short test request in the
background. Nanopi switches only after the test succeeds and the current turn
is idle. On failure it keeps the old model. The probe uses no conversation
history or tools, and does not enter session usage or latency statistics.

The footer's **session cache hit** percentage counts cached reads over input
for calls by the main agent that explicitly report cache hits and input totals.
It is token-weighted, not a request-hit percentage or a Workers metric.
OpenAI-style responses use total prompt tokens; Anthropic adds uncached input,
cache reads and cache creation to form the total. Writes are never hits. An
explicit zero is shown as `0.0%`; missing data is omitted.

## Model catalogue (`~/.nanopi/models.json`)

nanopi needs a model's **context window** for two things: the usage bar in the
status line, and deciding when to auto-compact the conversation. It ships a
built-in table of ~163 models, but that table is baked into the binary — a model
released after your build shows `?/128.0k` and auto-compaction falls back to a
cruder char-count heuristic. The former footer suffix `(auto)` referred to
automatic context compaction, not thinking effort. Compaction still runs
automatically; the footer now shows only the context bar (when it fits) and ratio.

### When nanopi compacts

Besides the near-window safety pass and `/compact`, a large conversation is
compacted when the model that has it in its prompt cache is about to be left:

- **On a normal quit** (`/quit`, Ctrl+C, Ctrl+D), after any "work is still
  running" question. nanopi waits and shows the progress. A signal, a base move
  or a hand-off to the background never triggers it.
- **Before a profile switch** to another account or model. The outgoing model
  writes the summary with its own account; then the new profile is applied and
  continues from the summary and the recent messages.

The summary request extends the cached prefix only when nanopi can prove it is
unchanged and fits. Otherwise (for example Claude with rolling cache markers, or
OpenAI-style requests without an output cap) it is a separate summary prompt.

Esc skips the wait, and it ends by itself after 90 seconds. If the pass is
skipped, times out or fails, the full history is kept and the quit or switch
goes on. Switching with `/model` checks before the next request. Opening a
session (`--continue`, `/resume`, fork or import) never compacts by itself.

These passes only run above `resume_min_tokens`, or when the conversation is
close to the window of the model that continues it. A conversation compacted
recently or already checked is not summarized again:

```toml
[compaction]
auto_compact = true         # false: only the near-window pass and /compact
resume_min_tokens = 128000  # estimated tokens
```

On first interactive run nanopi writes `~/.nanopi/models.json`. Add anything it
doesn't know to `custom`:

```json
{
  "generated_by": "0.19.3",
  "custom": [
    { "id": "some-new-model", "vendor": "openai", "context_window": 2000000 }
  ],
  "builtin": [ "… the shipped table, for reference …" ]
}
```

`custom` wins over `builtin` by id, so it also corrects a wrong window. Lookup is
a case-insensitive longest-prefix match, so `my-model` also covers
`my-model-20260101`.

Optional fields in `custom` include `tier` (`small`, `mid`, or `frontier`),
`cost` and `speed` (relative scores from 1 to 5, not prices), `vision`,
`tools`, `reasoning`, `max_output`, and `tags` (a list of strings).

`builtin` is regenerated whenever nanopi's version changes — the previous file is
copied to `models.json.bak` first, and your `custom` entries (and any extra top-level
keys you added) carry over untouched; `_comment` is nanopi's own text and is rewritten,
the old one stays in the `.bak`.
That split is what stops the file going stale: upgrade nanopi and you get its newer
models, while keeping your own. Edits made directly inside `builtin` work only while
`generated_by` matches the running version: once nanopi is upgraded the old `builtin`
is ignored (even in `nanopi -p`, which cannot rewrite the file) and then replaced, so
put anything you want to keep in `custom`.

A malformed file is never overwritten — nanopi reports the line and falls back to the
built-in table for that run. `nanopi -p` reads the file but never creates or refreshes
it, so a scripted run has no side effects.

To refresh the shipped table from source: `python3 scripts/gen-models.py <api.json>`
(from [models.dev](https://models.dev/api.json)). It unions rather than replaces, so
an existing entry is never dropped.

## Orchestrator mode

In the TUI, the main agent is an **orchestrator**. Besides the four dispatch
tools (`agent`, `list_agents`, `stop_agent`, `send_message`), `pause_agent`,
`resume_agent` and `agent_transfer`, it has `read`,
`grep`, `find`, `ls`, `bash` and the read-only `session_recall`, which it uses to:

- **scout** — look at the relevant code and environment first, so each brief
  names the right files, symbols and constraints;
- **triage** — handle a quick lookup or check itself (answering a question
  about the code, reading a log, running one command) when that is faster
  than dispatching, and delegate anything that changes files, takes many
  steps, or can run in parallel.

It has no `write` or `edit` tool and is told never to modify files through
`bash`: every change to a file is made by a dedicated agent it briefs,
dispatches, monitors, and whose report it synthesises for you.

Agents run in the background, so the orchestrator hands work off and gives
you the turn back rather than blocking on them. This holds for every dispatch
mode: `background` is valid for single, `parallel` and `chain` dispatches and
defaults to true in the TUI. A background `parallel` call returns one id per
task at once; a background `chain` returns a chain id (`c1`, ...) and runs its
steps one after another under a supervisor, each starting only when the
previous one finished `done` and stopping at the first failure; each step's
report arrives as it finishes, followed by a `[chain c1 finished: ...]` notice.
Stopping a step (or the chain id) stops the chain, and `list_agents` shows the
steps not yet started as `queued`. Pass `background: false` (or use `-p`) to
wait for results. Live agents appear in a strip
at the bottom of the dock, under the footer:

```
● main  3 agents working · Ctrl+G details
⠋ Ritchie a1 · 12s    yearning-dump       read raw.json
⠙ Hopper a2 · 1m05s   msg-framework-dev   bash cargo test
◌ Curie a3 · 0s       write release notes  queued
```

Each worker row shows elapsed time beside the name and ID, followed by the
task and latest activity when there is room. `Ctrl+G` prints the full detail — activity
history, turns/tokens, worktree/branch, report path — into scrollback. An
agent stays briefly in the strip after it finishes; its report is delivered
into the conversation, which is where you read results.

**Moving an agent to another model.** `agent_transfer {id, reason, model?,
message?}` (or `/agents transfer <id> [model]`) hands a running or ended agent
to another model in the worker pool, with the same id, brief, transcript,
submitted steps, tools, MCP grants, worktree and branch. `reason` is
`capability`, `billing`, `network` or `other` (the command uses `other`).
Without `model`, the usual scoring picks one, never the current model, and for
`billing` never the current account. The target must pass the pool, health,
budget, capability and context-window checks, else nothing is touched. A
running agent is asked to pause and is killed if it does not; chains and
waiting calls get the new model's result. **The new model re-reads the whole
context without the old model's cache**, so a long transcript costs full input
tokens. At most 3 transfers per agent. A billing, authentication or connection
failure after work was done says so in the report; nothing moves by itself.

**<kbd>Esc</kbd> stops the orchestrator's turn, not the agents.** <kbd>Esc</kbd>
(and <kbd>Ctrl-C</kbd> during a streaming turn) interrupts only the orchestrator;
every dispatched agent — background, foreground, `parallel` or `chain` — keeps
running and reports when it finishes. Agents are stopped only by
`/agents stop <id|name-prefix>` (or `/agents stop all`), by the orchestrator's
own `stop_agent` when you ask it to, or by quitting nanopi. Bare `/agents`
opens a picker over every agent of the run, finished ones included
(<kbd>↑</kbd>/<kbd>↓</kbd> to choose). <kbd>Enter</kbd> opens a **read-only live
panel** on the right: the screen splits, the conversation and your prompt stay
on the left. It opens on that agent's **workflow** — the submitted plan steps
with their timestamps, the current phase (waiting on a model response, a
running tool, or the run's end), and a chronological log that correlates each
request, tool call and transcript reply with `request #n` numbers. <kbd>Tab</kbd>
moves to **requests**: one row per logical request with start, end, elapsed,
last-try headers, first model output, tries and status, plus the median of
recent completed requests from this run only. <kbd>d</kbd> expands the selected
row's attempts, input, reply and tools; <kbd>n</kbd>/<kbd>p</kbd> move the
selection. <kbd>Tab</kbd> then moves to the dispatch **brief** (the task as it
was written in the archived `brief.md`, never the front matter, with plan
steps grouped under their goals), then the post-run **timeline**. On the
requests page the HTTP status and the stream
result are separate facts (`HTTP 200 · body 2.5s`, never `failed HTTP 200`),
request rows are numbered and tool rows marked `tool …`. You cannot type to
the agent; everything you type still
goes to the orchestrator. <kbd>PgUp</kbd>/<kbd>PgDn</kbd> scroll the panel —
on a Mac keyboard those are <kbd>Fn</kbd>+<kbd>↑</kbd>/<kbd>↓</kbd> — and
<kbd>Shift</kbd>+<kbd>↑</kbd>/<kbd>↓</kbd> page while
<kbd>Home</kbd>/<kbd>End</kbd> jump to the top/bottom; the
<kbd>Shift</kbd>/<kbd>Home</kbd>/<kbd>End</kbd> keys work only while the
prompt is empty, so input history and the account forms are untouched.
<kbd>Esc</kbd> on an empty prompt (or `/agents close`) closes it, and
anything printed meanwhile lands in your scrollback. `/agents <id>` opens the
same panel directly;
`/agents list` is a compact summary of all agents in the current run, grouped
into active (running or queued) and finished. Known codenames include a short
Chinese biography. See [docs/agents.md](docs/agents.md).

#### Background jobs

Commands started with `job_start` show as
`⚙ N jobs` at the right of the status strip (highlighted for a few seconds when
one ends, red when it failed; a red `!` stays until `/jobs clean`). `/jobs`
lists them, `/jobs <id>` shows the last 40 lines of output, `/jobs cancel
<id|all>` stops them (asks first while a turn is streaming) and `/jobs clean`
hides finished ones. The command label is kept in memory only, redacted and cut
to 60 characters; it is never written to disk or shown to the model.

`job_start` takes an optional `on_done` (at most 4000 characters): what to do
when the job ends. Success, failure, timeout and cancel each send one notice
with the exit status, `on_done` and the last lines of output (at most 20 lines
/ 2 KB, quoted). In an idle session the notice starts a new turn. The
interactive agent has no `job_wait`; workers and `-p` end with their turn and
keep it. While a `/goal` is active, its check waits for running jobs that have
`on_done`. `/new`, `/resume`, `/import` and a fork void the `on_done` of jobs
started before them: the jobs keep running, their notice says they were started
in an earlier conversation and carries no instruction, and a `/goal` does not
wait for them.

**Workers deliver step by step.** Every dispatch carries `goals` (each with
its acceptance) and a plan of 1–12 steps, each tied to a goal. A worker calls
`step_done({step, summary, files?, checks?})` right after finishing a step;
nanopi writes `steps/NN.md` in the agent's archive and a `step` event to its
timeline. When the worker ends — done, stopped or failed — nanopi builds
`report.md` from those files: one section per goal with its acceptance and its
steps (submitted ones linked, the rest marked incomplete), the state and
`Completed k/N`, then the agent's own summary. Fewer submitted steps than
planned is noted as `steps_unreported`.

**A deterministic watchdog watches all running agents.** While any agent is
live, nanopi reads only local state (each worker's timeline journal,
transcript tail and provider events) and applies fixed rules — stream
silence, slow response headers, tool overruns against a local duration
baseline, repeated failing calls, retry storms, lost heartbeats, a dead
process, no progress, and no plan step submitted for much longer than the
agent's own pace (`step_stalled`). The rule fires after more than three times
that pace (elapsed time ÷ submitted steps, or 15 minutes before the first
one), with a 20-minute floor, and is always informational. A single plan
step that runs past 30 minutes (`[watchdog] step_max_minutes`) is a
`step_overdue` warning, reported once per step, telling the orchestrator to
stop the agent, review the brief and redispatch the rest in smaller steps; it
is skipped while the agent is queued, paused, waiting to retry or between
auto-continuations. A worker whose task is
to change files and has made 40 tool calls (`[watchdog] no_edit_calls`, 0
disables) with no file change and no submitted step is a `no_edits` warning, and
at twice that the advice is to stop it. A step submission
also resets `no_progress`. General watchdog thresholds live in `[watchdog]`
in `config.toml`.
A finding is printed between turns (`⊙ a3: …`, warnings in yellow) and sent
to the orchestrator once; it repeats only when the value doubles or after
10 minutes, and a `cleared` line follows when the condition goes away. No
model is called, and the watchdog never stops or messages an agent; it is
separate from any `/loop` you run.

Successful tool calls of background agents feed a per-repo duration
baseline (`tool_durations` in `~/.nanopi/stats.db`: repo
directory name, tool, command class such as `cargo test`, and summed
timings — never the full command). The agent panel shows a running tool's
usual time (`cargo test · 1m12s / expected ~45s`), and `/stats tools
[--all] [filter]` lists the baseline by total time.

Parallel agents that write code can each get their own git worktree
(`isolation: "worktree"`, or automatically with `[workers] auto_worktree =
true`). Each parallel task may declare a `scope` (the path globs it writes);
overlapping scopes produce a warning. Finished worktrees merge into your tree
one at a time through a queue:

- `[verify] command` runs in the worktree first; if it fails the branch is
  kept and reported `verify_failed`. After a batch merges, the command runs
  once more on the main tree.
- If your tree has uncommitted changes, the merge is `pending`: it retries
  every 15 s for `[workers] merge_wait_minutes` (default 10), and
  `/agents merge <id>` retries it right away.
- A real conflict aborts the merge and keeps the branch. `/agents resolve
  <id>` dispatches a conflict-fixing agent in that worktree and then merges
  again. It never runs unless you ask.

Merges are always merge commits.

To go back to the classic single-agent flow — where the main agent reads,
edits, and runs commands itself — use `/orchestrator off` in-session, or set
it at startup:

```toml
[experimental]
orchestrator = false
```

A `⎈ solo` badge in the status line marks that the mode is off; the default
gets no badge. Caps for the spawned children live under `[agent]` (see
`config.toml.example`). This is TUI-only: `nanopi -p` ignores the setting
entirely and always keeps its full tool set, so scripted runs are never
silently restricted.

## Thinking effort (`/effort`)

The footer shows an explicitly configured, supported thinking control as
`effort:<level>` (or `thinking:<tokens>` for a token budget). It omits the
badge when the provider gets no explicit control.

| Command | Effect |
|---|---|
| `/effort` | Show the level and exactly what the current model receives |
| `/effort low \| medium \| high \| xhigh \| max` | Set it, from the next turn (`minimal` also works, = `low`) |
| `/effort auto` | Send no explicit thinking setting; behavior is left to the provider |

Shift+Tab cycles the same levels, and `/settings` sets the default for new
sessions. What is sent depends on the model:

- **Claude 5 and Claude 4.6–4.8**: `thinking: {type: "adaptive"}` plus
  `output_config.effort` — these models reject a fixed thinking budget.
  `xhigh` becomes `high` on 4.6, which has no `xhigh`. They also get
  `max_tokens = 64000` (they think by default, and thinking counts against it).
- **Older Claude models** (3.7, 4.0–4.5): `thinking.budget_tokens`, as before.
- **OpenAI-compatible vendors**: each vendor's own field (`reasoning_effort`,
  …). A Claude model behind an OpenAI-compatible gateway gets the Anthropic
  fields above in the request; whether they reach the model is up to the gateway.

## Goals and loops (`/goal`, `/loop`)

Two ways to keep a session working without prompting each step, after
Claude Code's commands of the same names.

**`/goal <condition>`** first aligns the goal with you, then works. It
starts nothing on the condition alone: nanopi scouts the repository and
the recent conversation read-only, asks only what they leave genuinely
open (scope, constraints, and what would prove it done) through the same
`ask_user` overlay the orchestrator uses, and shows a goal agreement — desired
outcome, out of scope, assumptions, and every mandatory acceptance
criterion with the concrete evidence that proves it. Nothing runs until
you answer its own **Confirm** question; *Adjust the answers* loops back,
and Esc (or `/goal clear`) cancels without starting anything, restoring a
goal the new one would have replaced. The confirmed agreement rides along
in the kickoff prompt, every continuation and the evaluator's request, so
a criterion whose evidence never appears in the conversation cannot count
as met.

After every turn a separate model call (no tools) reads the goal, the
agreement and the conversation and returns *met*, *not met* or
*impossible*, with a reason. Not met → nanopi starts the next turn with the
reason as guidance; met or impossible → the goal clears and the result is
printed. The evaluator only sees the conversation, so name a check the work
itself shows — or let the interview pin one:

```text
/goal all tests in tests/auth pass (cargo test exits 0) and no other test file changes
```

| Command | Effect |
|---|---|
| `/goal <condition>` | Align the goal with you, then start it (replacing any current goal); up to 4,000 characters |
| `/goal` | Status: condition, time, turns judged, tokens, last reason |
| `/goal clear` | Clear it (also `stop`, `off`, `reset`, `none`, `cancel`) |

The goal **pauses** — stays set but stops driving turns — when you interrupt
a turn (Esc), after 3 judged turns in a row with no tool call, after an
error a retry would repeat (rate limit), after 3 failed automatic retries,
or when the check itself fails. Your next message resumes it. Transient
errors (dropped connection, cut-off stream) are retried after 30 s, 60 s,
120 s; errors you must fix (bad key, unknown model, context overflow) clear
the goal. While background agents run, the check waits for their report.
`/new`, `/resume` and forking clear the goal. The footer shows `◎ goal 3m05s`.

`/goal clear` during the interview, or Esc on an empty prompt, aborts it.
While a goal's turns run nobody is at the keyboard, so `ask_user` is hidden
and a stale call returns an actionable refusal instead of waiting; a turn
that needs a decision ends by saying exactly what, the check reports it as
not met, and three turns in a row without a tool call pause the goal with
that reason — progress and the agreement are kept.

`nanopi -p "/goal <condition>"` runs the whole loop in one invocation (notes
on stderr) and exits non-zero unless the goal is met. There is no dialog in
a `-p` run: the agreement is derived from the condition, printed on stderr
and marked as unconfirmed, or supplied exactly with `NANOPI_GOAL_CRITERIA`
(one criterion per line, `requirement => evidence`). Set `NANOPI_GOAL_MODEL`
to judge with a cheaper model on the same endpoint (it applies to the TUI
`/goal` too).

For unattended or CI runs that must never be judged on criteria nobody
wrote, set `NANOPI_GOAL_REQUIRE_CRITERIA=1` (strict mode): a `-p "/goal ..."`
run without `NANOPI_GOAL_CRITERIA` is then refused before any turn starts,
with a non-zero exit and an error naming both variables, instead of deriving
the criteria from the condition. Any value except empty, `0`, `false`, `no`
or `off` enables it; unset, behaviour is unchanged. See
[docs/environment.md](docs/environment.md).

**`/loop [interval] [prompt]`** re-runs a prompt while the session is open:

| Input | Behaviour |
|---|---|
| `/loop 5m check whether the deploy finished` | Every 5 minutes (also `… every 2 hours`; units s m h d, minimum 1m) |
| `/loop check CI and fix what broke` | Self-paced: each iteration ends with the model choosing the next delay (1–60 min) or stopping |
| `/loop` or `/loop 15m` | `.nanopi/loop.md`, else `~/.nanopi/loop.md`, else a built-in maintenance prompt (continue unfinished work, tend the branch, small cleanup) |
| `/loop status` | Show the loop |
| `/loop stop`, or Esc on an empty prompt | Stop it |
| ask in chat ("stop the loop") | The model ends it with its `stop_loop` tool, which it also uses on its own once the loop's task is done |

Iterations start only when the session is idle — never mid-turn, and a
missed one runs once, not once per missed interval. The first runs at once.
A self-paced loop gives the model a `schedule_wakeup` tool for as long as
the loop runs; an iteration that neither reschedules nor stops gets one
fallback check 20 minutes later, and the loop ends if that one does not
reschedule either. One loop per session (a new `/loop` replaces it); loops
expire after 7 days and do not survive a restart. The first line of a
`/skill:<name>` prompt is kept intact so the skill still expands. A draft in
the input box does not delay a due iteration, and the draft stays as it is.

**Later work** needs no extra command: the model starts a background job with
`on_done`, ends its turn, and the completion notice starts a new one (see
[Background jobs](#background-jobs)). A timer is a job such as `sleep 600` or
`sleep 600 && <check>`; a delay over the default 3600 s job timeout needs
`timeout_secs` (at most 86400). Jobs live only as long as the nanopi process.

### Background mode (`/background`, `nanopi --foreground`)

A session with a running `/goal` or `/loop` can keep working without the TUI:

| Command | Effect |
|---|---|
| `/background` | Hand the goal / loop to a background worker and quit. Mid-turn, it happens when the turn ends (Esc cancels both); with agents running (the orchestrator's usual state), once they have reported — the TUI then quits by itself |
| `/background now` | Stop the running agents and hand off at once; the worker's next goal turn is told which agents were stopped (and where their briefs are) so it can dispatch them again |
| `/background cancel` | Cancel a hand-off that is still waiting |
| `nanopi --background` (or `/background list`) | List background sessions: status, what they run, last progress line |
| `nanopi --foreground [id]` | Stop the worker after its current turn (Ctrl-C while waiting cancels that turn), then open the TUI on the session — history replayed, goal and loop restored, work continuing. Without an id: the newest one started in this directory |

The worker is a detached `nanopi` (its own session, so closing the terminal
does not stop it) resuming the same session file. It runs goal turns and loop
iterations exactly as the TUI would, and exits on its own when the goal is met,
judged impossible or paused, or the loop ends; `--foreground` then just shows
the result. State and log live in `~/.nanopi/background/<session>.json` and
`.log` (`tail -f` the log to watch). Nothing can ask you anything in the
background: sudo in `ask` mode is refused, as in `nanopi -p`. Agents are
children of the process that started them, so the TUI's agents cannot move to
the worker — hence the wait (or `now`); the worker dispatches its own. A reboot
ends the worker — `--foreground` still restores the goal / loop from its state file.

## sudo

nanopi never runs a session as root. If your account has **passwordless**
sudo (checked at startup with `sudo -n true`), the model may prefix the
individual commands that need root with `sudo -n` — never `sudo su`, `sudo -i`
or a root shell. By default every such command is shown in the TUI and runs
only after you press <kbd>y</kbd>; <kbd>n</kbd>, <kbd>Esc</kbd> or
<kbd>Enter</kbd> refuse it, and the model is told not to retry.

```toml
[sudo]
mode = "ask"     # "ask" (default) | "auto" (no confirmation) | "never"
agents = false   # let dispatched agents use sudo (they cannot ask)
```

- **Print mode** (`nanopi -p`) cannot ask, so `"ask"` refuses there; `"auto"`
  allows.
- **Agents** never ask; they may use sudo only with `agents = true`.
- **Password sudo** is not supported yet: the command is refused and the model
  gives you the command to run yourself.
- **Running as root**, nothing is gated — sudo adds nothing.
- A project's `.nanopi/config.toml` can only make this **stricter**, never
  looser, so a cloned repository cannot turn on unattended root.

Spotting sudo inside a shell command is heuristic (it catches `a && sudo b`,
`env X=1 sudo …`, `xargs sudo`, `bash -c "sudo …"`, but not a script that runs
sudo internally). It guards against accidents; your sudoers policy is the real
boundary.

## MCP servers

nanopi is an [MCP](https://modelcontextprotocol.io) client: tools served by
external MCP servers show up as ordinary tools named `mcp__<server>__<tool>`.
Servers are listed in `mcp.json` in the active [global data directory](#global-data-directory-base) in
the same `mcpServers` shape Claude Code and most other clients use, so an
existing block pastes in unchanged. The file is global only and nanopi never
writes it.

```json
{
  "mcpServers": {
    "fs": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/projects"],
      "env": { "LOG_LEVEL": "warn" }
    },
    "playwright": { "type": "http", "url": "http://127.0.0.1:8931/mcp" },
    "gateway": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer ${GATEWAY_TOKEN}" }
    }
  }
}
```

**stdio** (`command`, `args`, `env`): nanopi launches the server as a subprocess.
That subprocess runs with your full privileges — unlike a WASM plugin it is not
sandboxed — so only list servers you would run by hand. `env` values are used
verbatim; `${VAR}` is not expanded there.

**Streamable HTTP** (`url`, optional `headers`): nanopi connects to a server that
is already running (a shared browser, a team gateway). `"type": "http"` is
optional when `url` is present. A server may answer as plain JSON or as an SSE
stream; both work.

- `${VAR}` in `headers` values and in `url` is replaced from the environment,
  so a token lives in your shell, not in `mcp.json`. An unset variable skips
  that server with a diagnostic (the literal `${VAR}` is never sent); an empty
  one expands to nothing. `$${` writes a literal `${`. Nothing else is expanded.
- **Cleartext is loopback-only for credentials.** `http://` to a host that is not
  loopback (`127.0.0.0/8`, `::1`, `localhost`) is refused when the server carries
  any header, URL userinfo, or a credential-looking query parameter; use
  `https://`. `http://` to loopback is fine, and so is `http://` to a remote host
  with no credentials at all.
- `/mcp` shows every server in `mcp.json` and where it stands: *connected* (with
  tool names), *failed* (with the reason), or *skipped* (an invalid entry, an
  unset `${VAR}`, a refused cleartext URL, `type: sse`), with the same masking as
  below. It reads cached state, so it is safe to run mid-turn. With the
  orchestrator on it notes that the tools are used by the agents you dispatch.
- `/tools` (with the orchestrator off) shows each tool's origin. For an HTTP server that is the URL with
  userinfo shown as `***@` and everything after `?` shown as `?***`; header
  names and values are never printed.
- **Sessions are ended on exit.** The server's `Mcp-Session-Id` session is closed
  with an HTTP `DELETE` when the TUI quits (including on SIGTERM or SIGHUP, which
  take the same orderly path as `/quit` and exit 143 / 129), when a `-p` run ends,
  and on Ctrl-C or SIGTERM in a `-p` run. `kill -9` cannot, and leaves the
  session for the server to expire. A server that drops the session mid-run (`404`) is re-initialized once and the
  failed call retried.
- Redirects are not followed, and loopback targets bypass `http_proxy`.

Not supported yet: the older HTTP+SSE transport (`"type": "sse"` is reported and
skipped), OAuth (static `headers` only), the standing `GET` stream that carries
server-initiated messages (so a server's `tools/list_changed` is not seen; the
tool list is read once at startup) and stream resumability (`Last-Event-ID`),
an interactive `/mcp` (reconnecting a server, enabling or disabling one: `/mcp`
is read-only, `mcp.json` is read once at startup, and `/reload` does not re-read
it), WebSocket, and MCP `prompts`/`resources`.

All servers connect concurrently at startup under one 15 s budget. A server that
fails to start, or an entry that is invalid, is reported and skipped; it never
stops nanopi from starting or hides the others. `--tools` restricts the tool set,
which excludes MCP tools.

**With the orchestrator** the main agent has no MCP tools of its own (only the
built-in scouting tools), but it sees
their names and descriptions and can grant them to the agents it dispatches by
naming them in the `agent` tool's `tools` list. Those agents are separate
processes that never connect to a server themselves: every call goes through the
main process, which holds the one connection (one session, for HTTP), checks the
grant, and returns the result. The channel carries tool names, schemas and results
only: a child is never sent a server's `env`, URL or `headers`, and nanopi removes
from the child's environment every variable that `mcp.json` references as `${VAR}`
(in a `url` or a `headers` value), so `echo $GATEWAY_TOKEN` in a child prints
nothing. Every other variable is inherited as before, and `PATH`, `HOME`,
`OPENAI_API_KEY` and `NANOPI_*` are never removed, even if you reference one.
**This is not a sandbox.** A child that has `read` or `bash` can read
`~/.nanopi/mcp.json` itself, where a stdio server's `env` values and any literal
header value are plaintext (the same trust class as an API key in `config.toml`),
and on Linux it can read its parent's `/proc/<pid>/environ`, since both run as you.
Use `${VAR}` rather than a literal for a secret, and treat an agent with `read` or
`bash` as able to read anything you can. This channel is Unix-only;
on Windows the servers work in the main process but agents cannot be granted
their tools. With `/orchestrator off` (or in `nanopi -p`) the tools are simply in
the main agent's tool set.

## Skills

Nanopi implements the [Agent Skills spec](https://agentskills.io/specification). Drop a `SKILL.md` into `~/.nanopi/skills/<name>/`:

```markdown
---
name: greet
description: Greet the user warmly. Use for hellos.
---
Say "hi, friend" — nothing else.
```

Invoke explicitly, or let the model discover it via the auto-appended `<available_skills>` block in the system prompt:

```bash
/skill:greet             # expands SKILL.md into the message
/skill:greet in french   # extra args are appended
```

**Locations** (earlier wins on name collisions):
- User: `~/.nanopi/skills/`
- Project: `<cwd>/.nanopi/skills/` (only when trusted via `-a` or persisted decision)
- CLI: `--skill <path>` (files or dirs; loads even with `--no-skills`)

## Custom system prompt

`--system-prompt <text|path>` replaces the built-in identity/guidelines prompt; `--append-system-prompt <text|path>` (repeatable, values joined by a blank line) adds text after it. Both accept literal text OR a path to an existing file. Either flag suppresses the matching file discovery below entirely — no merge.

Without a flag, nanopi discovers:
- `<cwd>/.nanopi/SYSTEM.md` (only when the project is trusted via `-a` or a persisted decision), then `~/.nanopi/SYSTEM.md` — for `--system-prompt`.
- `<cwd>/.nanopi/APPEND_SYSTEM.md` (same trust rule), then `~/.nanopi/APPEND_SYSTEM.md` — for `--append-system-prompt`.

Project beats global; the global file needs no trust gate (it's your own machine, not a cloned repo). Context files, skills, and the "Current working directory: …" line still apply on top of a custom prompt — only the identity/tools/guidelines section is replaced. Caveat: a replaced prompt drops the auto-generated "Available tools: …" line, and some models skip tool calls without it, so mention the tools you expect the model to use.

## Hooks

nanopi has two extension systems, and as of v0.12.0 they can both see every lifecycle event — the difference is what they're allowed to do with it:

| | add tools | add commands | see events | veto / transform | hold state | cost per fire |
|---|---|---|---|---|---|---|
| shell hooks | ✗ | ✗ | ✓ (11) | ✓ | ✗ — fresh process | fork + exec |
| WASM plugins | ✓ | ✓ | ✓ (11, opt-in, observe-only) | ✗ | ✓ — `Store` persists | one function call |

In one sentence: **WASM plugins observe, shell hooks can refuse** — see [`docs/v0.12-events.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/v0.12-events.md) §8 for why nanopi keeps both instead of merging into one system like PI's `ExtensionAPI`.

Shell hooks fire around tool calls, using Claude Code's hook *protocol* (JSON on stdin, exit code 2 to block, `tool_name` / `tool_input` / `hookSpecificOutput` fields) — but PI's *event names*, not Claude Code's. Configure in `~/.nanopi/settings.toml`:

```toml
[[hooks.tool_execution_start]]
matcher = "^bash$"
command = "logger 'nanopi about to shell out'"
```

Keys are `snake_case` (`tool_execution_start`, not `ToolExecutionStart`). `matcher` is a regex, and what it is tested against depends on the event: the tool name, the session id, the turn number, or the compaction reason. `input` is the one event with nothing to match against — a user message is not a tool call — so `matcher` there must be `"*"`, and any other value is a startup error rather than a hook that silently never fires. Full protocol in [`docs/v0.5-research.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/v0.5-research.md) §6.

### Renamed in v0.12

nanopi used to borrow Claude Code's names for four hooks. v0.12 renames them to PI's names, with no alias and no deprecation period — a config using an old key on the left fails to load at startup, and the error names the replacement on the right:

| Old key (retired — hard error) | New key |
|---|---|
| `pre_tool_use` | `tool_execution_start` |
| `post_tool_use` | `tool_execution_end` |
| `user_prompt_submit` | `input` |
| `session_end` | `session_shutdown` |

### Lifecycle events (v0.11.0)

In addition to the Claude Code-protocol trio above, nanopi exposes four lifecycle hooks that mirror Pi's `before_agent_start` / `turn_start` / `turn_end` / `message_end`:

| Hook key | Fires | Blockable? |
|---|---|---|
| `before_agent_start` | Once per turn, after compaction but before the user message enters context | yes (returns early with a synthetic message) |
| `turn_start` | Top of each agent-loop iteration | no (advisory) |
| `turn_end` | Bottom of each agent-loop iteration | no (advisory) |
| `message_end` | Once after the for-loop completes | no (advisory) |

For all four, the `matcher` runs against the turn number string (so `^1$` fires only on the first turn), and stdin carries `{ "turn_count": N, ... }` plus event-specific fields. Full enumeration in [`config.toml.example`](https://github.com/ChrisZhangJin/nanopi/blob/main/config.toml.example).

Two more fire around context compaction: `session_before_compact` and `session_compact`. Both are advisory, and their `matcher` runs against the reason string (`threshold`, `manual`, `model-switch`, `quit`, `idle` or `safety`).

## Watch sidecar (`[[watch]]`, `/watch`)

A `[[watch]]` entry polls a cheap shell command in the background and wakes the session only when there is new work. Polling costs no model tokens; a notice starts one ordinary turn at the next turn boundary (never mid-turn). A draft in the input box does not delay it, and the draft stays as it is. Configure it in `config.toml`:

```toml
[[watch]]
name     = "workbench"                                    # [a-z0-9_-]{1,32}, unique, not "all"
command  = "WB_TOKEN=$WB_WATCH_TOKEN wb inbox --watch"
interval = "30s"                                          # 5s..1h, default 30s
# instructions = "Run `wb next` and handle the work item."   # optional guidance line
# timeout = "10s"  cooldown = "60s"  max_notices_per_hour = 20  enabled = true
```

`name` and `command` are enough. nanopi hands the model structured facts and the model works out how to handle them; a notice is a fixed header, the validated keys and a guidance line:

```
[watch workbench] 2 new item(s), 3 pending, from `WB_TOKEN=*** wb inbox --watch`.
New keys: w-101, w-102
The poll only counts items; it never claims or acknowledges them. Use the tool or CLI that manages this source to inspect and take the items, then handle them. If it is unclear how, stop and report what you found.
```

The `New keys:` line lists at most 20 keys in first-seen order, then `(+N more)`, and is left out when the command prints only a `count`. The command is shown with secrets redacted, whitespace collapsed and capped at 200 characters. `instructions` (plain text, up to 500 characters, only `{count}`, `{new}`, `{name}` are substituted) replaces the default guidance line. `notify` is the deprecated older name of `instructions` with the same rules, so existing configs keep working; its sentence now becomes the guidance line under the structured header. Setting both is a config error.

- **Contract.** The command runs through the same shell as hooks and jobs (`-c`) in the session cwd and inherits nanopi's environment. Exit 0 and one JSON object on stdout, `{"count":N,"keys":["id",...]}`, is a successful poll; `keys` (optional) dedups, so an item is noticed once. Any other exit, a timeout, more than 64 KiB of output or bad JSON is a failure: backoff doubles the interval up to 10 minutes, and 5 failures in a row pause the watch. Nothing from stdout or stderr reaches the model: a notice holds only the watch name, two integers, the redacted configured command, the `keys` that passed `[A-Za-z0-9_.:-]{1,64}` validation, and a guidance line you wrote (or the default).
- **Workbench.** Use the per-run **watch token** (`watch_tokens.E` from `POST /runs`) in `WB_WATCH_TOKEN`, not the role token: it can only read the inbox summary, so the poller can never ack or submit. The session itself runs `wb next` with its role token.
- **Trust.** A watch runs a shell command on a timer with your rights. Watches in your global `config.toml` always run; watches in a project's `.nanopi/config.toml` run only when the project is trusted (`-a` or a saved trust decision), otherwise nanopi prints `ignored N project [[watch]] (project not trusted; run with -a)`.
- **Switches.** `--no-watch` starts no pollers; `--no-hooks` implies it. `-p` and worker/background modes never poll. Quitting kills every running poll.
- **`/watch`** lists each watch (state running/paused/backoff, last poll and its duration, last count, notices this hour / limit, notified-but-pending keys, failures, the redacted command). `/watch pause <name|all>`, `/watch resume <name|all>` (clears failures and polls at once) and `/watch run <name>` (poll now; the cooldown still applies). The status strip shows `◉ watch 1 held` / `paused` / `failing` only when something needs attention. None of this output enters the model context.

Design: [`docs/design/watch-sidecar.md`](docs/design/watch-sidecar.md).

## WASM extensions (v0.11.0)

Shell hooks can observe and veto, but they can't add a tool the model is allowed to call. Extensions can. A nanopi extension is a WebAssembly component — written in Rust, Go, C, or anything else that compiles to WASM — whose exported tools show up in the model's tool list next to `bash` and `read`.

**This is opt-in at build time.** The stock release binary has no WASM runtime, so it stays ~4 MB; `[[extensions]]` entries are ignored with a warning. To use them:

```bash
cargo build --release --features wasm
```

Then declare the components in `config.toml`:

```toml
[[extensions]]
path = "~/.nanopi/extensions/my-tool.wasm"
```

A plugin exports two required functions, and optionally two more ([`wit/nanopi-extension.wit`](https://github.com/ChrisZhangJin/nanopi/blob/main/wit/nanopi-extension.wit)):

| Export | Signature | Purpose |
|---|---|---|
| `list-tools` | `() -> string` | JSON array of `{name, description, parameters}`. Called once at load. `parameters` is a JSON Schema handed to the model verbatim. |
| `execute-tool` | `(name: string, args-json: string) -> string` | Runs a tool, returns `{"content": "...", "is_error": false}`. |
| `list-commands` | `() -> string` | *Optional.* JSON array of `{name, description}` — slash commands the user can type. |
| `execute-command` | `(name: string, args: string) -> string` | *Optional.* Runs a command, returns one of `{"print": "..."}`, `{"send_user_message": "..."}`, `{"error": "..."}`. |

**Tools vs commands.** A tool is something the *model* decides to call; a command is something *you* type. Commands show up in the `/` palette with the plugin's name attached, and are interactive-mode only — `nanopi -p` has no palette, though the plugin's tools still work there.

**Seeing what loaded.** `/tools` lists every tool the model can actually call, one line each: built-in tools grouped by purpose, then plugin and MCP tools tagged `[plugin:<name>]` or `[mcp:<server>]` with the `.wasm`, command line or URL they came from. `/tools <name>` shows one tool's full description, source and parameters. It reads the live registry — the same list handed to the provider — so it is the thing to check when a plugin tool seems missing. Asking the model to list its own tools is not a substitute: it cannot tell a plugin tool from a built-in one, and will guess.

`print` goes straight to your scrollback: the model never sees it and it never enters the session transcript. `send_user_message` starts a turn as if you had typed it — always echoed verbatim first, so a plugin cannot put words in your mouth invisibly; typed mid-stream it steers the running turn instead, exactly like your own typing. `error` is shown to you and, like a trap, is never forwarded to the model.

The two command exports live in a second WIT world, `extension-commands`, which `include`s the first. A tool-only plugin keeps targeting `extension` and keeps building unchanged — WIT cannot express an optional export, so widening the original world would have broken every existing plugin's *source* even though the host still loads its compiled *binary*.

**Watching lifecycle events (v0.12.0).** A third, opt-in WIT world, `extension-events`, `include`s `extension-commands` and adds two more exports:

| Export | Signature | Purpose |
|---|---|---|
| `list-events` | `() -> string` | *Optional.* JSON array of PI event names the plugin wants to observe. |
| `handle-event` | `(event: string, payload-json: string) -> string` | *Optional.* Called for every event both requested here AND granted by config. Return value is ignored — this is observe-only, a plugin cannot veto or transform through it. |

Delivery needs **both lists to agree**: the plugin's `list-events` and the config's `[[extensions]].events` (`config.toml.example` documents the full grant syntax). Either alone grants nothing — an unsatisfied request (exported but not granted) is reported at load, so a plugin that looks like it should be receiving events but isn't says why. The payload handed to `handle-event` is byte-identical to what a shell hook receives on stdin for the same event — same `HookInput` JSON, same builder.

This is a bigger grant than it might look: an `input` subscriber sees every prompt verbatim, and a `tool_execution_start` subscriber sees every tool call's arguments — bigger than `allow_fs`. Combining `events` with `allow_network = true` on one plugin is warned about at startup, because it turns the plugin into a channel that can exfiltrate whatever those events carry. **Do not fetch from an event handler** — `host-http-get` is still reachable from `handle-event`, but a slow or hostile fetch there is bounded by the fetch's own 10s timeout stacked on top of the event budget below, not by epoch interruption (epoch instrumentation cannot preempt a running host function).

Guest code in `handle-event` gets a 2s wall-clock budget — much tighter than a tool call's 30s, since an event handler sits on the turn's critical path and fires far more often. Delivery is **drop-on-busy, never blocking**: if a plugin's `Store` is already busy with an in-flight tool call, the event for that instant is dropped rather than queued, so one busy plugin can never stall an emit for the rest of the agent loop. Dropped events are counted per plugin and logged. `/tools` lists every plugin currently subscribed, under a "Watching events" section — the same inventory that already answers "what can the model call" now also answers "what is watching me".

And may import these host functions:

| Import | Signature | Gate | Purpose |
|---|---|---|---|
| `host-log` | `(level: u8, message: string)` | always | Write to nanopi's stderr. `0`=trace `1`=info `2`=warn `3`=error. |
| `host-fs-read` | `(path: string) -> string` | `allow_fs` | Read a UTF-8 file inside the working directory. Returns contents, or a string starting with `error: `. |
| `host-http-get` | `(url: string) -> string` | `allow_network` + `url_allowlist` | Fetch an `http`/`https` URL. Returns the response body, or a string starting with `error: `. |
| `host-store-get` | `(key: string) -> string` | `allow_store` | Read this plugin's stored value for `key`. Absent reads as `""`. |
| `host-store-set` | `(key: string, value: string) -> string` | `allow_store` | Replace this plugin's value at `key`. Returns `""` once the bytes are on the filesystem, or a string starting with `error: `. |
| `host-notify` | `(text: string) -> string` | always | Put one line in the user's scrollback, prefixed by the host with this plugin's name. Rate-limited per turn. |
| `host-set-context` | `(text: string) -> string` | `allow_context` | Declare text for the model's context, attributed to this plugin. Replaces the plugin's previous contribution; `""` clears it. Returns `""`, or a string starting with `error: `. |
| `host-call-tool` | `(name: string, args-json: string) -> string` | `allow_tools`, per tool named | Run one of nanopi's built-in tools. Returns `{"content": "...", "is_error": false}` for a call that ran, or a bare string starting with `error: ` for one that did not. |
| `host-send-user-message` | `(text: string) -> string` | `allow_send_message` | Start or steer a turn with this text, as if you had typed it. Always echoed to you verbatim, attributed to the plugin. Returns `""`, or a string starting with `error: `. |

Payloads cross the boundary as JSON strings rather than WIT records — one primitive type keeps the ABI small enough that neither side needs a codegen step.

A worked example lives in [`examples/wasm-plugin/`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples/wasm-plugin), including the build command. [`examples/wasm-plugin-minimal/`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples/wasm-plugin-minimal) is a smaller skeleton to copy — two tools, split into boilerplate and the part you replace.

For personal memory across sessions, nanopi now has a built-in memory (`/memory`, `/dream`, the `memory_search` / `remember` / `forget` tools; design in `docs/memory-design.md`). It lives in `~/.nanopi/memory/`, and environment entries are sent to a model only when the profile sets `memory_disclosure = "full"` for that exact endpoint (`/memory disclosure full`). The plugin below remains an example of per-project memory.

**Nightly Dream (Linux):** Nightly Dream is on by default. On the first
interactive launch where a scheduler is available, nanopi installs a daily
**03:00 local time** run without asking and prints one line saying so
(backend and model). If no profile with a model, endpoint and credentials is
configured on disk yet, it skips quietly and tries again on a later launch. An
existing schedule, including a paused one, is never changed. It prefers a systemd
user timer when the user manager is reachable and lingering is enabled.
Otherwise it falls back to the current user's crontab if a cron daemon is
running and the user's table is accessible. Neither backend uses sudo.
NanoPi manages only its own tagged cron entry; it does not change other jobs.
Systemd catches up missed runs once; cron does not, but pending notes stay
queued for the next run. If neither backend is available, NanoPi warns once
and leaves manual `/dream` available; `/dream status` shows the reason.

- `/dream schedule enable 03:00` installs or re-enables the schedule using the
  selected profile's on-disk model, endpoint and credentials. Keep the binary
  at its installed path. CLI and project configuration overrides are ignored.
- `/dream schedule pause` or `/dream schedule remove` stops future runs.
  Removal does not delete memories and is remembered: a removed schedule is
  not reinstalled on later launches. `/dream schedule enable` turns it back
  on. `nanopi --dream-schedule status` and the
  corresponding `enable`, `pause`, and `remove` actions also work outside the TUI.
- `/dream status` shows the next run, last result, budget and backlog;
  `/dream log` shows changes and their reasons. A changed connection or rejected
  credentials pauses the schedule instead of trying another endpoint.
- `memory_dream_max_calls` (default 3) and `memory_dream_max_input_chars`
  (default 40000, measured as serialized memory-data bytes across the run)
  can be set in the profile. Remaining notes stay pending; an individually
  oversized note requires increasing the budget. Dream operates on daily notes
  and the library, not historical raw transcripts.

For plugins meant to be *used* rather than read: [`examples/wasm-plugin-memory/`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples/wasm-plugin-memory) is durable project memory — facts are markdown files in `.nanopi/memory/` that you can diff and commit, and only the compact index enters the model's context, with `recall` fetching the full text of whatever looks relevant. [`examples/wasm-plugin-report/`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples/wasm-plugin-report) records per-tool time and failures across sessions, which answers "why was that slow" — `tool_execution_end` carries a `duration_ms` that nothing else persists.

All five plugins are indexed in [`examples/README.md`](https://github.com/ChrisZhangJin/nanopi/tree/main/examples) — a table of what each one does, the grants it needs, and which WIT world it targets.

Step-by-step guides for writing, debugging, and gating a plugin are in the [wiki](https://github.com/ChrisZhangJin/nanopi/wiki) (English and Chinese).

**Sandboxing.** Components run inside wasmtime with no ambient authority — a plugin reaches the outside world only through host functions you opt into.

`host-fs-read` is gated on `allow_fs = true`, and even then the path must resolve *inside* the working directory. Paths are canonicalized before that check, so `../` traversal and symlinks pointing outward are both refused. (The built-in `read` tool deliberately has no such guard, on the reasoning that the model can shell out anyway — but a plugin has no shell, so here the boundary is real rather than theater.)

`host-notify` is ungated because it is output, not access — it reaches nothing and leaves nothing behind. What it can do is flood your attention, so it is bounded by a rate limit rather than a grant: past the per-turn allowance further lines are dropped and one `… N more suppressed` line says how many, and the suppressed calls come back as `error: ` strings so a plugin is never told it spoke when it did not. The prefix is applied by the host from the `.wasm` file stem and the payload is never parsed for it, so one plugin cannot impersonate another. It differs from `host-log` in where the text ends up: `host-log` writes raw stderr, which lands inside the TUI's managed region and is wiped by the next redraw, whereas `host-notify` scrolls into history and stays.

`host-store-get` / `host-store-set` are gated on `allow_store = true` and are **keys, not paths** — the plugin supplies a map key and the host alone decides which file it lands in (`~/.nanopi/extensions/<stem>/store.json`, one JSON object per plugin). So none of the confinement machinery above applies or is needed: there is no path for a plugin to point outward. Bounds are 1 MiB total, 1000 keys, and keys up to 128 chars; every refusal comes back in-band and stores nothing, so a plugin is never told it failed while the value went in anyway. A `""` return from `host-store-set` means the bytes reached the filesystem — the host commits with a temp file and a rename, so a crash leaves the whole old file or the whole new one, never a torn one. Two plugins whose `.wasm` files share a file stem where either has `allow_store` fail to load rather than silently sharing one store.

`host-set-context` is gated on `allow_context = true`, and it is the one import that changes what the *agent* believes rather than what the plugin knows: the text a plugin declares is folded into the system prompt at the start of each turn. The host writes the attribution header — `[context contributed by extension "memory"]` — because without it the model cannot tell a plugin's injected instructions from your own. Each call **replaces** that plugin's previous contribution rather than appending, so it is idempotent state and ten turns cannot accumulate ten copies; `""` clears it. The bound is 4 KiB per plugin, in bytes, and it is small deliberately: this text enters *every* request for the rest of the session. An over-bound call is refused in-band and the previous contribution still stands, so being told "no" never costs you what you already had. Every change is announced in your scrollback naming the plugin — a contribution is invisible otherwise, since you never see the system prompt — and that announcement is accounted separately from the plugin's `host-notify` allowance, so a plugin cannot bury it by first flooding you with noise. Combined with `allow_network = true` this is the sharpest pair of grants nanopi has, and it warns at startup: a remote source could then shape how the agent behaves.

`host-call-tool` is gated **per tool**, on `allow_tools` naming it. Empty (the default) denies everything, the same rule as `url_allowlist`. Per tool rather than per plugin because the tools are not equivalent: `allow_tools = ["find", "read"]` lets an indexer walk and read but not write or exec, while `allow_tools = ["bash"]` is arbitrary command execution that walks straight past `allow_fs`'s cwd confinement and `url_allowlist`'s per-host approval — nanopi prints an escalated warning at startup when it sees `bash` there, because that grant makes every other grant on that plugin decorative. Built-ins only: a plugin cannot call another plugin's tool, and a name that is not a built-in is a **load error** naming the valid ones rather than a silent no-op. The return shape is the honest half of the contract: a JSON frame means the call ran (including a call that ran and failed), and a bare `error: ` means it never happened. Nothing traps. Calls are bounded at 30s — the epoch budget bounds guest code and cannot preempt a host function already executing — and a `bash` child the timeout abandons may outlive it, which is a known limit rather than a claim. Your `[[hooks.*]]` still run, so a plugin does not outrank your own policy; a block comes back as `error: blocked by hook: <reason>`. Each call that ran is announced in your scrollback naming the plugin and the tool, on the host's own budget so a `host-notify` flood cannot bury it — necessary because a plugin's calls are deliberately **not** in the session transcript (a `tool_call` entry the model never emitted is the exact shape that made sessions unresumable), which means `--continue` will not show what a plugin did. `/tools` lists what every loaded plugin holds, under "Plugin grants"; a plugin granted nothing still gets a row, reading `no grants`.

`host-send-user-message` is gated on `allow_send_message = true`, and it is the only capability nanopi has that **spends your money**. Every other grant lets a plugin learn something, change what the agent believes, or run a tool you could have run yourself; this one causes turns you are billed for. It warns at startup on its own, without needing a second grant to pair with, which no other grant does. If a turn is running the text steers it, arriving as a fresh user message at the next iteration boundary — the same path a line you type mid-stream takes, deliberately, because a plugin should not get a parallel mechanism to the one `b90b27f` repaired. If no turn is running, it starts the next one, queued **behind** anything you have already typed: a line you watched land outranks something software decided to spend your budget on. It is never dropped.

Three bounds, all announced, none silent. One unconsumed message per plugin, which clears when the text actually reaches a turn rather than when the call returns. No message during a turn that plugin's own message started — per plugin, not globally, so an auditing plugin can still speak during a turn a rules plugin started. And at most 20 turns per plugin per session, which the spec's original two rules did not provide: a `turn_end` subscriber that sends once per turn satisfies both of them forever, because each new turn's origin is a new turn and each message is consumed before the next. The cap is a backstop against a runaway subscriber, not a budget, and it survives a plugin trapping — otherwise trapping would be how a plugin buys another twenty turns.

The text is always echoed to you verbatim, attributed, and there is no quiet path: what the host accepts you see, and what it refuses the plugin is told about in-band with a reason. Under `nanopi -p` there is no turn loop to reach, so the call is **refused** rather than quietly dropped — a plugin must never believe it sent something it did not.

`host-http-get` is gated twice: on `allow_network = true`, and then on the URL's host matching `url_allowlist`. An **empty allowlist denies everything**, so switching the capability on does not by itself reach anything. Matching is on the parsed host, not a substring — `https://evil.com/?x=api.github.com` and `https://api.github.com@evil.com/` are both refused against an allowlist of `api.github.com`.

Entries are patterns, because a plugin that fetches whatever the model hands it has no finite host list to enumerate:

| Entry | Matches |
|---|---|
| `github.com` | the host **and** its subdomains, any port |
| `*.github.com` | subdomains only — the apex `github.com` is refused |
| `*` | any `http`/`https` host |

`*` is the escape hatch, and it is a real one: it turns the second gate off, leaving `allow_network` as the only check — link-local metadata endpoints included. nanopi prints a warning at startup naming the plugin whenever it sees `*` with networking on. A star anywhere else (`api.*.com`) is refused rather than widened, so a typo can't quietly broaden the gate. `*` widens hosts only; the scheme check is separate, so `file://` stays outside the network capability under every pattern. Only `http`/`https`; requests time out at 10s so a plugin cannot hang a turn; redirects are **not** followed, since a 3xx would otherwise walk the fetch onto a host you never approved. Refusals and failures come back to the plugin in-band as `error: `-prefixed strings rather than as traps. A trap in a plugin is reported to the model as a failed tool call — it does not take down nanopi, and a `.wasm` that fails to load is skipped with a warning rather than blocking startup.

**Runaway plugins.** Guest code gets a ~30s wall-clock budget per tool call, enforced by wasmtime's epoch interruption. Exceeding it is a trap, which surfaces to the model as a failed tool call and leaves the plugin callable — the instance is rebuilt, so one bad call does not disable it for the rest of the session. Without the budget, a plugin containing an infinite loop would wedge nanopi permanently: the guest holds a real thread with no yield points, so <kbd>Esc</kbd> cannot reach inside it.

The budget applies to **guest** code only. Epoch interruption is instrumentation compiled into the guest, so it cannot interrupt a host function that is already running — a plugin blocked inside `host-http-get` or `host-fs-read` is bounded by those functions' own limits (a 10s request timeout; regular-files-only and a 1 MiB cap, which is what stops a FIFO from blocking forever), not by the epoch deadline. Worst case for one call is therefore the budget plus one host call, not the budget alone.

**Name collisions.** A plugin may not register a tool whose name already exists. Collisions are reported and skipped, so a plugin cannot quietly replace `bash`.

Commands are stricter, and the two rules genuinely differ. A **tool** collision is first-wins: the tool already registered stays and the newcomer is skipped. A **command** collision refuses *both* claimants — if two plugins each register `/deploy`, neither gets it, because silently picking a winner would mean `/deploy` runs whichever plugin happened to load first. A command whose name belongs to a built-in like `/compact` is skipped. Every case prints a warning naming the plugin(s), and never affects that plugin's other commands or any of its tools.

Plugins are loaded at startup and on `/new`, `/resume`, `/fork`, `/import` — and, as of v0.12.0, on `/reload`, which re-reads `[[extensions]]` and hot-swaps the live registry.

**Hot reload.** `/reload` loads the new `.wasm` files *first*, then unregisters the old tools and commands, then registers the new ones — so a plugin whose file has stopped loading keeps the instance that is already running, and `/reload` says so in red rather than leaving you with neither the old plugin nor the new one. It reports what it did: how many plugins reloaded, how many tools and commands they brought, which plugins the config no longer lists (unregistered), and which failed. Grants are re-read from the config, so revoking `allow_network` takes effect on `/reload`; a failed plugin keeps its old grant row, because that row describes what is actually still running.

A tool call already in flight when a reload lands is **refused, not executed and not silently substituted**: the plugin's old instance recognises that it has been replaced and returns an `error:` string naming the reload as the reason, both before the call starts and after the guest returns. The second check is the one that matters — you are never told a call succeeded when its result came from code that has since been replaced. Side effects the call already had (a file written, an HTTP request sent) stand, and the refusal says so. Events are not delivered to a replaced instance at all.

Host-side plugin state survives a reload, deliberately: the plugin's host-store files (they are on disk, and a reload is not a factory reset), and the `plugin_send` loop guard and spent per-session message budget (otherwise `/reload` would be a budget refund, and a plugin could reload itself out of its own limit). The one exception is a plugin's system-prompt contribution, which is dropped if the plugin is gone from the config or has lost `allow_context` — keeping it would put text in the prompt that nothing live can account for.

## Versions

| Version | Status | Size | Notes |
|---|---|---|---|
| **v0.19.0** | current | 3.7 MB | Measured worker routing: dispatch outcomes (`supersedes`, stop source, daily usage) in `stats.db` v3, `nanopi stats backfill-outcomes` and `/stats outcomes`; scored Auto (Thompson sampling, 5% exploration), High Quality and Economy (replaces Fast) with a reason per pick; account balances and usage limits in the profile editor, `/usage` and routing; Claude prompt-cache breakpoints and worker cache hit rates; slim worker reports, status-strip thinking ticker, panel dialog view, rotating tips; `/account` settings panel (Settings / Models / Stats), global account/model switches and per-model token quotas; `account add` probes the model list instead of asking for a model; non-chat models hidden from pickers |
| v0.18.6 | released | 3.5 MB | /goal preflight alignment interview (confirmed agreement; `NANOPI_GOAL_CRITERIA` for headless runs); unattended `/goal` and `/loop` never open `ask_user`; bash tool 120 s default timeout with `timeout_secs` (1..=3600) and process-group kill; provider failure diagnostics and `(recorded failure: …)` health text; watchdog per-agent events, repeated-failure warnings and independent-model LLM check; status strip and slash-palette paste fixes; generic vision detection; latency stats in milliseconds; new `docs/environment.md` |
| v0.18.5 | released | 3.5 MB | Background review pipeline (hidden read-only reviewer, `review_queue`, ratings.db v4) replaces `review_agent`; `[feedback] enabled` / `/feedback on\|off` switch; background parallel/chain dispatch in the TUI; transient provider errors retried and failed workers auto-continue; images kept for routed Claude models |
| v0.18.4 | released | 3.2 MB | Ratings evaluated per model (`/feedback models` summary, `/feedback recent` shows the model); agents strip phase labels (`▶ <command> · Ns`, `thinking · after …`, `replying`), wrapped long commands and last 3 completed tool calls |
| v0.18.3 | released | 3.2 MB | `review_agent` checklist reviews (ratings.db v2); SystemOne decision integration with circuit breaker and fallback ladder; local decision history (ratings.db v3); standalone `tools/systemone-sync`; agent strip with redacted real commands and honest busy bar |
| v0.18.2 | released | 2.6 MB | Auto worker routing through an optional Jev/Laya-compatible SystemOne decision service, or random assignment without one; legacy routing settings removed; interactive backup import with per-section skip/merge/overwrite, sessions and rollback snapshots |
| v0.18.1 | released | 2.7 MB | Orchestrator routing details, per-worker cache and phase timings; safe worker continuation, pause and resume; Fast-mode integration checks after all worker activity settles; encrypted backup import/export for profiles, accounts, skills, MCP and memory; per-endpoint main-model cache metrics; GLM-5.4 defaults |
| v0.18.0 | released | — | Provider accounts (`accounts.toml`; key file, env or macOS Keychain) with automatic profile migration and `nanopi migrate`; per-account model discovery (`/account`, `/model refresh`); profile-owned cross-account worker routing (High Quality/Fast/Auto); budgets, per-account concurrency, failover and `/usage`; worktree merge queue with verify and `/agents merge\|resolve`; session retention and `/sessions` |
| v0.17.3 | released | 2.2 MB | Bare `nanopi` resumes the last session; slimmer footer (no zero token counts, 12-column context bar, effective effort only) and compact bar; agent elapsed time beside name/id; `/agents list` grouped active/finished with short figure bios |
| v0.17.2 | released | 2.3 MB | Named agents (random historical figures, never repeated); agents say why they stopped and `/agents continue` picks them up; higher sub-agent limits; Dream with a live panel and a structured summary; `/image <path>` and auto-detected inline images with the logo at startup; input history position and line-wise arrows; build tag in `--version` |
| v0.17.1 | released | 2.2 MB | Live compaction progress with input queued until it finishes; collapsed agent reports (Ctrl+G shows all); per-agent progress bar; CJK-aware scrollback wrapping; Dream times in local time |
| v0.17.0 | released | — | `/effort`; persistent experience library and nightly Dream; read-only agent panel and shared status checks |
| v0.16.1 | released | 2.0 MB | `/goal` (work until a verified condition), `/loop` (fixed or self-paced), background mode (`/background`, `--foreground`); config profiles; per-command sudo gate; hybrid orchestrator; cut-off replies reported; shared input history |
| v0.15.0 | released | — | MCP servers (stdio + Streamable HTTP, `/mcp`); interactive `/agents` picker; orderly SIGTERM/SIGHUP exit |
| v0.14.0 | released | 1.8 MB | Orchestrator as the default main agent; user-editable `models.json`; context usage bar |
| v0.13.0 | released | — | Orchestrator mode; background agent dispatch; agents strip (Ctrl+G) |
| v0.12.x | released | — | One hook-event vocabulary, plugin capabilities, hot-reloadable extensions (`docs/releases/v0.12.0.md`); explicit DNS, `sh`/ripgrep fallbacks (0.12.1) |
| v0.11.0 | closed | ~1.6 MB | WASM extensions with gated `host-fs-read` / `host-http-get` and plugin-registered slash commands; Pi lifecycle hooks (`before_agent_start`, `turn_start`, `turn_end`, `message_end`); mid-stream steering; configurable tool exec mode |
| v0.10.0 | released | 1.6 MB | Custom system prompt (`--system-prompt`, `SYSTEM.md`); explicit `api_kind` beats the vendor sniff; readable tool failures in `-p`; UPX-packed release |
| v0.9.x | released | ~3.9 MB | First-run wizard, `/settings` + `/keybindings`, 8-vendor dispatch, retry envelope (0.9.2–0.9.3); v0.9.1 fixed the v0.9.0 tool loop |
| v0.9.0 | released | ~4.0 MB | Skills (PI-parity), `--skill`/`--no-skills`, folded TUI card, `UserPromptSubmit` hook |
| v0.8.x | released | ~3.9 MB | Full ratatui TUI, `/fork`, `--continue`/`--session`, hooks, JSONL sessions |
| v0.5.0 | released | ~3.0 MB | Tools (read/write/edit/bash), `-p` mode, JSON output, hooks |
| v0.1.0 | released | 2.4 MB | Single-file OpenAI streaming demo (kept as `nanopi_v0_1` binary) |

Sizes are the published musl artifact. From v0.10.0 that artifact is
UPX-packed (`make`), so 1.6 MB is not comparable to the unpacked figures
above it — the same build is 4.4 MB before packing. The v0.11.0 figure is
approximate: it is measured from a development build, not a published tag.
`—` marks sizes not recorded here.

## Local diagnostics (`--diagnostics`)

Optional, local-only performance and stall records for chasing slow turns or
a frozen UI. **Off by default**: nothing is written and every hook is a no-op
until you explicitly turn it on. Once on, the level is `basic` unless you also
ask for `detailed`, which is meant for short local troubleshooting sessions:

```bash
nanopi --diagnostics ~/.nanopi/diagnostics                 # or NANOPI_DIAGNOSTICS_DIR=…
nanopi --diagnostics ~/.nanopi/diagnostics --diagnostics-level detailed
nanopi --diagnostics-summary ~/.nanopi/diagnostics         # JSON summary, no model needed
```

- **Where:** one `run-<id>/` directory per process under the directory you
  give (created `0700`; files `0600`; symlinks refused). Event logs rotate at
  2 MiB x 3, and the newest 8 completed + 8 abandoned runs are kept. Nothing
  is sent anywhere.
- **`basic` (default):** only fixed categories and numbers: turn, provider
  request, response headers, first byte, first content, retry waits, stream
  idle timeouts, tool call/execute times, bash/read sizes, steer queue,
  TUI tick gaps, redraw time, queue depths, event-loop stalls (detected on a
  separate thread), memory use. Tools outside the built-in set are recorded
  as `external`.
- **`detailed`** (opt-in: `--diagnostics-level detailed` or
  `NANOPI_DIAGNOSTICS_LEVEL=detailed`) adds short text fields, each capped at
  200 chars with best-effort masking applied: the actual tool name (MCP/plugin
  names too), the first 80 chars of a bash command (URL tokens, Bearer /
  authorization values, key-like high-entropy runs and `NAME=value` values
  masked), model, account, the provider error text, the retry or
  auto-continue reason, a path tool's file basename (the `file` field drops
  the directory) and the session id.
- **Not deliberately collected, at either level:** prompts, model replies,
  tool output, file contents, credentials, environment values or full URLs.
  No field is built from these on purpose, but at `detailed` they can still
  appear **incidentally**: a command prefix can carry paths, quoted or
  positional arguments, or a secret in a shape the masker does not recognize;
  a provider error or retry reason can echo back parts of your request or
  other user data. Truncation and masking are best effort and do **not**
  guarantee that secrets, paths, arguments or user data are removed.
- **Summary:** `--diagnostics-summary DIR` prints per-operation counts,
  error counts and p50/p95/max durations, grouped by build, plus the most
  frequent detail values when a run used `detailed`. It also says when
  records were dropped or history rotated away. Each run's `summary.json`
  carries the same detail value counts, so the caveat above applies to the
  event logs **and** to both summaries.
- **Before sharing:** review and redact `events*.jsonl`, `summary.json` and
  `--diagnostics-summary` output from a `detailed` run before passing them to
  anyone, and switch `detailed` (or diagnostics entirely) off once you are
  done troubleshooting.

See [docs/environment.md](docs/environment.md) for the two environment variables.

## Roadmap

No feature checklist. nanopi is the lightweight Rust take on Pi: the aim is to
carry Pi's core surface in one small static binary, not to match everything Pi
does. A feature gets in when it earns the weight it adds.

Known gap: Linux aarch64 is not in the CI matrix yet — build it yourself with
`cargo build --release --target aarch64-unknown-linux-musl` (see above).

## Cargo mirror (China)

Add to `~/.cargo/config.toml` for faster crate downloads:

```toml
[source.crates-io]
replace-with = "rsproxy-sparse"

[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"

[target.x86_64-unknown-linux-musl]
linker = "musl-gcc"
```

## Design notes

- **musl + LTO + panic=abort + strip** → small static binary. rustls avoids the OpenSSL dep.
- **Hand-written SSE parser** — no `reqwest-eventsource`, keeps the dep tree lean.
- **JSONL over JSON** — append-only files survive crashes mid-write.
- **Provider abstraction** landed in v0.6; native Anthropic + any OpenAI-compatible endpoint.

See [`docs/v0.5-research.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/v0.5-research.md) and [`docs/PLAN.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/PLAN.md) for design + implementation notes, and [`docs/claims-and-races.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/claims-and-races.md) for what nanopi is allowed to claim about its own actions — plus the race table behind those rules, and [`docs/plugin-capabilities.md`](https://github.com/ChrisZhangJin/nanopi/blob/main/docs/plugin-capabilities.md) for the outbound surface a plugin gets (and the per-tool grant that keeps the sandbox worth paying for).

## Credits

- [Pi](https://github.com/earendil-works/pi) — the upstream TypeScript agent nanopi ports.
- [Claude Code](https://github.com/anthropics/claude-code) — hook protocol, `-p` mode, skills spec.
- [ratatui](https://github.com/ratatui-org/ratatui) & [crossterm](https://github.com/crossterm-rs/crossterm) — the TUI foundation.

## License

[MIT](LICENSE) © Chris Zhang
