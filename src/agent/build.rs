//! Agent factory — the single choke-point for constructing an Agent
//! with skills loaded and injected into the system prompt.
//!
//! Modeled after PI's `DefaultResourceLoader` +
//! `buildSystemPrompt(skills: providedSkills)`
//! (`pi/packages/coding-agent/src/core/resource-loader.ts` and
//! `.../core/system-prompt.ts`). PI's rule is: skills are appended to
//! the system prompt via `formatSkillsForPrompt` only when the `read`
//! tool is available — otherwise the model has no way to load their
//! full content on demand.
//!
//! nanopi widens that rule by one case: an orchestrator has no `read`
//! but does have `agent`, and can route a skill to a dispatched agent
//! that will read it. So the catalogue is injected when EITHER tool is
//! present, with the how-to-use line adapted — see
//! `resources::format_skills_for_prompt_mode`.

use std::path::{Path, PathBuf};

use crate::agent::context::Context;
use crate::agent::loop_::{Agent, HooksConfig, Provider};
use crate::agent::permission::PermissionGate;
use crate::agent::prompt_override::PromptOverrides;
use crate::event::Usage;
use crate::resources::{load_skills, LoadSkillsOptions, LoadSkillsResult, Skill, SkillDiagnostic};
use crate::tool::ToolRegistry;

/// Where skills should be loaded from for a given run. Callers derive
/// this from CLI flags + trust decision and hand it to the factory.
#[derive(Debug, Clone, Default)]
pub struct SkillLoadPolicy {
    pub user_dir: Option<PathBuf>,
    pub project_dir: Option<PathBuf>,
    pub cli_paths: Vec<PathBuf>,
    pub no_discovery: bool,
    pub disabled: Vec<String>,
}

impl SkillLoadPolicy {
    /// Derive the policy from CLI args + trust status.
    /// - `project_trusted` false → project skills skipped.
    /// - `no_skills` true → user+project discovery skipped; `--skill` still
    ///   loads (matches PI `--no-skills` semantics).
    pub fn from_cli(
        cwd: &Path,
        cli_paths: Vec<PathBuf>,
        no_skills: bool,
        project_trusted: bool,
        disabled: Vec<String>,
    ) -> Self {
        Self {
            user_dir: crate::paths::user_skills_dir(),
            project_dir: if project_trusted {
                Some(crate::paths::project_skills_dir(cwd))
            } else {
                None
            },
            cli_paths,
            no_discovery: no_skills,
            disabled,
        }
    }

    pub fn into_options(self) -> LoadSkillsOptions {
        LoadSkillsOptions {
            user_dir: self.user_dir,
            project_dir: self.project_dir,
            cli_paths: self.cli_paths,
            no_discovery: self.no_discovery,
            disabled: self.disabled,
        }
    }
}

/// All the pieces the factory needs. Grouped to keep call sites tidy.
pub struct AgentBuildInputs {
    pub cwd: PathBuf,
    pub registry: ToolRegistry,
    pub provider: Box<dyn Provider>,
    pub session_path: PathBuf,
    pub session_id: String,
    pub permission: PermissionGate,
    pub hooks: HooksConfig,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub skill_load: SkillLoadPolicy,
    /// CLI `--no-context-files` — skip AGENTS.md / CLAUDE.md discovery.
    pub no_context_files: bool,
    /// `--system-prompt` / `--append-system-prompt` policy.
    pub prompt_overrides: PromptOverrides,
    /// v0.11.0: optional injected follow-up message from a prior
    /// turn's follow-up queue. None in `build_fresh`; set
    /// for `hydrate_resumed` when the previous turn queued one.
    pub initial_follow_up: Option<String>,
    /// v0.11.0: tool execution mode (parallel or sequential).
    pub tool_exec_mode: crate::config::ToolExecMode,
    /// v0.12: per-tool `executionMode` overrides from
    /// `[tool_exec_overrides]`, already validated against the registry
    /// by `config::load_config`.
    pub tool_exec_overrides: std::collections::BTreeMap<String, crate::tool::ExecutionMode>,
    /// v0.11.0: `[[extensions]]` from config.toml. Each entry points at
    /// a `.wasm` component (or a directory of them) whose exported
    /// tools get registered alongside the built-ins. Ignored entirely
    /// unless the binary was built with `--features wasm`.
    pub extensions: Vec<crate::config::ExtensionConfig>,
}

