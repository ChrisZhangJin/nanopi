use super::*;

/// Where `key` was nested by mistake inside `it`: its `plan` or a `goals`
/// entry. Only for wording errors; the field is never moved.
pub(super) fn misplaced_in(it: &Value, prefix: &str, key: &str) -> Option<String> {
    if it.get("plan").and_then(|plan| plan.get(key)).is_some() {
        return Some(errkey(prefix, "plan"));
    }
    match it.get("goals")? {
        Value::Array(goals) => goals
            .iter()
            .position(|goal| goal.get(key).is_some())
            .map(|i| errkey(prefix, &format!("goals[{i}]"))),
        goals => goals.get(key).map(|_| errkey(prefix, "goals")),
    }
}

/// Parse one dispatch item's shape, shared by `parse_items` (`prefix`
/// = `tasks[i]`/`chain[i]`) and the Single branch of `execute()`
/// (`prefix` empty, reading the top-level args object) — D-01.
pub(super) fn parse_item(it: &Value, prefix: &str) -> Result<AgentItem, String> {
    let agent = opt_str_field(it, prefix, "agent")?;
    if !prefix.is_empty() && it.get("task").is_none() {
        if let Some(at) = misplaced_in(it, prefix, "task") {
            return Err(format!(
                "`task` is inside `{at}`; move it to `{prefix}`, next to its `goals` and `plan`"
            ));
        }
    }
    let task = it
        .get("task")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("`{}` must be a string", errkey(prefix, "task")))?
        .to_string();
    let cwd = opt_str_field(it, prefix, "cwd")?;
    let role = opt_str_field(it, prefix, "role")?;
    let model = opt_str_field(it, prefix, "model")?;
    let description = opt_str_field(it, prefix, "description")?;
    let name = opt_str_field(it, prefix, "name")?;
    let isolation = opt_str_field(it, prefix, "isolation")?;
    let supersedes = opt_str_field(it, prefix, "supersedes")?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if it.get("difficulty").is_some() {
        return Err(format!(
            "`{}` is not a parameter: answer `plan.assessment`; `plan.difficulty` can only raise its result",
            errkey(prefix, "difficulty")
        ));
    }
    let plan = crate::agent::brief::plan_from_value(it, prefix)?;
    if let Some(v) = &isolation {
        if v != "worktree" {
            return Err(format!(
                "`{}` must be \"worktree\" (the only supported isolation mode)",
                errkey(prefix, "isolation")
            ));
        }
    }
    let scope = match it.get("scope") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut v = Vec::with_capacity(arr.len());
            for x in arr {
                match x.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(s) => v.push(s.to_string()),
                    None => {
                        return Err(format!(
                            "`{}` must be an array of non-empty strings",
                            errkey(prefix, "scope")
                        ))
                    }
                }
            }
            v
        }
        Some(_) => {
            return Err(format!(
                "`{}` must be an array of strings",
                errkey(prefix, "scope")
            ))
        }
    };
    let tools = match it.get("tools") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            if arr.is_empty() {
                return Err(format!(
                    "`{}` must list at least one tool; omit it to allow all tools",
                    errkey(prefix, "tools")
                ));
            }
            let mut v = Vec::with_capacity(arr.len());
            for x in arr {
                match x.as_str() {
                    Some(s) => v.push(s.to_string()),
                    None => {
                        return Err(format!(
                            "`{}` must be an array of strings",
                            errkey(prefix, "tools")
                        ))
                    }
                }
            }
            Some(v)
        }
        Some(_) => {
            return Err(format!(
                "`{}` must be an array of strings",
                errkey(prefix, "tools")
            ))
        }
    };
    Ok(AgentItem {
        agent,
        task,
        cwd,
        role,
        tools,
        model,
        description,
        name,
        isolation,
        scope,
        supersedes,
        plan,
    })
}

