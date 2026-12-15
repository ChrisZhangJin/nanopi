//! Skills + prompt templates loader.
//!
//! v0.9: PI-parity skill loader. Mirrors
//! `pi/packages/coding-agent/src/core/skills.ts`:
//! - directory containing `SKILL.md` → skill root, no further recursion
//! - otherwise root-level `*.md` are picked up (only at top level)
//! - subdirectories are recursed looking for `SKILL.md`
//! - name/description validated per Agent Skills spec (warnings, not errors,
//!   except missing description which drops the skill)
//! - collisions keep the first-loaded, warn on the loser
//! - symlinks followed; dedup by canonical path
//!
//! `.gitignore`/`.ignore`/`.fdignore` awareness is intentionally NOT
//! carried over — the `ignore` crate would balloon the musl binary
//! for a rarely-exercised code path. Track as v0.10 candidate.
//!
//! Prompt-template loading is unchanged from v0.5 (not in v0.9 scope).
//!
//! v0.9.2: frontmatter is parsed by a hand-rolled line reader, not
//! `serde_yaml`. Agent Skills fields are all flat scalars, and strict
//! YAML rejects the very common `description: something: with colons`
//! pattern that PI / Claude Code accept in the wild. See
//! [`parse_flat_frontmatter`] for the exact grammar.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Where the skill was discovered — used for autocomplete labels and
/// diagnostic messages. Cli beats Project beats User in collisions
/// only if that order is what the caller passes to `load_skills` (the
/// helper preserves insertion order and warns on later duplicates).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillSource {
    User,
    Project,
    Cli,
}

impl SkillSource {
    pub fn label(&self) -> &'static str {
        match self {
            SkillSource::User => "user",
            SkillSource::Project => "project",
            SkillSource::Cli => "cli",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Absolute path to the SKILL.md (or flat `.md`) file.
    pub file_path: PathBuf,
    /// Directory containing `file_path`. Relative paths in the SKILL.md
    /// body resolve against this.
    pub base_dir: PathBuf,
    pub source: SkillSource,
    /// When true, the skill is hidden from the system prompt. It can
    /// still be invoked explicitly via `/skill:name`.
    pub disable_model_invocation: bool,
    /// `when-files:` front-matter field: plain file names. Empty means
    /// unconditional. Non-empty: the skill only applies when one of
    /// these files exists in the cwd or an ancestor up to the git root
    /// (see [`when_files_match`]).
    #[serde(default)]
    pub when_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticLevel {
    Warning,
    Collision,
}

#[derive(Debug, Clone)]
pub struct SkillDiagnostic {
    pub level: DiagnosticLevel,
    pub message: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct LoadSkillsResult {
    pub skills: Vec<Skill>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

// -- skills --

const MAX_NAME_LENGTH: usize = 64;
const MAX_DESCRIPTION_LENGTH: usize = 1024;

/// Load skills from a single directory. Missing dir → empty result.
///
/// Recursively walks per PI's rules (SKILL.md root stops recursion;
/// flat `.md` accepted only at the top level; skip dotdirs and
/// `node_modules`; follow symlinks).
pub fn load_skills_from_dir(dir: &Path, source: SkillSource) -> LoadSkillsResult {
    load_from_dir_inner(dir, source, true)
}

fn load_from_dir_inner(
    dir: &Path,
    source: SkillSource,
    include_root_files: bool,
) -> LoadSkillsResult {
    let mut out = LoadSkillsResult::default();
    if !dir.exists() {
        return out;
    }

    let entries: Vec<_> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.flatten().collect(),
        Err(_) => return out,
    };

    // First pass: if this dir has SKILL.md, load it and stop.
    for entry in &entries {
        let name = entry.file_name();
        if name != "SKILL.md" {
            continue;
        }
        let full = entry.path();
        let meta = match std::fs::metadata(&full) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_file() {
            continue;
        }
        parse_and_push(&full, source, &mut out);
        return out;
    }

    // Second pass: recurse into subdirs; also accept root-level .md
    // files if the caller allowed it (top-level scan only).
    for entry in &entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') || name_str == "node_modules" {
            continue;
        }
        let full = entry.path();
        let meta = match std::fs::metadata(&full) {
            Ok(m) => m,
            Err(_) => continue, // broken symlink or perms issue
        };
        if meta.is_dir() {
            let sub = load_from_dir_inner(&full, source, false);
            out.skills.extend(sub.skills);
            out.diagnostics.extend(sub.diagnostics);
            continue;
        }
        if !meta.is_file() || !include_root_files {
            continue;
        }
        if full.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        parse_and_push(&full, source, &mut out);
    }

    out
}

fn parse_and_push(path: &Path, source: SkillSource, out: &mut LoadSkillsResult) {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            out.diagnostics.push(SkillDiagnostic {
                level: DiagnosticLevel::Warning,
                message: format!("failed to read skill file: {e}"),
                path: path.to_path_buf(),
            });
            return;
        }
    };
    let (fm_text, _) = split_frontmatter(&content);
    let fm = parse_flat_frontmatter(&fm_text);

    let base_dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    // description is hard-required
    let description = match fm.get("description") {
        Some(d) if !d.trim().is_empty() => d.clone(),
        _ => {
            out.diagnostics.push(SkillDiagnostic {
                level: DiagnosticLevel::Warning,
                message: "description is required".into(),
                path: path.to_path_buf(),
            });
            return;
        }
    };
    if description.chars().count() > MAX_DESCRIPTION_LENGTH {
        out.diagnostics.push(SkillDiagnostic {
            level: DiagnosticLevel::Warning,
            message: format!(
                "description exceeds {MAX_DESCRIPTION_LENGTH} characters ({})",
                description.chars().count()
            ),
            path: path.to_path_buf(),
        });
    }

    // name falls back to parent dir name (matches PI behavior)
    let parent_dir_name = base_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let name = fm
        .get("name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(parent_dir_name);

    for msg in validate_name(&name) {
        out.diagnostics.push(SkillDiagnostic {
            level: DiagnosticLevel::Warning,
            message: msg,
            path: path.to_path_buf(),
        });
    }

    let disable_model_invocation = fm
        .get("disable-model-invocation")
        .map(|v| v == "true")
        .unwrap_or(false);

    let when_files = fm
        .get("when-files")
        .or_else(|| fm.get("when_files"))
        .map(|v| parse_when_files(v))
        .unwrap_or_default();

    out.skills.push(Skill {
        name,
        description,
        file_path: path.to_path_buf(),
        base_dir,
        source,
        disable_model_invocation,
        when_files,
    });
}

