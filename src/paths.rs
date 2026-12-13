//! Shared filesystem-path helpers for `~/.nanopi`.
//!
//! Global root precedence: `NANOPI_BASE`, legacy `NANOPI_HOME`, the
//! per-user migration locator, then the OS home directory's `.nanopi`.
//! Environment overrides name the data root itself, not its parent.
//!
//! Skill discovery adds two more locations, mirroring PI's model:
//! - user   `<nanopi_home>/skills`
//! - project `<cwd>/.nanopi/skills`
//!
//! `expand_home` is the single place that turns a user-written `~/…`
//! into a real path. It lives here so writers (the wizard) and readers
//! (`main`, `agent::hook`) can't disagree about where `~` points — they
//! did, and on Windows that broke every first run: `dirs::home_dir()`
//! resolved the profile folder while the reader looked only at `$HOME`,
//! which cmd and PowerShell never set.

use std::path::{Path, PathBuf};

/// The global nanopi data root. An explicit environment override always
/// wins; a broken locator does not silently reactivate the default root.
pub fn nanopi_home() -> Option<PathBuf> {
    if let Some((_, path)) = base_override() {
        return Some(path);
    }
    crate::base::default_root(&dirs::home_dir()?).ok()
}

pub(crate) fn base_override() -> Option<(&'static str, PathBuf)> {
    select_base_override(
        std::env::var_os("NANOPI_BASE"),
        std::env::var_os("NANOPI_HOME"),
    )
}

fn select_base_override(
    base: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<(&'static str, PathBuf)> {
    base.filter(|p| !p.is_empty())
        .map(|p| ("NANOPI_BASE", p.into()))
        .or_else(|| {
            home.filter(|p| !p.is_empty())
                .map(|p| ("NANOPI_HOME", p.into()))
        })
}

/// A migration destination expands the OS-user tilde spelling, not the
/// special `~/.nanopi/...` config shorthand for the *current* data root.
pub(crate) fn expand_base_destination(s: &str) -> PathBuf {
    expand_against(s, None, home_dir())
}

/// The user's home directory. `HOME` wins when set and non-empty (it's
/// what shells and `~` mean to the user); otherwise `dirs::home_dir()`,
/// which is the only thing that works on Windows — cmd and PowerShell
/// set `USERPROFILE`, never `HOME`.
pub fn home_dir() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("HOME") {
        if !h.is_empty() {
            return Some(PathBuf::from(h));
        }
    }
    dirs::home_dir()
}

/// Expand a leading `~`, `$HOME`, or `${HOME}` in a config-supplied
/// path string. Both `/` and `\` separators are accepted after the
/// prefix so hand-written Windows configs work.
///
/// `~/.nanopi/...` resolves through [`nanopi_home`], so a redirected
/// base directory stays consistent with everything else that writes
/// there. Anything else resolves through [`home_dir`].
///
/// Best-effort: an unrecognized prefix, or a home dir that can't be
/// resolved at all, yields the input unchanged.
pub fn expand_home(s: &str) -> PathBuf {
    expand_against(s, nanopi_home(), home_dir())
}

/// Expand against a specific nanopi home (migration may target another root).
pub(crate) fn expand_home_in(s: &str, home: &Path) -> PathBuf {
    expand_against(s, Some(home.to_owned()), home_dir())
}

/// The body of [`expand_home`], with both roots injected. Tests drive
/// this directly rather than mutating `NANOPI_HOME`, which would race
/// the other env-mutating tests in this crate.
fn expand_against(s: &str, nanopi_root: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    let Some(rest) = strip_home_prefix(s) else {
        return PathBuf::from(s);
    };
    // `~/.nanopi/x` must land wherever the rest of nanopi writes, which
    // may be somewhere other than $HOME/.nanopi.
    if let Some(inner) = strip_any(rest, &[".nanopi/", ".nanopi\\"]) {
        if let Some(root) = nanopi_root {
            return root.join(sep_to_native(inner));
        }
    }
    match home {
        Some(h) => h.join(sep_to_native(rest)),
        None => PathBuf::from(s),
    }
}

/// Strip a home-denoting prefix, returning the remainder. Bare `~` and
/// `$HOME` with no trailing separator mean the home dir itself.
fn strip_home_prefix(s: &str) -> Option<&str> {
    if s == "~" || s == "$HOME" || s == "${HOME}" {
        return Some("");
    }
    strip_any(
        s,
        &["~/", "~\\", "${HOME}/", "${HOME}\\", "$HOME/", "$HOME\\"],
    )
}

fn strip_any<'a>(s: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|p| s.strip_prefix(p))
}

/// Rewrite `\` to `/` on Unix so a Windows-style tail still joins into
/// one path per component instead of a single weird filename. On
/// Windows both separators are already understood, so leave it alone.
fn sep_to_native(s: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(s)
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(s.replace('\\', "/"))
    }
}

/// The global config file: the active profile's (see
/// `crate::profile`). With no profiles in use that is `config.toml`.
pub fn global_config_path() -> Option<PathBuf> {
    crate::profile::current_config_path()
}

/// The global `settings.toml`.
pub fn global_settings_path() -> Option<PathBuf> {
    nanopi_home().map(|h| h.join("settings.toml"))
}

/// The global `models.json` (see `crate::model_catalogue`).
///
/// Global only, with no project-local sibling: creating any file under
/// a project's `.nanopi/` flips that cwd from `NoProjectResources` to
/// `NeedsPrompt` in `crate::trust`, which would change the trust
/// posture of every repo that adopted a project-scoped catalogue.
pub fn global_models_path() -> Option<PathBuf> {
    nanopi_home().map(|h| h.join("models.json"))
}