/// Parse a `tasks`/`chain` array into concrete items, validating each
/// entry's shape. `field` names the array for error messages.
pub(super) fn parse_items(value: &Value, field: &str) -> Result<Vec<AgentItem>, String> {
    let arr = value
        .as_array()
        .ok_or_else(|| format!("`{field}` must be an array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, it) in arr.iter().enumerate() {
        out.push(parse_item(it, &format!("{field}[{i}]"))?);
    }
    Ok(out)
}

/// A soft (in-band) error: reported to the model as a failed tool
/// result rather than aborting the batch.
pub(super) fn soft_error(content: String) -> ToolOutput {
    ToolOutput {
        content,
        is_error: true,
        metadata: None,
        images: Vec::new(),
    }
}

/// Resolve a `cwd` override against `base`, or default to `base`.
pub(super) fn resolve_cwd(base: &Path, rel: Option<&str>) -> PathBuf {
    match rel {
        Some(rel) => {
            let p = PathBuf::from(rel);
            if p.is_absolute() {
                p
            } else {
                base.join(rel)
            }
        }
        None => base.to_path_buf(),
    }
}

/// Compact per-item metadata for aggregation output.
pub(super) fn item_meta(agent: &str, out: &ToolOutput) -> Value {
    let mut item = json!({
        "agent": agent,
        "finish_reason": out.metadata.as_ref().and_then(|m| m.get("finish_reason").cloned()),
        "usage": out.metadata.as_ref().and_then(|m| m.get("usage").cloned()),
    });
    if let Some(timings) = out.metadata.as_ref().and_then(|m| m.get("timings")) {
        item["timings"] = timings.clone();
    }
    item
}

/// Aggregate parallel results (in submission order) into one output:
/// a section per task, `is_error` set if any task failed. Pure.
pub(super) fn format_parallel(results: &[(String, ToolOutput)]) -> ToolOutput {
    let success = results.iter().filter(|(_, o)| !o.is_error).count();
    let any_error = results.iter().any(|(_, o)| o.is_error);
    let sections: Vec<String> = results
        .iter()
        .map(|(agent, out)| {
            let status = if out.is_error { "error" } else { "ok" };
            format!("### [{agent}] {status}\n\n{}", out.content)
        })
        .collect();
    let meta: Vec<Value> = results
        .iter()
        .map(|(agent, out)| item_meta(agent, out))
        .collect();
    let header = format!("Parallel: {success}/{} succeeded", results.len());
    ToolOutput {
        content: format!("{header}\n\n{}", sections.join("\n\n---\n\n")),
        is_error: any_error,
        metadata: Some(json!({ "mode": "parallel", "tasks": meta })),
        images: Vec::new(),
    }
}

/// Aggregate chain steps into one output. `failed_at`, if set, is the
/// zero-based index of the step that stopped the chain. The final
/// content is the last step's output, followed by a per-step
/// transcript. Pure.
pub(super) fn format_chain(steps: &[(String, ToolOutput)], failed_at: Option<usize>) -> ToolOutput {
    let transcript: Vec<String> = steps
        .iter()
        .enumerate()
        .map(|(i, (agent, out))| {
            let status = if out.is_error { "error" } else { "ok" };
            format!("### Step {} [{agent}] {status}\n\n{}", i + 1, out.content)
        })
        .collect();
    let meta: Vec<Value> = steps
        .iter()
        .enumerate()
        .map(|(i, (agent, out))| {
            let mut m = item_meta(agent, out);
            m["step"] = json!(i + 1);
            m
        })
        .collect();
    let joined = transcript.join("\n\n---\n\n");
    let (content, is_error) = match failed_at {
        Some(idx) => {
            let (agent, out) = &steps[idx];
            (
                format!(
                    "Chain stopped at step {} ({agent}): {}\n\n{joined}",
                    idx + 1,
                    out.content
                ),
                true,
            )
        }
        None => {
            let last = steps
                .last()
                .map(|(_, o)| o.content.clone())
                .unwrap_or_else(|| "(no output)".to_string());
            (format!("{last}\n\n---\n\n{joined}"), false)
        }
    };
    ToolOutput {
        content,
        is_error,
        metadata: Some(json!({ "mode": "chain", "steps": meta })),
        images: Vec::new(),
    }
}

/// Parse the `agent_scope` argument. Defaults to `user` (only
/// `~/.nanopi/agents`) — the safe scope, since project agents are
/// repo-controlled prompts that can instruct the model to run bash.
pub(super) fn parse_scope(args: &Value) -> Result<AgentScope, String> {
    match args.get("agent_scope").and_then(|v| v.as_str()) {
        None | Some("user") => Ok(AgentScope::User),
        Some("project") => Ok(AgentScope::Project),
        Some("both") => Ok(AgentScope::Both),
        Some(other) => Err(format!(
            "agent_scope must be one of user|project|both, got {other:?}"
        )),
    }
}

/// Locate the `nanopi` executable to re-invoke. Prefer the running
/// binary so an agent uses the exact same build as its parent.
pub(super) fn nanopi_invocation() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("nanopi"))
}

/// Extract the final assistant text from a parsed envelope's messages.
/// Messages are `{"role": "...", "content": "..."}` per
/// `mode::print::collect_messages`.
pub(super) fn final_assistant_text(env: &JsonEnvelope) -> String {
    for m in env.messages.iter().rev() {
        if m.get("role").and_then(|r| r.as_str()) == Some("assistant") {
            if let Some(c) = m.get("content").and_then(|c| c.as_str()) {
                if !c.trim().is_empty() {
                    return c.to_string();
                }
            }
        }
    }
    String::new()
}