/// Parse a `when-files` value: comma-separated plain file names, with
/// optional surrounding `[...]` and per-item quotes. Empty → empty vec.
pub(crate) fn parse_when_files(raw: &str) -> Vec<String> {
    let t = raw.trim();
    let t = t
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(t);
    t.split(',')
        .map(|item| strip_wrap_quotes(item.trim()).trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

/// For a conditional skill, the first `when_files` entry found in `cwd`
/// or an ancestor, stopping after the first directory that contains
/// `.git` (the repo root). Without a git root only `cwd` itself is
/// checked. `None` for an unconditional skill or no match.
pub fn when_files_match(cwd: &Path, skill: &Skill) -> Option<String> {
    if skill.when_files.is_empty() {
        return None;
    }
    let has_git_root = cwd.ancestors().any(|d| d.join(".git").exists());
    for dir in cwd.ancestors() {
        for f in &skill.when_files {
            if dir.join(f).exists() {
                return Some(f.clone());
            }
        }
        if !has_git_root || dir.join(".git").exists() {
            break;
        }
    }
    None
}

/// Drop conditional skills whose `when_files` do not match `cwd`.
/// Unconditional skills are always kept.
pub fn filter_by_project(skills: &[Skill], cwd: &Path) -> Vec<Skill> {
    skills
        .iter()
        .filter(|s| s.when_files.is_empty() || when_files_match(cwd, s).is_some())
        .cloned()
        .collect()
}

/// Line-based frontmatter reader: extracts flat `key: value` pairs and
/// returns them as a map. Deliberately more permissive than strict YAML
/// so an unquoted `description: Foo: bar` yields `Foo: bar` (splits on
/// the FIRST `:` per line). Mirrors what PI / Claude Code effectively
/// accept from the wild-caught SKILL.md files on their skill hubs,
/// where descriptions with `:` are common and rarely quoted.
///
/// Supports:
/// - blank lines and `#` comments (skipped)
/// - `key: value` where value runs to end-of-line
/// - surrounding single or double quotes on the value (stripped)
///
/// Not supported (returns pair verbatim / doesn't parse):
/// - block scalars (`|`, `>`), sequences, nested maps.
/// The Agent Skills spec fields (`name`, `description`,
/// `disable-model-invocation`) are all flat scalars, so this covers
/// every real-world SKILL.md we care about.
pub(crate) fn parse_flat_frontmatter(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(colon) = line.find(':') else {
            continue;
        };
        let key = line[..colon].trim();
        if key.is_empty() {
            continue;
        }
        let raw = line[colon + 1..].trim();
        let value = strip_wrap_quotes(raw);
        out.insert(key.to_string(), value.to_string());
    }
    out
}

fn strip_wrap_quotes(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn validate_name(name: &str) -> Vec<String> {
    let mut errs = Vec::new();
    if name.is_empty() {
        errs.push("name is required".into());
        return errs;
    }
    let len = name.chars().count();
    if len > MAX_NAME_LENGTH {
        errs.push(format!("name exceeds {MAX_NAME_LENGTH} characters ({len})"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        errs.push(
            "name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)".into(),
        );
    }
    if name.starts_with('-') || name.ends_with('-') {
        errs.push("name must not start or end with a hyphen".into());
    }
    if name.contains("--") {
        errs.push("name must not contain consecutive hyphens".into());
    }
    errs
}

/// Options passed to [`load_skills`].
#[derive(Debug, Default)]
pub struct LoadSkillsOptions {
    /// User-scope dir (e.g. `~/.nanopi/skills`). None → skipped.
    pub user_dir: Option<PathBuf>,
    /// Project-scope dir (e.g. `<cwd>/.nanopi/skills`). Callers should
    /// pass `None` when the project is distrusted.
    pub project_dir: Option<PathBuf>,
    /// Explicit `--skill <path>` entries (files or directories).
    /// Additive: still loaded even when discovery is otherwise disabled.
    pub cli_paths: Vec<PathBuf>,
    /// If true, skip user + project discovery. `cli_paths` still load.
    pub no_discovery: bool,
    /// Names to explicitly hide from load results (e.g. from config).
    pub disabled: Vec<String>,
}

/// Load skills from all configured locations. Order: user → project →
/// cli. Collisions keep the first-loaded; the loser gets a warning.
pub fn load_skills(opts: LoadSkillsOptions) -> LoadSkillsResult {
    let mut acc = LoadSkillsResult::default();
    let mut seen_names: HashMap<String, PathBuf> = HashMap::new();
    let mut seen_real_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    let disabled: std::collections::HashSet<String> = opts.disabled.into_iter().collect();

    if !opts.no_discovery {
        if let Some(dir) = &opts.user_dir {
            merge_batch(
                &mut acc,
                &mut seen_names,
                &mut seen_real_paths,
                &disabled,
                load_skills_from_dir(dir, SkillSource::User),
            );
        }
        if let Some(dir) = &opts.project_dir {
            merge_batch(
                &mut acc,
                &mut seen_names,
                &mut seen_real_paths,
                &disabled,
                load_skills_from_dir(dir, SkillSource::Project),
            );
        }
    }

    for raw in opts.cli_paths {
        if !raw.exists() {
            acc.diagnostics.push(SkillDiagnostic {
                level: DiagnosticLevel::Warning,
                message: "skill path does not exist".into(),
                path: raw.clone(),
            });
            continue;
        }
        let md = match std::fs::metadata(&raw) {
            Ok(m) => m,
            Err(e) => {
                acc.diagnostics.push(SkillDiagnostic {
                    level: DiagnosticLevel::Warning,
                    message: format!("failed to stat skill path: {e}"),
                    path: raw.clone(),
                });
                continue;
            }
        };
        if md.is_dir() {
            merge_batch(
                &mut acc,
                &mut seen_names,
                &mut seen_real_paths,
                &disabled,
                load_skills_from_dir(&raw, SkillSource::Cli),
            );
        } else if md.is_file() && raw.extension().and_then(|s| s.to_str()) == Some("md") {
            let mut one = LoadSkillsResult::default();
            parse_and_push(&raw, SkillSource::Cli, &mut one);
            merge_batch(
                &mut acc,
                &mut seen_names,
                &mut seen_real_paths,
                &disabled,
                one,
            );
        } else {
            acc.diagnostics.push(SkillDiagnostic {
                level: DiagnosticLevel::Warning,
                message: "skill path is not a markdown file".into(),
                path: raw,
            });
        }
    }

    acc
}

fn merge_batch(
    acc: &mut LoadSkillsResult,
    seen_names: &mut HashMap<String, PathBuf>,
    seen_real_paths: &mut std::collections::HashSet<PathBuf>,
    disabled: &std::collections::HashSet<String>,
    batch: LoadSkillsResult,
) {
    acc.diagnostics.extend(batch.diagnostics);
    for skill in batch.skills {
        if disabled.contains(&skill.name) {
            continue;
        }
        let real =
            std::fs::canonicalize(&skill.file_path).unwrap_or_else(|_| skill.file_path.clone());
        if !seen_real_paths.insert(real) {
            continue;
        }
        if let Some(existing) = seen_names.get(&skill.name) {
            acc.diagnostics.push(SkillDiagnostic {
                level: DiagnosticLevel::Collision,
                message: format!(
                    "skill name \"{}\" already loaded from {}",
                    skill.name,
                    existing.display()
                ),
                path: skill.file_path.clone(),
            });
            continue;
        }
        seen_names.insert(skill.name.clone(), skill.file_path.clone());
        acc.skills.push(skill);
    }
}

// -- system-prompt injection --

/// Format all visible skills as an `<available_skills>` block to
/// inject into the system prompt. Skills with
/// `disable_model_invocation = true` are hidden.
///
/// Equivalent to [`format_skills_for_prompt_mode`] with `delegating =
/// false` — i.e. for an agent that loads skill files itself.
pub fn format_skills_for_prompt(skills: &[Skill]) -> String {
    format_skills_for_prompt_mode(skills, false)
}

/// As [`format_skills_for_prompt`], but `delegating = true` swaps the
/// how-to-use line for an orchestrator, which has no `read` tool and
/// must name the skill in a dispatched agent's brief instead.
///
/// The catalogue itself is identical either way: an orchestrator that
/// cannot see which skills exist cannot route work to them, which was
/// the regression when the orchestrator tool set lost `read` and this
/// block was gated on that tool's presence.
pub fn format_skills_for_prompt_mode(skills: &[Skill], delegating: bool) -> String {
    let visible: Vec<&Skill> = skills
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .collect();
    if visible.is_empty() {
        return String::new();
    }
    let how_to_use = if delegating {
        "When a task matches a skill's description, name that skill and its \
         <location> in the brief you give the agent, and tell the agent to read \
         it first. You have no read tool yourself.\n"
    } else {
        "Use the read tool to load a skill's file when the task matches its description.\n\
         When a skill file references a relative path, resolve it against the skill directory \
         (parent of SKILL.md / dirname of the path) and use that absolute path in tool commands.\n"
    };
    let mut out = format!(
        "\n\nThe following skills provide specialized instructions for specific tasks.\n\
         {how_to_use}\n<available_skills>\n"
    );
    for s in visible {
        out.push_str("  <skill>\n");
        out.push_str(&format!("    <name>{}</name>\n", xml_escape(&s.name)));
        out.push_str(&format!(
            "    <description>{}</description>\n",
            xml_escape(&s.description)
        ));
        out.push_str(&format!(
            "    <location>{}</location>\n",
            xml_escape(&s.file_path.display().to_string())
        ));
        out.push_str("  </skill>\n");
    }
    out.push_str("</available_skills>");
    out
}

/// Upper bound on an injected skill body, in bytes.
pub const MAX_INJECTED_SKILL_BYTES: usize = 8 * 1024;

/// Marker that an injected skill leaves in the system prompt; used to
/// detect "already loaded" when the user types `/skill:<name>`.
pub fn injected_skill_marker(name: &str) -> String {
    format!("<skill_instructions name=\"{}\"", xml_escape(name))
}

/// The prompt's skills section, aware of `when-files`.
///
/// Unconditional skills are formatted exactly as by
/// [`format_skills_for_prompt_mode`] (byte-identical when no skill is
/// conditional). Conditional skills that do not match `cwd` are
/// dropped. Matched ones: a delegating agent gets them listed with a
/// `[matched: F] ` description prefix; any other agent gets the body
/// injected as `<skill_instructions>` after the list, and the skill is
/// left out of the list so it is not loaded a second time.
pub fn format_skills_for_prompt_cwd(skills: &[Skill], delegating: bool, cwd: &Path) -> String {
    let mut listed: Vec<Skill> = Vec::with_capacity(skills.len());
    let mut injected: Vec<(&Skill, String)> = Vec::new();
    for s in skills {
        if s.when_files.is_empty() {
            listed.push(s.clone());
            continue;
        }
        let Some(hit) = when_files_match(cwd, s) else {
            continue;
        };
        if s.disable_model_invocation {
            continue;
        }
        if delegating {
            let mut s = s.clone();
            s.description = format!("[matched: {hit}] {}", s.description);
            listed.push(s);
        } else {
            injected.push((s, hit));
        }
    }
    let mut out = format_skills_for_prompt_mode(&listed, delegating);
    for (s, hit) in injected {
        out.push_str(&format_injected_skill(s, &hit));
    }
    out
}

fn format_injected_skill(s: &Skill, hit: &str) -> String {
    let raw = std::fs::read_to_string(&s.file_path).unwrap_or_default();
    let (_, body) = split_frontmatter(&raw);
    let mut body = body.trim().to_string();
    if body.len() > MAX_INJECTED_SKILL_BYTES {
        let mut cut = MAX_INJECTED_SKILL_BYTES;
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
        body.push_str(&format!(
            "\n[truncated at 8 KB; full file: {}]",
            s.file_path.display()
        ));
    }
    format!(
        "\n\n{} reason=\"{} found\">\n\
         This skill is already loaded; do not read its file again.\n\
         References are relative to {}.\n\n\
         {}\n\
         </skill_instructions>",
        injected_skill_marker(&s.name),
        xml_escape(hit),
        s.base_dir.display(),
        body,
    )
}

pub(crate) fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

// -- slash-command expansion --

/// Result of expanding `/skill:name [args]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedSkill {
    pub name: String,
    pub location: PathBuf,
    pub base_dir: PathBuf,
    /// SKILL.md body with frontmatter stripped, trimmed.
    pub body: String,
    /// Extra user text following the command, if any.
    pub user_args: Option<String>,
    /// The full string that should replace the raw `/skill:` input in
    /// the outgoing user message.
    pub expanded_text: String,
}

/// If `text` starts with `/skill:name`, look up `name` in `skills` and
/// return the expansion. Returns `None` for non-skill input or when
/// the named skill is unknown (caller passes the original text
/// through in the second case, matching PI's behavior).
pub fn expand_skill_command(text: &str, skills: &[Skill]) -> Option<ExpandedSkill> {
    expand_skill_command_in(text, skills, None)
}

/// As [`expand_skill_command`], but when `system` (the agent's system
/// prompt) already carries the skill's injected body, the expansion is
/// a short notice instead of the body, so it is not injected twice.
pub fn expand_skill_command_in(
    text: &str,
    skills: &[Skill],
    system: Option<&str>,
) -> Option<ExpandedSkill> {
    let rest = text.strip_prefix("/skill:")?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(i) => (&rest[..i], rest[i..].trim().to_string()),
        None => (rest, String::new()),
    };
    let skill = skills.iter().find(|s| s.name == name)?;

    if system.is_some_and(|p| p.contains(&injected_skill_marker(&skill.name))) {
        let body = format!(
            "Skill \"{}\" is already loaded in the system prompt; follow those instructions.",
            skill.name
        );
        let expanded = if args.is_empty() {
            body.clone()
        } else {
            format!("{body}\n\n{args}")
        };
        return Some(ExpandedSkill {
            name: skill.name.clone(),
            location: skill.file_path.clone(),
            base_dir: skill.base_dir.clone(),
            body,
            user_args: (!args.is_empty()).then_some(args),
            expanded_text: expanded,
        });
    }

    let raw = std::fs::read_to_string(&skill.file_path).ok()?;
    let (_, body) = split_frontmatter(&raw);
    let body = body.trim().to_string();

    let block = format!(
        "<skill name=\"{}\" location=\"{}\">\n\
         References are relative to {}.\n\n\
         {}\n\
         </skill>",
        skill.name,
        skill.file_path.display(),
        skill.base_dir.display(),
        body,
    );
    let expanded = if args.is_empty() {
        block.clone()
    } else {
        format!("{block}\n\n{args}")
    };

    Some(ExpandedSkill {
        name: skill.name.clone(),
        location: skill.file_path.clone(),
        base_dir: skill.base_dir.clone(),
        body,
        user_args: (!args.is_empty()).then_some(args),
        expanded_text: expanded,
    })
}

/// Strip YAML frontmatter delimited by `---` lines. Returns
/// `(frontmatter_text, body_text)`. If no frontmatter, first tuple
/// element is empty and body is the full input.
pub(crate) fn split_frontmatter(content: &str) -> (String, String) {
    let mut lines = content.lines();
    if lines.next() != Some("---") {
        return (String::new(), content.to_string());
    }
    let mut fm = String::new();
    let mut body_start = None;
    for (i, line) in content.lines().enumerate().skip(1) {
        if line == "---" {
            body_start = Some(i + 1);
            break;
        }
        fm.push_str(line);
        fm.push('\n');
    }
    let body = match body_start {
        Some(start) => content.lines().skip(start).collect::<Vec<_>>().join("\n"),
        None => String::new(),
    };
    (fm, body)
}

#[cfg(test)]
mod tests;
