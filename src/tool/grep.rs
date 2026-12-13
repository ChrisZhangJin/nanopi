//! `grep` tool — recursively search file contents for a regex.
//!
//! Read-only, cwd-bounded. Skips binary files (detected by NUL byte in the
//! first 4 KB). Same ignore list as `find`. Output is `path:line:content`
//! per match, capped at 500 matches; overflow noted in metadata.
//!
//! # Two engines, one contract
//!
//! Searching runs through `rg` when ripgrep is on PATH, and through the
//! built-in walker below when it is not. The built-in is NOT a legacy
//! path: it is what keeps the "zero runtime deps" promise in the crate
//! description true, and it is the only engine available on a fresh
//! Android/Alpine box. ripgrep is an optional accelerator, never a
//! requirement. `NANOPI_NO_RIPGREP=1` forces the built-in.
//!
//! The flags in `ripgrep_args` exist to make the two engines agree, and
//! every one of them was chosen against measured `rg` output, not from
//! the man page:
//!
//!   - `--no-config` — a user's `RIPGREP_CONFIG_PATH` would otherwise
//!     silently change this tool's semantics per machine.
//!   - `--no-unicode` — matches the built-in's `unicode(false)`.
//!   - `--no-ignore` — the built-in has never read `.gitignore`; without
//!     this, results would depend on whether the repo is a git checkout.
//!   - `--sort path` — rg's parallel walk emits in nondeterministic
//!     order. That is fine for a human and bad here: it makes identical
//!     queries return differently-ordered output, and it makes the
//!     500-match cap keep a *random* 500. Costs the parallel walk, still
//!     comfortably faster than the built-in.
//!   - `--glob '!<dir>'` per `IGNORE_DIRS` — rg only skips those via
//!     `.gitignore`, which `--no-ignore` just turned off.
//!
//! Two divergences are known and deliberate:
//!
//!   - **Non-UTF-8 files.** The built-in skips a file whose bytes are not
//!     valid UTF-8; rg searches it and reports matches with replacement
//!     characters. rg's behaviour is the more useful one, and the
//!     built-in's is not worth a second full read of every file to
//!     imitate.
//!   - **Binary detection.** Both skip binaries; the built-in looks for a
//!     NUL in the first 4 KB, rg uses its own heuristic over a larger
//!     window. Files that are binary-ish past 4 KB may differ.
//!
//! `metadata.engine` says which ran, so a surprising result set can be
//! attributed instead of guessed at.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::agent::context::ToolSpec;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

const MAX_MATCHES: usize = 500;
const MAX_DEPTH: usize = 32;
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024; // skip files > 5 MB
const IGNORE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "dist",
    "build",
    ".direnv",
];

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Recursively search file contents for a regex. Read-only; skips binary files, .git/node_modules/target, and files > 5 MB. Output format: path:line:content.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Regex to match against each line."
                    },
                    "path": {
                        "type": "string",
                        "description": "Base directory or single file (absolute or relative to cwd). Defaults to cwd."
                    },
                    "case_insensitive": {
                        "type": "boolean",
                        "description": "Case-insensitive match."
                    },
                    "all": {
                        "type": "boolean",
                        "description": "Include dotfiles/dotdirs and ignored dirs."
                    }
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("pattern must be a string".into()))?;
        let ci = args["case_insensitive"].as_bool().unwrap_or(false);
        let all = args["all"].as_bool().unwrap_or(false);
        // Bytes regex, `unicode(false)`: ASCII case-folding and the same
        // language as rg's `--no-unicode` — see `tool::build_regex`.
        let re = crate::tool::build_regex(pattern, ci)
            .map_err(|e| ToolError::InvalidArgs(format!("invalid regex: {e}")))?;
        let base_str = args["path"].as_str().unwrap_or(".");
        let base = resolve_path_within(&ctx.cwd, base_str)?;
        let root = if base.is_dir() {
            base.clone()
        } else {
            base.parent().unwrap_or(Path::new(".")).to_path_buf()
        };
        let agents_root = crate::paths::project_agents_dir(&ctx.cwd);
        let agents_root = std::fs::canonicalize(&agents_root).unwrap_or(agents_root);

        let mut matches: Vec<String> = Vec::new();
        let mut truncated = false;
        let mut files_scanned = 0usize;

        // D-08: the archive is excluded unconditionally, even when the
        // caller explicitly points `path` inside `.nanopi/agents` —
        // nothing to search, so skip both engines entirely.
        let engine = if is_within_agents_root(&base, &agents_root) {
            "builtin"
        // `re` is built above on BOTH paths and is what rejects a bad
        // pattern. Handing the pattern straight to rg would report an
        // invalid regex as a tool Execution error (rg exit code 2) rather
        // than InvalidArgs, and would accept rg-only syntax that the
        // built-in cannot parse — making the tool's accepted language
        // depend on whether ripgrep happens to be installed.
        } else if let Some(rg) = ripgrep_path() {
            match search_ripgrep(
                rg,
                pattern,
                &base,
                &root,
                ci,
                all,
                &agents_root,
                &mut matches,
                &mut truncated,
            )
            .await
            {
                Ok(()) => "ripgrep",
                // Falling back rather than surfacing the error: a broken
                // rg (missing shared lib, killed by a seccomp profile,
                // ENOMEM) must not take the grep tool down with it when
                // a working engine is compiled in.
                Err(e) => {
                    crate::note!(
                        "grep: ripgrep failed ({e}) — falling back to built-in search"
                    );
                    matches.clear();
                    truncated = false;
                    search_builtin(
                        &base,
                        &root,
                        &re,
                        all,
                        &agents_root,
                        &mut matches,
                        &mut truncated,
                        &mut files_scanned,
                    );
                    "builtin"
                }
            }
        } else {
            search_builtin(
                &base,
                &root,
                &re,
                all,
                &agents_root,
                &mut matches,
                &mut truncated,
                &mut files_scanned,
            );
            "builtin"
        };

        let out = if matches.is_empty() {
            String::new()
        } else {
            matches.join("\n") + "\n"
        };

        Ok(ToolOutput {
            content: out,
            is_error: false,
            images: Vec::new(),
            metadata: Some(json!({
                "base": base.display().to_string(),
                "matches": matches.len(),
                // rg does not report a scanned-file count without
                // `--stats`, whose output would have to be parsed back out
                // of the match stream and is unavailable anyway once the
                // cap short-circuits the read. Reported as null rather
                // than as the number of files that *matched*, which is a
                // different number and would quietly mislead.
                "files_scanned": if engine == "builtin" { json!(files_scanned) } else { Value::Null },
                "truncated": truncated,
                "engine": engine,
            })),
        })
    }
}