/// The global `mcp.json` (see `crate::mcp::config`).
///
/// Global only, with no project-local sibling, for the same reason as
/// [`global_models_path`] above: `trust::check_trust_status` returns
/// `NoProjectResources` only while `<cwd>/.nanopi` does not exist, so a
/// project-scoped `mcp.json` would flip every repo that adopted one to
/// `NeedsPrompt` — which resolves as *untrusted* and silently disables
/// that repo's skills, `SYSTEM.md` overrides and project agents.
pub fn global_mcp_path() -> Option<PathBuf> {
    nanopi_home().map(|h| h.join("mcp.json"))
}

/// The TUI's prompt history (Up / Down in the input box) for the
/// workspace `cwd` is in: `<home>/history/<key>.jsonl`, shared by every
/// session in that workspace but not across workspaces — Up in one repo
/// used to recall prompts typed in another. The workspace is the git
/// repo root (a linked worktree counts as its main repo), else `cwd`;
/// see [`history_key`]. One JSON string per line so multi-line prompts
/// survive. The old global `history.jsonl` is neither read nor removed:
/// its entries can't be attributed to a workspace.
pub fn history_path(cwd: &Path) -> Option<PathBuf> {
    nanopi_home().map(|h| history_path_in(&h, cwd))
}

fn history_path_in(home: &Path, cwd: &Path) -> PathBuf {
    home.join("history")
        .join(format!("{}.jsonl", history_key(cwd)))
}

/// `<dir-name>-<16 hex>`: the workspace root's directory name (sanitized,
/// for a human browsing the folder) plus a stable hash of its full path,
/// so two `app/` checkouts don't collide and the path itself is not
/// spelled out in the file name.
pub fn history_key(cwd: &Path) -> String {
    let root = workspace_root(cwd);
    let name: String = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let name = if name.is_empty() || name.chars().all(|c| c == '.') {
        "root".to_string()
    } else {
        name
    };
    format!(
        "{name}-{:016x}",
        fnv1a64(root.as_os_str().as_encoded_bytes())
    )
}

/// 64-bit FNV-1a: fixed constants, so the key is stable across builds
/// and Rust versions (std's `DefaultHasher` makes no such promise).
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The canonical root of the git repo containing `cwd` — a linked
/// worktree (`.git` file pointing at `<main>/.git/worktrees/<n>`) maps
/// to its main repo's root — or canonical `cwd` outside any repo.
/// Like `watchdog::baseline::repo_name`, but the full path.
pub fn workspace_root(cwd: &Path) -> PathBuf {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let start = canon(cwd);
    let mut dir = start.clone();
    for _ in 0..256 {
        let git = dir.join(".git");
        if git.is_dir() {
            return dir;
        }
        if git.is_file() {
            let main = std::fs::read_to_string(&git).ok().and_then(|t| {
                let gitdir = t
                    .lines()
                    .find_map(|l| l.strip_prefix("gitdir:"))?
                    .trim()
                    .to_string();
                let path = canon(&dir.join(gitdir));
                let worktrees = path.parent()?;
                if worktrees.file_name()? != "worktrees" {
                    return None;
                }
                let dot_git = worktrees.parent()?;
                // `<main>/.git/worktrees/x` → `<main>`; a bare repo's
                // `<repo>.git/worktrees/x` → `<repo>.git` itself.
                Some(if dot_git.file_name()? == ".git" {
                    dot_git.parent()?.to_path_buf()
                } else {
                    dot_git.to_path_buf()
                })
            });
            return main.unwrap_or(dir);
        }
        if !dir.pop() {
            break;
        }
    }
    start
}

/// Directory holding `<cwd-key>=trusted|denied` markers.
pub fn trust_dir() -> Option<PathBuf> {
    nanopi_home().map(|h| h.join("trust"))
}

/// User-scope skills root.
pub fn user_skills_dir() -> Option<PathBuf> {
    nanopi_home().map(|h| h.join("skills"))
}

/// Project-scope skills root inside a given cwd.
pub fn project_skills_dir(cwd: &Path) -> PathBuf {
    cwd.join(".nanopi").join("skills")
}

/// User-scope agents root (`~/.nanopi/agents`).
pub fn user_agents_dir() -> Option<PathBuf> {
    nanopi_home().map(|h| h.join("agents"))
}

/// Project-scope agents (archive) root inside a given cwd (D-01: the single
/// definition of the archive root). Built-in search tools (`grep`, `find`)
/// must exclude this path unconditionally, even with `all=true` (D-08) —
/// agents must not search other agents' briefs/reports/transcripts.
pub fn project_agents_dir(cwd: &Path) -> PathBuf {
    cwd.join(".nanopi").join("agents")
}

/// True if `path` equals or is nested inside `agents_root`, comparing both
/// lexically (joined from the same cwd) and, when possible, canonicalized
/// (to also catch a symlinked cwd). Independent of `all` — the archive
/// must stay hidden under every flag combination (D-08).
///
/// Shared by `tool::find` and `tool::grep` (WR-03): this check is
/// security-relevant, so there must be exactly one copy to fix if a
/// canonicalization edge case or bypass is ever found.
pub fn is_within_agents_root(path: &Path, agents_root: &Path) -> bool {
    if path == agents_root || path.starts_with(agents_root) {
        return true;
    }
    if let (Ok(p), Ok(a)) = (
        std::fs::canonicalize(path),
        std::fs::canonicalize(agents_root),
    ) {
        if p == a || p.starts_with(&a) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
