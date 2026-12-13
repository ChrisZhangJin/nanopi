//! Agent definition discovery — mirrors PI's `agents.ts`.
//!
//! An *agent definition* is a markdown file with YAML frontmatter:
//!
//! ```text
//! ---
//! name: scout
//! description: Fast codebase recon
//! tools: read, grep, find, ls, bash   # comma string OR yaml array [read, grep]
//! model: some-model-id                # optional
//! ---
//! System prompt body goes here (everything after frontmatter).
//! ```
//!
//! Discovery locations mirror skills:
//! - user-level `~/.nanopi/agents/*.md` (via [`crate::paths::user_agents_dir`])
//! - project-level: nearest `.nanopi/agents/` walking up from cwd
//!
//! Frontmatter is parsed by reusing the skill loader's
//! [`crate::resources::split_frontmatter`] and
//! [`crate::resources::parse_flat_frontmatter`] — no new YAML crate.

use std::path::{Path, PathBuf};

use crate::resources::{parse_flat_frontmatter, split_frontmatter};

/// Where an agent definition was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSource {
    User,
    Project,
}

/// Which discovery locations to consult.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentScope {
    /// Only the user dir (`~/.nanopi/agents`).
    User,
    /// Only the nearest project dir (`.nanopi/agents`).
    Project,
    /// User then project; project overrides user on name collision.
    Both,
}

/// A parsed agent definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    pub name: String,
    pub description: String,
    /// Allowed tools. `None` when unspecified/empty.
    pub tools: Option<Vec<String>>,
    /// Model id override. `None` when unspecified.
    pub model: Option<String>,
    /// Everything after the frontmatter.
    pub system_prompt: String,
    pub source: AgentSource,
    pub file_path: PathBuf,
}

/// Display name of the built-in general-purpose agent.
pub const GENERAL_PURPOSE_NAME: &str = "general-purpose";

/// System prompt for the built-in general-purpose agent, modelled on
/// Claude Code's general-purpose agent: works autonomously with no
/// access to the parent's conversation, does not ask questions, and
/// always ends with a structured report.
const GENERAL_PURPOSE_PROMPT: &str = "You are a general-purpose agent dispatched to research and complete a single delegated task.\n\nYou work autonomously: you have no access to the parent conversation beyond the brief you were given, and you cannot ask the parent (or the user) clarifying questions mid-task. Make reasonable assumptions, note them in your report, and keep going.\n\nComplete the task fully rather than stopping halfway. When searching the codebase or filesystem, start broad and then narrow once you have found the relevant area. Prefer editing existing files over creating new ones unless the task clearly calls for a new file.\n\nWhen you are done, end your final message with a structured report. Steps \
are the ledger, the report is the conclusion — exactly four sections: \
(1) per-goal verdict: met or unmet, with evidence including the final \
verification's real exit code; (2) files changed; (3) deviations from \
the brief; (4) open issues. Never repeat details a step summary already \
records. Keep the report to at most 40 lines; do not write a checklist. \
Small tasks are exempt: when a task has only 1-2 steps and ran without \
deviations, you may end your last step summary with a lone line `final`, \
and that counts as the report delivered. More than one goal, any \
deviation, or an interruption still requires the full report.";

impl AgentConfig {
    /// The built-in general-purpose agent: no tool restriction, no model
    /// override (inherits the parent's model), trusted as a user-level
    /// definition since the prompt ships with nanopi itself.
    pub fn general_purpose() -> AgentConfig {
        AgentConfig {
            name: GENERAL_PURPOSE_NAME.to_string(),
            description: "General-purpose agent for researching and completing a delegated task"
                .to_string(),
            tools: None,
            model: None,
            system_prompt: GENERAL_PURPOSE_PROMPT.to_string(),
            source: AgentSource::User,
            file_path: PathBuf::new(),
        }
    }
}

/// Result of [`discover_agents`].
#[derive(Debug, Clone, Default)]
pub struct DiscoveryResult {
    pub agents: Vec<AgentConfig>,
    /// The project agents dir that was used (if any was found).
    pub project_agents_dir: Option<PathBuf>,
}

/// Walk up from `cwd` to the filesystem root looking for the nearest
/// `.nanopi/agents` directory. Returns the first one that exists.
pub fn find_nearest_project_agents_dir(cwd: &Path) -> Option<PathBuf> {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        let candidate = d.join(".nanopi").join("agents");
        if candidate.is_dir() {
            return Some(candidate);
        }
        dir = d.parent();
    }
    None
}