/// Resolve `agent_name` (or the built-in general-purpose agent when
/// `None`, DYN-01) under `scope` at `run_cwd`, applying the
/// project-trust gate for named agents. Every failure is in-band.
pub(super) fn resolve_agent_config(
    agent_name: Option<&str>,
    scope: AgentScope,
    run_cwd: &Path,
) -> Result<AgentConfig, ToolOutput> {
    match agent_name {
        Some(name) => resolve_agent(name, scope, run_cwd),
        None => Ok(AgentConfig::general_purpose()),
    }
}

/// Apply inline `role`/`tools`/`model` overrides on top of a resolved
/// `base` agent config (DYN-02). Per D-01/D-03: on the built-in
/// general-purpose agent a `role` is appended after the base prompt
/// (blank-line separated); on a named agent file it replaces the
/// system prompt outright. `tools`/`model` always replace. Absent
/// fields leave the corresponding value untouched. Pure.
pub(super) fn apply_inline_overrides(
    base: AgentConfig,
    is_builtin: bool,
    role: Option<&str>,
    tools: Option<Vec<String>>,
    model: Option<&str>,
) -> AgentConfig {
    let mut cfg = base;
    if let Some(role) = role {
        if is_builtin {
            cfg.system_prompt = if cfg.system_prompt.trim().is_empty() {
                role.to_string()
            } else {
                format!("{}\n\n{role}", cfg.system_prompt)
            };
        } else {
            cfg.system_prompt = role.to_string();
        }
    }
    if let Some(tools) = tools {
        cfg.tools = Some(tools);
    }
    if let Some(model) = model {
        cfg.model = Some(model.to_string());
    }
    cfg
}

/// Tool names that are never allowed in an inline `tools` override,
/// regardless of what `ToolRegistry::standard()` reports (T-03-03
/// deny-list always wins; mirrors the deny applied to a spawned child's
/// own registry in `mode::print`). Checked case-insensitively.
pub(super) const DENIED_TOOLS: &[&str] = &["agent", "subagent"];

/// Main-process-only control tools (CTL-02/03/04): never valid as an
/// inline `tools` override and never passed to a child's `--tools`
/// (T-04-06). Checked case-insensitively, same as [`DENIED_TOOLS`].
pub(crate) const CONTROL_TOOLS: &[&str] = &[
    "send_message",
    "stop_agent",
    "list_agents",
    "pause_agent",
    "resume_agent",
    "agent_transfer",
];

/// Canonicalize and validate an inline `tools` override before spawn
/// (D-04). Rejects deny-listed names (`agent`/`subagent`, elevation of
/// privilege) and unknown names, listing the allowed set. Returns the
/// canonical names, deduplicated in input order.
///
/// `mcp__…` names are accepted when the parent's channel serves them
/// (`mcp::catalogue`, which reads `ipc::global()` — the dispatch path has
/// no handle on the session's manager, and a global was already there for
/// `build_child_env`). That is also why this is not threaded a parameter:
/// every dispatch shape (single, parallel, chain, background) funnels
/// through here. An unknown MCP name is an error that lists the ones
/// that do exist.
pub(super) fn validate_tools(tools: &[String]) -> Result<Vec<String>, String> {
    validate_tools_with(tools, &crate::mcp::catalogue::available_names())
}

/// [`validate_tools`] with the MCP names that exist given explicitly,
/// which is what lets it stay pure and be tested without a live channel.
pub(super) fn validate_tools_with(
    tools: &[String],
    mcp_available: &[String],
) -> Result<Vec<String>, String> {
    let registry = crate::tool::ToolRegistry::standard();
    let allowed: Vec<String> = registry
        .names()
        .into_iter()
        .filter(|n| !DENIED_TOOLS.iter().any(|d| d.eq_ignore_ascii_case(n)))
        .chain(mcp_available.iter().cloned())
        .collect();
    let mut bad: Vec<String> = Vec::new();
    let mut bad_mcp: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for t in tools {
        if t.trim().eq_ignore_ascii_case(crate::tool::step_done::NAME) {
            return Err("step_done is added automatically; omit it from tools".into());
        }
        if DENIED_TOOLS.iter().any(|d| d.eq_ignore_ascii_case(t)) {
            bad.push(t.clone());
            continue;
        }
        if crate::mcp::proxy::is_mcp_name(t) {
            // Registered names are always lowercase, so that is the form
            // the grant must carry: it is matched exactly.
            let name = t.trim().to_ascii_lowercase();
            if !mcp_available.contains(&name) {
                bad_mcp.push(t.clone());
            } else if !out.contains(&name) {
                out.push(name);
            }
            continue;
        }
        match registry.canonical_name(t) {
            // Re-check the deny-list on the *canonical* name — canonicalization
            // can fold a mangled name (e.g. "agent_tool") back onto a denied
            // literal ("agent"), and that must still be denied.
            Some(canonical)
                if DENIED_TOOLS
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&canonical)) =>
            {
                bad.push(t.clone());
            }
            Some(canonical) => {
                if !out.contains(&canonical) {
                    out.push(canonical);
                }
            }
            None => bad.push(t.clone()),
        }
    }
    let mut errors: Vec<String> = Vec::new();
    if !bad.is_empty() {
        errors.push(format!(
            "unknown or denied tool(s): {}. Allowed tools: {}",
            bad.join(", "),
            allowed.join(", ")
        ));
    }
    if !bad_mcp.is_empty() {
        errors.push(if mcp_available.is_empty() {
            // No channel means no MCP tool can be given to an agent:
            // none configured, the servers did not start, or this
            // platform has no parent-child channel yet.
            format!(
                "unknown MCP tool(s): {}. No MCP tools are available to agents in this session",
                bad_mcp.join(", ")
            )
        } else {
            format!(
                "unknown MCP tool(s): {}. Available MCP tools: {}",
                bad_mcp.join(", "),
                mcp_available.join(", ")
            )
        });
    }
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(out)
}