/// Resolved once per process: a PATH scan per grep call is pointless, and
/// ripgrep does not appear or vanish mid-session in any way we care about.
fn ripgrep_path() -> Option<&'static Path> {
    static RG: OnceLock<Option<PathBuf>> = OnceLock::new();
    RG.get_or_init(|| {
        // The opt-out is checked here, not at the call site, so the
        // built-in path is reached identically whether rg is absent or
        // merely disabled.
        if std::env::var_os("NANOPI_NO_RIPGREP").is_some_and(|v| !v.is_empty() && v != "0") {
            return None;
        }
        crate::util::which::which("rg")
    })
    .as_deref()
}

/// Flags for one search. Split out from the spawn so a test can assert on
/// the argument vector without needing rg installed — the flags ARE the
/// compatibility contract, and a silent drop of `--no-config` or
/// `--sort` would not show up in output on a clean machine.
fn ripgrep_args(pattern: &str, target: &str, ci: bool, all: bool, agents_glob: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = [
        "--no-heading",
        "--line-number",
        "--with-filename",
        "--no-messages",
        "--no-config",
        "--color",
        "never",
        "--no-unicode",
        "--no-ignore",
        "--sort",
        "path",
        "--max-filesize",
        // 5M is 5 MiB in rg's parser, matching MAX_FILE_BYTES exactly.
        "5M",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.push("--max-depth".into());
    a.push(MAX_DEPTH.to_string());
    if ci {
        a.push("-i".into());
    }
    if all {
        // The built-in's `all` means dotfiles AND the ignore list.
        a.push("--hidden".into());
    } else {
        // rg already skips hidden entries by default, which covers the
        // dot-prefixed members of IGNORE_DIRS; the rest need globs.
        for d in IGNORE_DIRS {
            a.push(format!("--glob=!{d}"));
        }
    }
    // D-08: the archive exclusion is pushed UNCONDITIONALLY — outside the
    // `all` branch above — so `.nanopi/agents` stays hidden even when the
    // caller passes `all=true`. Anchored to the search root with a
    // leading `/` so it does not also match a nested directory of the
    // same name.
    if let Some(g) = agents_glob {
        a.push(format!("--glob=!/{g}"));
    }
    // `-e` and `--` so a pattern or path starting with `-` is not read as
    // a flag. The built-in has no such hazard, and forgetting them here
    // would make `grep -foo` an error on one engine only.
    a.push("-e".into());
    a.push(pattern.to_string());
    a.push("--".into());
    a.push(target.to_string());
    a
}

#[allow(clippy::too_many_arguments)]
async fn search_ripgrep(
    rg: &Path,
    pattern: &str,
    base: &Path,
    root: &Path,
    ci: bool,
    all: bool,
    agents_root: &Path,
    out: &mut Vec<String>,
    truncated: &mut bool,
) -> Result<(), String> {
    // Run from `root` and name the target relatively, so rg's own output
    // is already root-relative and no path rewriting is needed beyond the
    // "./" strip below.
    let target = if base.is_file() {
        base.strip_prefix(root)
            .unwrap_or(base)
            .to_string_lossy()
            .to_string()
    } else {
        ".".to_string()
    };

    // D-08: only exclude when the archive root is actually inside the
    // directory rg will search — if it isn't (e.g. a disjoint subtree
    // target), there's nothing to exclude and no glob is needed.
    let glob = agents_root
        .strip_prefix(root)
        .ok()
        .map(|rel| rel.to_string_lossy().replace('\\', "/"));

    let mut child = tokio::process::Command::new(rg)
        .args(ripgrep_args(pattern, &target, ci, all, glob.as_deref()))
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;

    let stdout = child.stdout.take().ok_or("stdout not captured")?;
    // Read bytes and decode each line lossily rather than using
    // `BufReader::lines()`, which yields `InvalidData` for a stream that
    // is not wholly valid UTF-8. rg copies matched bytes through
    // verbatim, so ONE latin-1 file anywhere under the search root made
    // `lines()` fail — and that error is indistinguishable from a broken
    // rg, so the whole search silently fell back to the built-in engine.
    // The differential test caught this; nothing in normal use would
    // have, beyond an unexplained loss of speed on some repos.
    let mut reader = BufReader::new(stdout);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .await
            .map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            break;
        }
        while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
            buf.pop();
        }
        let line = String::from_utf8_lossy(&buf).into_owned();
        if out.len() >= MAX_MATCHES {
            *truncated = true;
            // Dropping `child` here would be enough (kill_on_drop), but
            // the kill is explicit so it is obvious that a 2-million-hit
            // search does not keep rg running until it finishes.
            let _ = child.start_kill();
            break;
        }
        // rg prints `./a.txt:1:…` for the `.` target; the built-in prints
        // `a.txt:1:…`. Normalise to the built-in's form, which is what
        // every existing session transcript and test expects.
        out.push(line.strip_prefix("./").unwrap_or(&line).to_string());
    }

    // Exit status is deliberately not checked for success: rg exits 1 on
    // "no matches", which is a normal empty result, and 2 on a real
    // error — but stderr is /dev/null'd and a partial result is still
    // better than none, so the caller only ever sees spawn/read failures.
    let _ = child.wait().await;
    Ok(())
}