/// Parse a single agent `.md` file. Returns `None` if it lacks a valid
/// `name` AND `description`, or cannot be read. A malformed file never
/// panics — it is simply skipped.
fn parse_agent_file(path: &Path, source: AgentSource) -> Option<AgentConfig> {
    let content = std::fs::read_to_string(path).ok()?;
    let (fm_text, body) = split_frontmatter(&content);
    let fm = parse_flat_frontmatter(&fm_text);

    let name = fm.get("name").map(|s| s.trim()).filter(|s| !s.is_empty())?;
    let description = fm
        .get("description")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())?;

    Some(AgentConfig {
        name: name.to_string(),
        description: description.to_string(),
        tools: fm.get("tools").and_then(|s| normalize_tools(s)),
        model: fm
            .get("model")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
        system_prompt: body,
        source,
        file_path: path.to_path_buf(),
    })
}

/// Normalize a `tools` value that may be either a comma-separated string
/// or a YAML-style array (`[read, grep]`). Trims entries, drops empties.
/// Returns `None` when nothing remains.
fn normalize_tools(raw: &str) -> Option<Vec<String>> {
    let inner = raw.trim();
    // Strip surrounding `[...]` if present (yaml inline array).
    let inner = inner
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(inner);

    let tools: Vec<String> = inner
        .split(',')
        .map(|t| t.trim().trim_matches(|c| c == '"' || c == '\'').trim())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect();

    if tools.is_empty() {
        None
    } else {
        Some(tools)
    }
}

/// Load every valid `*.md` agent definition from `dir`. Missing dir →
/// empty vec. Malformed files are skipped, not fatal.
fn load_agents_from_dir(dir: &Path, source: AgentSource) -> Vec<AgentConfig> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .map(|e| e.eq_ignore_ascii_case("md"))
                    .unwrap_or(false)
        })
        .collect();
    // Deterministic order.
    paths.sort();
    for path in paths {
        if let Some(cfg) = parse_agent_file(&path, source) {
            out.push(cfg);
        }
    }
    out
}