/// Validate an inline `model` override before spawn (D-05 safe
/// default): the parent's own configured model is always accepted
/// (case-insensitive); otherwise the model must be a known id served by
/// the active provider's vendor. With no active vendor (custom
/// endpoint) or the `fallback` vendor, any registry-known model is
/// accepted since there is no catalogue to check cross-vendor against.
///
/// Assumption: nanopi config is single-provider, so "a provider
/// configured for that vendor" can only be the one currently active —
/// there is no multi-provider routing to fall back to.
pub(super) fn validate_legacy_model(
    model: &str,
    parent_model: Option<&str>,
    parent_vendor: Option<&str>,
) -> Result<(), String> {
    if let Some(pm) = parent_model {
        if pm.eq_ignore_ascii_case(model) {
            return Ok(());
        }
    }
    let Some(model_vendor) = crate::models::model_vendor(model) else {
        // When there's no active vendor, or it's the `fallback`/custom
        // vendor, there is no catalogue to suggest from — phrase the
        // error without implying a (vendor-scoped, but actually empty)
        // suggestion list exists.
        return match parent_vendor {
            None | Some("fallback") => Err(format!(
                "unknown model {model:?}; it is not in nanopi's model catalogue"
            )),
            Some(p) => {
                let ids: Vec<&str> = crate::models::models_for_vendor(p)
                    .iter()
                    .map(|m| m.id)
                    .collect();
                Err(format!(
                    "unknown model {model:?}. Models available from the active provider ({p}): {}",
                    ids.join(", ")
                ))
            }
        };
    };
    match parent_vendor {
        Some(p) if p != "fallback" && !p.eq_ignore_ascii_case(model_vendor) => Err(format!(
            "model {model:?} belongs to vendor {model_vendor}, but only the active provider \
             ({p}) is configured; cross-vendor agents need a configured provider for that vendor"
        )),
        _ => Ok(()),
    }
}

/// Resolve + override + validate one dispatch item into the config its
/// agent runs with. Every failure is in-band (no spawn occurs on a
/// validation failure).
pub(super) fn build_item_config(
    l: &Launcher,
    item: &AgentItem,
    scope: AgentScope,
    run_cwd: &Path,
) -> Result<AgentConfig, ToolOutput> {
    let is_builtin = item.agent.is_none();
    let base = resolve_agent_config(item.agent.as_deref(), scope, run_cwd)?;
    let mut cfg = apply_inline_overrides(
        base,
        is_builtin,
        item.role.as_deref(),
        item.tools.clone(),
        if l.spec.routing.is_none() {
            item.model.as_deref()
        } else {
            None
        },
    );
    // Pre-spawn validation (D-04/D-05): only for inline overrides — an
    // agent file's own tools/model are unchanged behaviour (DYN-03).
    if item.tools.is_some() {
        match validate_tools(cfg.tools.as_deref().unwrap_or_default()) {
            Ok(canonical) => cfg.tools = Some(canonical),
            Err(e) => return Err(soft_error(e)),
        }
    }
    if let (Some(_), Some(routing)) = (&item.model, &l.spec.routing) {
        let policy = routing
            .preference
            .map_or("fixed worker default", |p| p.label());
        return Err(soft_error(format!(
            "`model` is not accepted: the active profile ({policy}) selects worker models. \
             Omit it; pin a model with [workers.overrides] or an agent file's `model:`."
        )));
    }
    if let Some(model) = item.model.as_ref().filter(|_| l.spec.routing.is_none()) {
        let vendor = l.spec.parent.as_ref().map(|p| p.vendor());
        if let Err(e) = validate_legacy_model(
            model,
            l.spec.parent.as_ref().map(|p| p.model.as_str()),
            vendor.as_ref().map(|v| v.id()),
        ) {
            return Err(soft_error(e));
        }
    }
    Ok(cfg)
}