use crate::paths::is_within_agents_root;

#[allow(clippy::too_many_arguments)]
fn search_builtin(
    base: &Path,
    root: &Path,
    re: &regex::bytes::Regex,
    all: bool,
    agents_root: &Path,
    matches: &mut Vec<String>,
    truncated: &mut bool,
    files_scanned: &mut usize,
) {
    if base.is_file() {
        grep_file(root, base, re, matches, truncated, files_scanned);
    } else {
        walk(
            root,
            base,
            re,
            all,
            0,
            agents_root,
            matches,
            truncated,
            files_scanned,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn walk(
    root: &Path,
    dir: &Path,
    re: &regex::bytes::Regex,
    all: bool,
    depth: usize,
    agents_root: &Path,
    out: &mut Vec<String>,
    truncated: &mut bool,
    files_scanned: &mut usize,
) {
    if *truncated || depth > MAX_DEPTH {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for e in read.flatten() {
        if *truncated {
            return;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let full = e.path();
        // D-08: always skip the agents archive, regardless of `all`.
        if is_within_agents_root(&full, agents_root) {
            continue;
        }
        if !all {
            if name.starts_with('.') {
                continue;
            }
            if is_dir && IGNORE_DIRS.contains(&name.as_str()) {
                continue;
            }
        }
        if is_dir {
            walk(
                root,
                &full,
                re,
                all,
                depth + 1,
                agents_root,
                out,
                truncated,
                files_scanned,
            );
        } else {
            grep_file(root, &full, re, out, truncated, files_scanned);
        }
    }
}

fn grep_file(
    root: &Path,
    file: &Path,
    re: &regex::bytes::Regex,
    out: &mut Vec<String>,
    truncated: &mut bool,
    files_scanned: &mut usize,
) {
    if *truncated {
        return;
    }
    let Ok(meta) = file.metadata() else { return };
    if meta.len() > MAX_FILE_BYTES {
        return;
    }
    let Ok(bytes) = std::fs::read(file) else {
        return;
    };
    if is_binary(&bytes) {
        return;
    }
    *files_scanned += 1;
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(_) => return,
    };
    let rel = file.strip_prefix(root).unwrap_or(file);
    let rel_str = rel.to_string_lossy();
    for (i, line) in text.lines().enumerate() {
        if re.is_match(line.as_bytes()) {
            if out.len() >= MAX_MATCHES {
                *truncated = true;
                return;
            }
            out.push(format!("{}:{}:{}", rel_str, i + 1, line));
        }
    }
}

fn is_binary(bytes: &[u8]) -> bool {
    let n = bytes.len().min(4096);
    bytes[..n].contains(&0)
}

fn resolve_path_within(cwd: &Path, p: &str) -> Result<PathBuf, ToolError> {
    let candidate = if Path::new(p).is_absolute() {
        PathBuf::from(p)
    } else {
        cwd.join(p)
    };
    // v0.9.2: no cwd-escape guard on read-only tools (see tool/read.rs).
    std::fs::canonicalize(&candidate)
        .map_err(|e| ToolError::Execution(format!("cannot resolve {}: {e}", candidate.display())))
}

#[cfg(test)]
mod tests;