/// Discover agent definitions for the given `scope`.
///
/// - [`AgentScope::User`] loads only `~/.nanopi/agents`.
/// - [`AgentScope::Project`] loads only the nearest `.nanopi/agents`.
/// - [`AgentScope::Both`] loads user then project; a project agent
///   overrides a user agent with the same `name`.
pub fn discover_agents(cwd: &Path, scope: AgentScope) -> DiscoveryResult {
    let want_user = matches!(scope, AgentScope::User | AgentScope::Both);
    let want_project = matches!(scope, AgentScope::Project | AgentScope::Both);

    let mut agents: Vec<AgentConfig> = Vec::new();

    if want_user {
        if let Some(dir) = crate::paths::user_agents_dir() {
            agents.extend(load_agents_from_dir(&dir, AgentSource::User));
        }
    }

    let mut project_agents_dir = None;
    if want_project {
        if let Some(dir) = find_nearest_project_agents_dir(cwd) {
            let project = load_agents_from_dir(&dir, AgentSource::Project);
            project_agents_dir = Some(dir);
            // Project overrides user on name collision.
            for cfg in project {
                if let Some(existing) = agents.iter_mut().find(|a| a.name == cfg.name) {
                    *existing = cfg;
                } else {
                    agents.push(cfg);
                }
            }
        }
    }

    DiscoveryResult {
        agents,
        project_agents_dir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> crate::ScratchPath {
        crate::ScratchPath::dir("nanopi-agents-")
    }

    fn write_agent(dir: &Path, file: &str, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn parses_valid_agent() {
        let dir = tmp();
        let p = write_agent(
            &dir,
            "scout.md",
            "---\nname: scout\ndescription: Fast recon\ntools: read, grep\nmodel: m1\n---\nYou are scout.\n",
        );
        let cfg = parse_agent_file(&p, AgentSource::User).unwrap();
        assert_eq!(cfg.name, "scout");
        assert_eq!(cfg.description, "Fast recon");
        assert_eq!(cfg.tools, Some(vec!["read".into(), "grep".into()]));
        assert_eq!(cfg.model, Some("m1".into()));
        assert_eq!(cfg.system_prompt, "You are scout.");
        assert_eq!(cfg.source, AgentSource::User);
    }

    #[test]
    fn tools_string_vs_array() {
        let s = normalize_tools("read, grep, find").unwrap();
        assert_eq!(s, vec!["read", "grep", "find"]);
        let a = normalize_tools("[read, grep]").unwrap();
        assert_eq!(a, vec!["read", "grep"]);
        // quotes + empties dropped
        let q = normalize_tools("[\"read\", '', grep, ]").unwrap();
        assert_eq!(q, vec!["read", "grep"]);
        assert_eq!(normalize_tools("   "), None);
    }

    #[test]
    fn missing_name_or_description_skipped() {
        let dir = tmp();
        let no_name = write_agent(&dir, "a.md", "---\ndescription: x\n---\nbody\n");
        assert!(parse_agent_file(&no_name, AgentSource::User).is_none());
        let no_desc = write_agent(&dir, "b.md", "---\nname: a\n---\nbody\n");
        assert!(parse_agent_file(&no_desc, AgentSource::User).is_none());
    }

    #[test]
    fn malformed_file_does_not_abort_discovery() {
        let dir = tmp();
        // one good, one malformed (no frontmatter at all)
        write_agent(
            &dir,
            "good.md",
            "---\nname: good\ndescription: ok\n---\nbody\n",
        );
        write_agent(&dir, "bad.md", "not frontmatter, just text\n");
        let agents = load_agents_from_dir(&dir, AgentSource::Project);
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].name, "good");
    }

    #[test]
    fn general_purpose_is_well_formed() {
        let cfg = AgentConfig::general_purpose();
        assert_eq!(cfg.name, GENERAL_PURPOSE_NAME);
        assert_eq!(cfg.name, "general-purpose");
        assert_eq!(cfg.tools, None);
        assert_eq!(cfg.model, None);
        assert_eq!(cfg.source, AgentSource::User);
        assert!(!cfg.system_prompt.is_empty());
        assert!(cfg.system_prompt.to_lowercase().contains("autonomously"));
        // Slimmed report contract: four sections, no restating of step
        // details, 40-line cap, no checklist, `final` marker exemption.
        assert!(cfg
            .system_prompt
            .contains("exactly four sections"));
        assert!(cfg
            .system_prompt
            .contains("final verification's real exit code"));
        assert!(cfg
            .system_prompt
            .contains("files changed"));
        assert!(cfg
            .system_prompt
            .contains("deviations from the brief"));
        assert!(cfg
            .system_prompt
            .contains("open issues"));
        assert!(cfg
            .system_prompt
            .contains("Never repeat details a step summary already records"));
        assert!(cfg
            .system_prompt
            .contains("at most 40 lines"));
        assert!(cfg
            .system_prompt
            .contains("do not write a checklist"));
        assert!(cfg
            .system_prompt
            .contains("a lone line `final`"));
        assert!(cfg
            .system_prompt
            .contains("counts as the report delivered"));
        assert!(cfg
            .system_prompt
            .contains("an interruption still requires the full report"));
    }

    #[test]
    fn project_overrides_user_in_both_scope() {
        let root = tmp();
        // Isolated NANOPI_HOME under the shared test lock (restored on drop).
        let scratch_home = crate::TempNanopiHome::new();
        let home = scratch_home.path().to_owned();
        let user_dir = home.join("agents");
        write_agent(
            &user_dir,
            "scout.md",
            "---\nname: scout\ndescription: user version\n---\nuser body\n",
        );
        write_agent(
            &user_dir,
            "solo.md",
            "---\nname: solo\ndescription: only user\n---\nb\n",
        );

        let cwd = root.join("proj");
        let proj_dir = cwd.join(".nanopi").join("agents");
        write_agent(
            &proj_dir,
            "scout.md",
            "---\nname: scout\ndescription: project version\n---\nproject body\n",
        );

        let result = discover_agents(&cwd, AgentScope::Both);
        drop(scratch_home);

        let scout = result
            .agents
            .iter()
            .find(|a| a.name == "scout")
            .expect("scout present");
        assert_eq!(scout.description, "project version");
        assert_eq!(scout.source, AgentSource::Project);
        // user-only agent survives
        assert!(result.agents.iter().any(|a| a.name == "solo"));
        assert_eq!(result.project_agents_dir, Some(proj_dir));
    }
}