/// Load `[[extensions]]` into the registry, returning the slash
/// commands the plugins may register. Failures are reported on stderr
/// and skipped — a broken plugin must not stop nanopi from starting
/// with the rest of its tools.
///
/// Compiled out entirely without the `wasm` feature, so the default
/// build carries neither wasmtime nor this code path.
#[cfg(feature = "wasm")]
fn load_extensions(
    registry: &mut ToolRegistry,
    extensions: &[crate::config::ExtensionConfig],
    cwd: &std::path::Path,
) -> (
    Vec<crate::command::PluginCommand>,
    crate::subscriber::EventSubscribers,
    Vec<crate::plugin_grants::PluginGrants>,
) {
    if extensions.is_empty() {
        return (Vec::new(), Default::default(), Vec::new());
    }
    use crate::render::notice::Notice;
    use crate::tool::ToolSource;

    let summary = crate::wasm::PluginHost::new().load_all(extensions, cwd);
    // `load_all` collected its own notices; everything below appends to
    // the same list so the user gets ONE block per startup rather than
    // a warning block followed by loose lines.
    let mut notices = summary.notices;
    // Moved out before `summary.tools` is consumed below.
    let grants = summary.grants;

    for (path, err) in &summary.errors {
        notices.push(Notice::error(
            path.display().to_string(),
            format!("failed to load: {err}"),
        ));
    }

    // Group the per-tool lines by the plugin that supplied them:
    // `registered extension tool "greet"` three times over says less
    // than one `tools: events_seen, busy, greet` line, and buries any
    // warning above it.
    let mut registered: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for tool in summary.tools {
        let name = tool.spec().name.clone();
        let subject = match tool.source() {
            ToolSource::Plugin { path, .. } => path,
            // Unreachable — these all came from `load_all`, so nothing
            // built-in or MCP-sourced can arrive here — but one that did
            // should still be reported, not dropped.
            ToolSource::Mcp { .. } | ToolSource::Builtin => String::new(),
        };
        if let Err(collision) = registry.register_external(tool) {
            notices.push(Notice::warn(
                subject,
                format!(
                    "extension tool {collision:?} collides with an existing \
                     tool — skipping it (rename it in the plugin)"
                ),
            ));
        } else {
            registered.entry(subject).or_default().push(name);
        }
    }
    for (subject, mut names) in registered {
        names.sort();
        notices.push(Notice::info(
            subject,
            format!("tools: {}", names.join(", ")),
        ));
    }

    // Commands are judged as a set, not one at a time: a name claimed
    // by two plugins must register for neither, which is not decidable
    // while looking at one plugin.
    let resolved = crate::command::resolve_commands(summary.commands);
    print_command_diagnostics(&resolved.diagnostics);
    let mut by_plugin: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for cmd in &resolved.commands {
        by_plugin
            .entry(cmd.plugin_name.to_string())
            .or_default()
            .push(format!("/{}", cmd.spec.name));
    }
    for (plugin, mut cmds) in by_plugin {
        cmds.sort();
        notices.push(Notice::info(
            plugin,
            format!("commands: {}", cmds.join(", ")),
        ));
    }

    crate::render::notice::emit("Extensions", &notices);
    let event_subscribers =
        crate::subscriber::EventSubscribers::from_subscribers(summary.subscribers);
    (resolved.commands, event_subscribers, grants)
}

/// No-op stand-in for builds without the `wasm` feature. Warns once if
/// the user configured extensions anyway, so a silently-ignored
/// `[[extensions]]` block doesn't read as a nanopi bug.
#[cfg(not(feature = "wasm"))]
fn load_extensions(
    _registry: &mut ToolRegistry,
    extensions: &[crate::config::ExtensionConfig],
    _cwd: &std::path::Path,
) -> (
    Vec<crate::command::PluginCommand>,
    crate::subscriber::EventSubscribers,
    Vec<crate::plugin_grants::PluginGrants>,
) {
    if !extensions.is_empty() {
        crate::note!(
            "nanopi: {} [[extensions]] entries ignored — this build has no \
             WASM support (rebuild with `--features wasm`)",
            extensions.len()
        );
    }
    (Vec::new(), Default::default(), Vec::new())
}

