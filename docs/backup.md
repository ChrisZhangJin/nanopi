# Backup and restore

`nanopi backup export|import` (and the same commands as `/backup` in the TUI)
move nanopi's global user data between machines. The session-level `/export`
and `/import` commands, which copy one conversation, are separate.

```sh
nanopi backup export                                   # everything but sessions, with credentials
nanopi backup export --only profiles --profile work --without-secrets
nanopi backup export --include-sessions                # also conversation files
nanopi backup import nanopi-backup-20261204-153012.npbak --dry-run   # preview only
nanopi backup import nanopi-backup-20261204-153012.npbak             # compare, choose, type `import`
nanopi backup import ~/old.npbak --rename-profile default=laptop
nanopi backup import b.npbak --profiles overwrite --sessions skip --yes   # scripted
```

## Export output

Export never asks for a file name. It writes
`nanopi-backup-YYYYMMDD-HHMMSS.npbak` (local time) into the **current
directory**; if that name is taken it uses `…-2.npbak`, `…-3.npbak`, and so
on. An existing file is never replaced. The bundle is first written to a
hidden temporary file in the same directory and only gets its final name
once it is complete and synced; on any failure the temporary file is
removed. The full absolute path is printed as the last line.

On a terminal the CLI shows the current step on one status line —
collecting, compressing, deriving the key and encrypting, writing — with the
real size at each step; the TUI shows the same steps in its status line.
Piped or scripted runs print only the final summary.

The payload is always compressed (DEFLATE) and then encrypted; there is
nothing to choose. Older uncompressed bundles (format version 1) still
import.

## What is included

| Section    | Contents |
|------------|----------|
| `profiles` | each profile's saved config, its inline `api_key` and its wizard-managed `api_key` file |
| `accounts` | `accounts.toml` entries, their managed key files under `accounts/` and inline keys |
| `skills`   | whole directories (and flat `.md` skills) under `~/.nanopi/skills`; symlinks are skipped |
| `mcp`      | `mcp.json` servers as a typed projection (command/args/env or url/type/headers) |
| `memory`   | long-term memory entries in `memory/library`; never daily notes |
| `sessions` | only with `--include-sessions` (or `--only sessions`): `sessions/<id>.jsonl` conversation files |

Selecting a profile always pulls in the accounts it references.

Sessions are full conversation transcripts — code, tool output, anything
pasted — so they are never exported by default, and export warns when they
are included. Worker (sub-agent) transcripts live in agent folders and are
never included; the machine-local `sessions/active` pointer is not either.

## Secrets

Every backup is encrypted and authenticated (PBKDF2-HMAC-SHA256 +
AES-256-GCM, via `ring`). The header — including the format version and
compression flag — is authenticated too. On import the stated uncompressed
size is checked against the 256 MiB limit before anything is decompressed,
and only after the password has authenticated the file. Compressing before
encrypting reveals the compressed size; that matters only when an attacker
can repeatedly mix chosen input with secrets and watch sizes (CRIME/BREACH),
which an offline, one-shot, password-sealed backup does not allow. The password is read without echo; it is never
accepted as an argument. Scripts can use `--password-stdin` on the CLI.

Secret values are included by default, because a backup should restore
faithfully and every bundle is encrypted. This covers account key files and
inline keys, profile `api_key` files and inline keys, literal MCP env/header
values, credential-bearing URLs and environment memory. On import, account
keys are written to new private (0600) files under `accounts/` and the
account definitions are updated to point at them. Profile keys go back to the
profile's own `api_key` file. Environment variables and Keychain items are
never read and stay references.

`--include-secrets` has been removed, and passing it is an error that points
to the new default. With `--without-secrets`, nanopi omits rather than scrubs
anything ambiguous:

* key files, inline `api_key`/`key` values and environment-kind memory;
* literal MCP `env`/header values (only pure `${VAR}` references, optionally
  after `Bearer`/`Basic`/`Token`, are kept);
* whole MCP servers whose URL has userinfo, a query or a fragment, or whose
  arguments look credential-bearing;
* whole profiles with a string under a credential-like key or such a URL
  anywhere, accounts whose `base_url` has a query/fragment, and profiles
  that depend on an omitted account.

Backups made with `--without-secrets`, and backups made by v0.18.1 or
earlier without `--include-secrets` (that version left keys out by default),
contain no keys. Those keys cannot be recovered from the file, and the import
preview says so. After importing, set them again with `account edit` or the
profile wizard, or export again on the source machine.