/// What one `/reload` did to `[[extensions]]`.
///
/// Unconditionally compiled, like `plugin_grants` and `subscriber` and
/// for the same reason: `mode::tui` is on the reading side of this seam,
/// so the `/reload` handler stays free of `#[cfg(feature = "wasm")]`.
/// Without the feature `supported` is false, every list is empty, and
/// [`Self::line`] says so.
///
/// The notes are carried rather than printed. Loading normally reports
/// through `render::notice` to stderr, which is correct at startup and
/// wrong here — the TUI owns the screen by the time `/reload` runs, and
/// a stderr write lands on top of it. The handler renders these into
/// scrollback instead.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExtensionReloadReport {
    /// Plugins that loaded fresh. These are the ones now live.
    pub replaced: Vec<String>,
    /// Plugins whose reload FAILED, with the reason. Their previously
    /// loaded instance is still live — see `Agent::reload_extensions`.
    pub failed: Vec<(String, String)>,
    /// Plugins that vanished from `[[extensions]]` and are now gone:
    /// unregistered, and their bridge retired so an in-flight call
    /// refuses instead of running.
    pub retired: Vec<String>,
    /// Plugin tools registered after the reload.
    pub tools: usize,
    /// Plugin slash commands registered after the reload.
    pub commands: usize,
    /// Plugins whose context contribution was dropped, because they are
    /// gone or no longer hold `allow_context`.
    pub dropped_contributions: Vec<String>,
    /// Warnings and errors worth putting in scrollback, already
    /// rendered as single lines.
    pub notes: Vec<String>,
    /// False in a build without the `wasm` feature.
    pub supported: bool,
}

impl ExtensionReloadReport {
    /// The `/reload` report line's extensions clause.
    ///
    /// Never "extensions reloaded" on its own: the whole reason
    /// `[[extensions]]` was skipped for two releases and SAID so is
    /// that a reload claiming more than it did is worse than one that
    /// admits a gap. So a failure is named in the line itself rather
    /// than left to the notes below it.
    pub fn line(&self) -> String {
        if !self.supported {
            return "extensions unchanged (this build has no WASM support)".to_string();
        }
        if self.replaced.is_empty()
            && self.failed.is_empty()
            && self.retired.is_empty()
            && self.tools == 0
        {
            return "no extensions configured".to_string();
        }
        let mut parts = vec![format!(
            "{} extension(s) reloaded ({} tool(s), {} command(s))",
            self.replaced.len(),
            self.tools,
            self.commands
        )];
        if !self.retired.is_empty() {
            parts.push(format!("{} removed", self.retired.len()));
        }
        if !self.failed.is_empty() {
            parts.push(format!(
                "{} FAILED, previous instance kept: {}",
                self.failed.len(),
                self.failed
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !self.dropped_contributions.is_empty() {
            parts.push(format!(
                "dropped context contribution from {}",
                self.dropped_contributions.join(", ")
            ));
        }
        parts.join(" · ")
    }
}

/// Print command-registry diagnostics to stderr. Kept out of
/// `resolve_commands` so tests can inspect them without noise —
/// same split as `print_skill_diagnostics`.
pub fn print_command_diagnostics(diags: &[crate::command::CommandDiagnostic]) {
    for d in diags {
        crate::note!("nanopi: {}", d.message);
    }
}

impl Agent {
    /// Fresh agent path: builds the system prompt (with `<available_skills>`
    /// appended when `read` is available) and stashes the loaded skill
    /// list on the agent so `/skill:` expansion can look them up. Returns
    /// the agent along with any diagnostics from skill loading.
    pub fn build_fresh(inputs: AgentBuildInputs) -> (Self, Vec<SkillDiagnostic>) {
        let AgentBuildInputs {
            cwd,
            registry,
            provider,
            session_path,
            session_id,
            permission,
            hooks,
            model,
            base_url,
            api_key,
            skill_load,
            no_context_files,
            prompt_overrides,
            initial_follow_up,
            tool_exec_mode,
            tool_exec_overrides,
            extensions,
        } = inputs;

        // v0.11.0: load WASM extensions BEFORE reading `registry.names()`
        // / `all_specs()` below — otherwise plugin tools would be absent
        // from both the system prompt's tool list and the `tools` array
        // sent to the model, i.e. registered but uncallable.
        let mut registry = registry;
        let (plugin_commands, event_subscribers, plugin_grants) =
            load_extensions(&mut registry, &extensions, &cwd);

        let tool_names = registry.names();
        let LoadSkillsResult {
            skills,
            diagnostics,
        } = load_skills(skill_load.into_options());
        let prompt = compose_system_prompt(
            &cwd,
            &tool_names,
            &skills,
            no_context_files,
            &prompt_overrides,
        );

        let agent = Agent {
            // Both fields, from the same compose. `system_base` is what
            // every later turn re-derives `system` from once plugins
            // start contributing; at construction they are equal
            // because no plugin has contributed yet — which is exactly
            // why injecting inside `compose_system_prompt` would
            // capture nothing.
            system_base: Some(prompt.clone()),
            compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
            // Fresh sessions start unset (todo-0.19.1 #7); the TUI's
            // startup path applies a resumed session's choice right
            // after construction.
            personality: None,
            context: Context {
                system: Some(prompt),
                messages: Vec::new(),
                tools: registry.all_specs(),
                thinking: None,
            },
            provider,
            registry,
            session_path,
            session_id,
            cwd,
            permission,
            hooks,
            model,
            base_url,
            api_key,
            usage_total: Usage::default(),
            main_usage: Default::default(),
            limits: Default::default(),
            turn_count: 0,
            skills,
            no_context_files,
            prompt_overrides,
            pending_follow_ups: initial_follow_up.into_iter().collect(),
            tool_exec_mode,
            tool_exec_overrides,
            plugin_commands,
            plugin_grants,
            event_subscribers,
        };
        // Published here as well as per turn, so a plugin that calls
        // `host-call-tool` from a `session_start` handler — i.e. before
        // any turn exists — gets a working dispatch rather than
        // `error: tool calls are not available right now`. BOTH Agent
        // construction paths do this; the stage-2 lesson is that a
        // field set in one of them silently dies in the other.
        agent.install_plugin_dispatch();
        (agent, diagnostics)
    }

    /// Resumed-agent path: caller already has an `Agent` back from
    /// `Agent::load_session`; this hydrates the missing runtime fields
    /// (provider, permission, hooks, model, keys), (re)loads skills,
    /// and — only if the persisted context has no system prompt yet —
    /// composes a fresh one with skills injected.
    ///
    /// Matches PI's behavior of preserving the persisted system prompt
    /// for a resumed session (see `agent-session.ts` — it does not
    /// overwrite `state.systemPrompt` unless the caller explicitly
    /// asks for it).
    #[allow(clippy::too_many_arguments)]
    pub fn hydrate_resumed(
        &mut self,
        provider: Box<dyn Provider>,
        registry: ToolRegistry,
        permission: PermissionGate,
        hooks: HooksConfig,
        model: String,
        base_url: String,
        api_key: String,
        skill_load: SkillLoadPolicy,
        no_context_files: bool,
        prompt_overrides: PromptOverrides,
        extensions: &[crate::config::ExtensionConfig],
    ) -> Vec<SkillDiagnostic> {
        self.provider = provider;
        self.registry = registry;
        self.permission = permission;
        self.hooks = hooks;
        self.model = model;
        self.base_url = base_url;
        self.api_key = api_key;
        self.no_context_files = no_context_files;
        self.prompt_overrides = prompt_overrides;

        // Same ordering constraint as `build_fresh` above: extensions
        // must register before `all_specs()` / `names()` are read, or
        // plugin tools are registered but uncallable. Resumed sessions
        // used to skip plugin loading entirely, so `--continue` and
        // every TUI resume path silently lost every plugin tool.
        let (plugin_commands, event_subscribers, plugin_grants) =
            load_extensions(&mut self.registry, extensions, &self.cwd);
        self.plugin_commands = plugin_commands;
        // Set in BOTH build paths, the recurring stage-1/stage-2
        // failure: a resumed session that showed no grant rows would
        // read as "this plugin holds nothing", which is the exact
        // opposite of the truth.
        self.plugin_grants = plugin_grants;
        self.event_subscribers = event_subscribers;

        // load_session rebuilds Context from JSONL messages only — it
        // never repopulates `tools`. Without this line, the first turn
        // after `--continue` goes out with `tools: []`. Models that
        // rely on the request's tool declarations to route into their
        // native tool-call channel (e.g. minimax-M3, whose sentinel
        // tokens `<]minimax[>` leak into `content` as scrambled text
        // when tools are missing) then narrate tool calls instead of
        // invoking them. TUI resume paths were setting this manually;
        // interactive/print `--continue` was not.
        self.context.tools = self.registry.all_specs();

        // `[compaction] resume_min_tokens` (quit / switch passes) for every
        // resume path; a broken config keeps the current value. Loading a
        // session never arms a compaction by itself.
        if let Ok(cfg) = crate::config::load_config(&self.cwd) {
            crate::agent::compact::set_resume_min_tokens(cfg.resume_min_tokens());
        }

        // The second of the two Agent construction paths — see
        // `build_fresh`. A dispatch installed in only one of them works
        // until the first `--continue` and then silently does not.
        self.install_plugin_dispatch();

        let LoadSkillsResult {
            skills,
            diagnostics,
        } = load_skills(skill_load.into_options());
        self.skills = skills;

        // The guard is on `system_base`, not `context.system`: the base
        // is what a resumed session needs to have, and `context.system`
        // is derived from it. Guarding on the derived field would
        // recompose whenever the base existed but the derivation had
        // not run yet.
        if self.system_base.is_none() {
            let tool_names = self.registry.names();
            let prompt = compose_system_prompt(
                &self.cwd,
                &tool_names,
                &self.skills,
                self.no_context_files,
                &self.prompt_overrides,
            );
            self.set_system_base(prompt);
        }

        diagnostics
    }

    /// `/reload`'s `[[extensions]]` half: stand every configured plugin
    /// back up from disk and swap it into the live Agent.
    ///
    /// The order is LOAD, then unregister, then register, and each step
    /// is placed where it is for a reason that has a failure mode
    /// attached:
    ///
    /// **Load first**, before anything is unregistered, so a plugin that
    /// fails to compile or instantiate costs nothing: it never reached
    /// `generation::activate`, so its PREVIOUS instance is still the
    /// live one and its tools are still registered and callable. That is
    /// the deliberate answer to "the old one is already unregistered, do
    /// you keep it or end up with neither" — keep it, and say so in the
    /// report line, which also names it. Ending up with neither is
    /// defensible but strictly worse here: the user asked to pick up an
    /// edit, and the edit not compiling should not also take away the
    /// working plugin they had a second ago.
    ///
    /// **Unregister before register**, because `register_external`
    /// refuses rather than overwrites — re-registering the same tool
    /// names without clearing them first would report a collision for
    /// every single one and reload nothing.
    ///
    /// **Unregister only the plugins that actually loaded**, plus the
    /// ones that vanished from the config. A failed plugin's rows must
    /// stay exactly as they were.
    ///
    /// Host-side plugin state (`docs/plugin-capabilities.md` invariant
    /// 14) is decided per kind rather than wholesale, because "survives
    /// a trap" does not settle it — a reload is a user action, not a
    /// guest fault:
    ///
    /// - **`host-store` files survive.** They are the plugin's
    ///   persistence across RESTARTS; a reload that wiped them would
    ///   make `/reload` a destructive command by surprise. The fresh
    ///   instance gets a `PluginStore` on the same stem, i.e. the same
    ///   file.
    /// - **`plugin_send`'s loop guard and spent session budget
    ///   survive**, untouched by this function. Same argument as the
    ///   trap, one step sharper: the cap exists so a plugin cannot spend
    ///   the user's money in a loop, and if a reload reset it, the cap
    ///   would be resettable by the very plugin that could ask the model
    ///   to suggest a reload. It is keyed by plugin name in
    ///   process-wide state, so this needs no code — only a test.
    /// - **A `plugin_context` contribution survives a reload for a
    ///   plugin that is still loaded WITH `allow_context`.** That is
    ///   `/reload`'s existing claim and it stands.
    /// - **…and is DROPPED otherwise**, which is the amendment: for a
    ///   plugin that vanished from the config, and for one that reloaded
    ///   without `allow_context`. The old doc comment argued survival on
    ///   the grounds that dropping would "silently disable a loaded
    ///   plugin's capability with no way to get it back short of a
    ///   restart" — that argument is about a plugin that is still there
    ///   and still holds the grant. In the other two cases keeping it
    ///   inverts the same complaint: text attributed to an extension
    ///   would stay in the model's system prompt with nothing able to
    ///   retract it, again short of a restart. The report line names
    ///   every contribution dropped, so it is never silent.
    ///
    /// Grants themselves are not migrated at all, and cannot be: the new
    /// instance is built from the config now on disk, so
    /// `allow_tools = ["read"]` becoming `["bash"]` simply IS the new
    /// bridge's gate set, and `/tools`'s grant row is rebuilt from the
    /// same load. A grant that disappears takes the capability with it
    /// immediately; state accumulated under it (a store file, a
    /// contribution) is handled by the two rules above.
    #[cfg(feature = "wasm")]
    pub fn reload_extensions(
        &mut self,
        extensions: &[crate::config::ExtensionConfig],
    ) -> ExtensionReloadReport {
        use crate::render::notice::Level;
        use crate::tool::ToolSource;

        let mut report = ExtensionReloadReport {
            supported: true,
            ..Default::default()
        };
        let previous = self.registry.plugin_names();

        let summary = crate::wasm::PluginHost::new().load_all(extensions, &self.cwd);

        // Info notices are dropped here, unlike at startup: `tools: a,
        // b` per plugin is exactly what the report line already
        // summarizes, and a reload is a keystroke the user may repeat.
        // Warnings and errors are not — a grant warning that only
        // appears at startup would go unseen by a user who edits the
        // config and reloads.
        report.notes = summary
            .notices
            .iter()
            .filter(|n| n.level != Level::Info)
            .map(|n| match &n.subject {
                Some(s) => format!("{s}: {}", n.message),
                None => n.message.clone(),
            })
            .collect();

        let mut loaded: Vec<String> = summary
            .grants
            .iter()
            .map(|g| g.plugin_name.clone())
            .collect();
        loaded.sort();
        loaded.dedup();

        report.failed = summary
            .errors
            .iter()
            .map(|(path, e)| (crate::wasm::plugin_stem(path).to_string(), e.clone()))
            .collect();
        let failed_names: Vec<String> = report.failed.iter().map(|(n, _)| n.clone()).collect();

        report.retired = previous
            .iter()
            .filter(|n| !loaded.contains(n) && !failed_names.contains(n))
            .cloned()
            .collect();

        for name in loaded.iter().chain(report.retired.iter()) {
            self.registry.unregister_plugin(name);
        }
        // Only for the vanished. A replaced plugin's old bridge was
        // already made stale by the new instance's `activate`; a FAILED
        // plugin's bridge must stay live, which is why this loop is not
        // over `previous`.
        for name in &report.retired {
            crate::wasm::generation::retire(name);
        }

        for tool in summary.tools {
            let subject = match tool.source() {
                ToolSource::Plugin { path, .. } => path,
                ToolSource::Mcp { .. } | ToolSource::Builtin => String::new(),
            };
            if let Err(collision) = self.registry.register_external(tool) {
                report.notes.push(format!(
                    "{subject}: extension tool {collision:?} collides with an \
                     existing tool — skipping it (rename it in the plugin)"
                ));
            } else {
                report.tools += 1;
            }
        }

        // Commands are judged as a SET — a name claimed twice registers
        // for neither — so the kept commands of a failed plugin go in as
        // candidates alongside the fresh ones rather than being merged
        // afterwards. Merging afterwards would let a new plugin quietly
        // take a name the kept instance still answers to.
        let mut candidates = summary.commands;
        candidates.extend(
            self.plugin_commands
                .iter()
                .filter(|c| failed_names.iter().any(|n| n.as_str() == &*c.plugin_name))
                .cloned(),
        );
        let resolved = crate::command::resolve_commands(candidates);
        for d in &resolved.diagnostics {
            report.notes.push(d.message.clone());
        }
        report.commands = resolved.commands.len();
        self.plugin_commands = resolved.commands;

        // Same shape for subscriptions: the kept instance's `Arc` is
        // folded back in as-is, because its handler holds the bridge
        // that is still live and a rebuilt handler would point at a
        // bridge that no longer exists.
        let mut subs: Vec<std::sync::Arc<crate::subscriber::Subscriber>> = summary
            .subscribers
            .into_iter()
            .map(std::sync::Arc::new)
            .collect();
        subs.extend(
            self.event_subscribers
                .shared()
                .into_iter()
                .filter(|s| failed_names.iter().any(|n| n.as_str() == &*s.plugin_name)),
        );
        self.event_subscribers = crate::subscriber::EventSubscribers::from_shared(subs);

        // Grant rows follow the same rule, and for the sharpest version
        // of the reason: a row describes what the RUNNING plugin holds,
        // so a kept instance must keep its old row — rebuilding it from
        // the config on disk would show grants nothing is running under.
        let mut grants = summary.grants;
        grants.extend(
            self.plugin_grants
                .iter()
                .filter(|g| failed_names.contains(&g.plugin_name))
                .cloned(),
        );
        grants.sort_by(|a, b| a.plugin_name.cmp(&b.plugin_name));
        self.plugin_grants = grants;

        for name in report.retired.iter().chain(
            loaded
                .iter()
                .filter(|n| !summary.context_holders.contains(n)),
        ) {
            if crate::plugin_context::set(name, "").unwrap_or(false) {
                report.dropped_contributions.push(name.clone());
            }
        }
        report.dropped_contributions.sort();

        report.replaced = loaded;

        // The model's `tools` array is rebuilt from the registry, not
        // patched: a renamed plugin tool would otherwise stay in the
        // request forever, advertised and uncallable. The system prompt
        // is the caller's job — it recomposes the base for skills in the
        // same pass.
        self.context.tools = self.registry.all_specs();
        // And the dispatch, so a `host-call-tool` from a plugin sees the
        // post-reload registry rather than the one that existed when the
        // last turn started. Per-turn refresh would get there eventually
        // (`run_turn`), but an event handler firing between now and the
        // next turn would not.
        self.install_plugin_dispatch();

        report
    }

    /// No-op stand-in without the `wasm` feature, mirroring
    /// `load_extensions`. Returns a report whose `supported` is false so
    /// `/reload`'s line says "no WASM support" rather than claiming a
    /// reload of nothing.
    #[cfg(not(feature = "wasm"))]
    pub fn reload_extensions(
        &mut self,
        _extensions: &[crate::config::ExtensionConfig],
    ) -> ExtensionReloadReport {
        ExtensionReloadReport::default()
    }
}

/// System prompt with the `<project_context>` block (AGENTS.md /
/// CLAUDE.md) appended, then the skills block when the `read` tool is
/// present. Ordering — base prompt, then context files, then skills —
/// mirrors PI's `buildSystemPrompt` (`system-prompt.ts:144-157`), where
/// project context precedes the skills section.
///
/// `no_context_files` skips context-file discovery entirely (CLI
/// `--no-context-files`). Context files, unlike skills, are injected
/// regardless of which tools are available — PI does the same.
///
/// `overrides` resolves `--system-prompt` / `--append-system-prompt`
/// (flags or discovered `SYSTEM.md` / `APPEND_SYSTEM.md`) against `cwd`.
/// Two invariants hold regardless of whether a custom prompt is in
/// play:
/// (a) a custom prompt replaces ONLY the identity/tools/guidelines
///     section produced by `system_prompt::build` — context files,
///     skills and the cwd line still apply, matching PI's
///     `system-prompt.ts:44-71`.
/// (b) the base section always ends with the
///     "Current working directory: …" line, whether it came from
///     `system_prompt::build` or from a custom prompt, so the
///     append/context/skills tail is byte-identical across both
///     branches.
/// Consequence the user must know: a custom prompt drops the
/// "Available tools: …" line that `system_prompt::build` generates, and
/// some models skip tool calls without it (see the note at the top of
/// `system_prompt.rs`) — worth mentioning tools explicitly in a custom
/// prompt.
pub fn compose_system_prompt(
    cwd: &Path,
    tool_names: &[String],
    skills: &[Skill],
    no_context_files: bool,
    overrides: &PromptOverrides,
) -> String {
    compose_system_prompt_mode(
        cwd,
        tool_names,
        skills,
        no_context_files,
        overrides,
        false,
        &[],
    )
}

/// Mode-aware variant of [`compose_system_prompt`] (ORC-03/ORC-04).
///
/// `orchestrator: false` reproduces `compose_system_prompt` exactly —
/// every existing caller goes through that thin wrapper and is
/// therefore untouched by construction. `orchestrator: true` swaps the
/// base prompt for [`system_prompt::build_orchestrator`]; a custom
/// prompt override still wins in both modes, since the user asked for
/// specific wording either way.
///
/// `mcp` is the MCP tool catalogue (`mcp::catalogue::available`). It is a
/// parameter rather than something read from a global here so that every
/// caller has to decide, and so a compile error — not a forgotten line —
/// is what a new recompose site gets: `/reload` once recomposed this
/// prompt without the orchestrator wording, and a prompt that quietly
/// lacks the catalogue after one of those would be the same bug. Callers
/// that rebuild an *agent's own* prompt pass `&[]`; the block is only
/// ever added for the orchestrator, or an agent that delegates without
/// being able to `read`.
pub fn compose_system_prompt_mode(
    cwd: &Path,
    tool_names: &[String],
    skills: &[Skill],
    no_context_files: bool,
    overrides: &PromptOverrides,
    orchestrator: bool,
    mcp: &[crate::mcp::catalogue::CatalogueEntry],
) -> String {
    let resolved = overrides.resolve(cwd);

    let mut prompt = match resolved.custom {
        Some(text) => format!("{text}\n\nCurrent working directory: {}", cwd.display()),
        None if orchestrator => crate::agent::system_prompt::build_orchestrator(cwd, tool_names),
        None => crate::agent::system_prompt::build(cwd, tool_names),
    };

    if let Some(append) = resolved.append {
        prompt.push_str("\n\n");
        prompt.push_str(&append);
    }

    if tool_names.iter().any(|n| n == "memory_search") {
        prompt.push_str(crate::memory::PROMPT);
    }

    if !no_context_files {
        let files = crate::agent::context_files::load_project_context_files(
            cwd,
            crate::paths::nanopi_home().as_deref(),
        );
        prompt.push_str(&crate::agent::context_files::format_context_files(&files));
    }

    // The catalogue is listed for any agent that can act on it: one
    // that loads skill files itself (`read`), or an orchestrator that
    // routes a skill to a dispatched agent (`agent`). An agent with
    // neither still gets nothing — it could not use a skill it was told
    // about.
    //
    // "Delegating" = the orchestrator (which has `read` for scouting,
    // but whose job is to route skills and MCP tools to agents and which
    // never holds MCP tools itself), or any agent that can dispatch but
    // not read. For it, skills get delegating wording and MCP tools are
    // something to name in a brief. An agent with its own `read` outside
    // orchestrator mode has the MCP tools in its registry instead and
    // needs no catalogue.
    let has_read = tool_names.iter().any(|n| n == "read");
    let can_delegate = tool_names.iter().any(|n| n == "agent");
    let delegating = can_delegate && (orchestrator || !has_read);
    if (has_read || can_delegate) && !skills.is_empty() {
        // `when-files` skills are filtered/injected against `cwd`;
        // unconditional ones are byte-identical to the plain format.
        prompt.push_str(&crate::resources::format_skills_for_prompt_cwd(
            skills, delegating, cwd,
        ));
    }
    if delegating {
        prompt.push_str(&crate::mcp::catalogue::format_for_prompt(mcp));
    }
    // Only an agent that has `bash` can run sudo. `None` when no policy
    // is installed (tests, snapshots), as root, or without sudo at all,
    // so those prompts stay byte-identical.
    if tool_names.iter().any(|n| n == "bash") {
        if let Some(note) = crate::sudo::prompt_note() {
            prompt.push_str("\n\n");
            prompt.push_str(&note);
        }
    }
    prompt
}

/// Print skill-loading diagnostics to stderr. Kept out of the factory
/// so tests can inspect diagnostics without noise.
pub fn print_skill_diagnostics(diags: &[SkillDiagnostic]) {
    use crate::resources::DiagnosticLevel;
    for d in diags {
        let label = match d.level {
            DiagnosticLevel::Warning => "warning",
            DiagnosticLevel::Collision => "collision",
        };
        crate::note!("skill {}: {} ({})", label, d.message, d.path.display());
    }
}

// Prevent unused-import lints if a future refactor drops fields.

#[cfg(test)]
mod tests;