Free-form text (hook commands, skill files, memory text) is not scanned; it
is protected only by the encryption. Environment variables and Keychain items are never
read — accounts using them keep the reference. Only key files nanopi manages
are copied; any other `api_key_file` stays a reference to a file that is not
copied.

## Import: skip, merge or overwrite

Import accepts both the current compressed bundles and older uncompressed
(version 1) ones. After the password it reads, decrypts and decompresses
the file (with the same step display as export), validates everything, and
shows what the backup contains next to what already exists here — names
and counts only, never a secret value.

It then asks one question per group that is present in the backup:

| Group                 | Items                              | Matched by        |
|-----------------------|------------------------------------|-------------------|
| profiles & accounts   | profiles and the accounts they use | name / account id |
| skills & MCP servers  | skill folders, `mcp.json` entries  | name              |
| memory                | long-term memory entries           | stable id         |
| sessions              | conversation files                 | session id        |

* **skip** — import nothing from the group.
* **merge** (default; just press Enter) — add what is missing. Items that
  already exist here with the same name/id stay unchanged and are listed
  as kept.
* **overwrite** — the imported version replaces items with the same
  name/id. Unrelated local items are never deleted.

Some local items are never replaced, whatever you choose, and the plan says
why: the active session of any directory (`sessions/active`), memory that
was archived, trashed or forgotten here, symlinks, and legacy flat
`profiles/<name>.toml` files. Overwriting a profile keeps its local
`[trust]`/`[sudo]`/memory-disclosure settings, and keeps the local
credential of a profile or account whose backup copy carries none. Every
profile that is written must have its accounts after the import.

The final screen lists every addition, replacement and kept item, the
executable-configuration notice, and asks you to type `import`.

In the TUI, `/backup import <file>` opens an interactive review once the
password is accepted and the bundle is read. It does not ask these questions
as text:

1. **Sections**: one row per section in the backup, with new/conflict/identical
   counts and a `skip | merge | overwrite` selector. Use ↑↓ to move and ←→ or
   Space to change a choice. Enter opens a section's items, and "Review plan"
   continues. Esc cancels and nothing is written.
2. **Details**: every item with its status (new, conflict, will replace,
   identical, protected) and its flags (⚙ executable, ⚠ no credential). Only
   names are shown, never config text or keys.
3. **Plan**: totals, the rollback-snapshot location, the live executable
   configuration warning, and missing credentials, with the actions `Back`,
   `Cancel` and `Import`. Focus starts on `Back`. If anything would be
   overwritten, `Import` opens a confirmation whose default is `Cancel`.
4. **Result**: the absolute path of the rollback snapshot and next steps (for
   example `/account edit <id>` for an account imported without a key).
   Nothing is reloaded or activated.

On terminals narrower than 72 columns the overlay switches to a one-column
layout. `--dry-run` and `--yes` work as on the command line.

Scripts: `--profiles`, `--skills`, `--memory` and `--sessions` each take
`skip|merge|overwrite`; `--yes` applies with merge for any group not given;
`--dry-run` shows the plan and writes nothing. With `--password-stdin`,
review with `--dry-run` first and then pass `--yes`.

### Rollback

Before anything is replaced, nanopi saves the current local version of
every item it will replace as a normal backup bundle,
`nanopi-rollback-YYYYMMDD-HHMMSS.npbak`, in the current directory (same
collision-free naming and atomic write as export). It is compressed and
encrypted with **the password of the backup you are importing**, and it
includes secrets (the credentials of replaced profiles/accounts). Its full
path is printed. To undo an overwrite, import it with `overwrite` for the
affected groups.

If any step of the import fails, every file it created is removed and every
file, skill folder and `mcp.json` it replaced is restored byte for byte;
the snapshot is then deleted because nothing changed. Skill folders are
replaced by staging the new folder completely and swapping it in, so a
skill is never half-written. The memory index is rebuilt after memory
changes; sessions have no index (`/resume` lists them by directory).

## Import safety

* The bundle is decrypted, validated and compared with this machine before
  anything is written. Invalid names, paths, sizes or unresolvable profile
  → account references stop the import with nothing written.
* `[trust]`, `[sudo]` and memory disclosure grants are never imported, and no
  profile is activated.
* Skills, MCP servers and a profile's hooks/extensions/verify commands are
  executable configuration. They are installed to their normal live
  locations (`~/.nanopi/skills`, `~/.nanopi/mcp.json`, the profile's
  config); the preview warns about this before you type `import`. Nothing
  runs during import — they take effect on the next reload/restart — so only
  import backups you trust.
* A running session is not reloaded; imported data applies after the next
  reload/restart.
