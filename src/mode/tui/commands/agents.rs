use crate::mode::tui::*;

/// `/agents` usage line, shown on any bad/missing argument (T-02-19:
/// strict parse, anything unrecognized deletes and stops nothing).
pub(in crate::mode::tui) const AGENTS_USAGE: &str = "Usage: /agents | /agents <id> | \
/agents list | /agents close-panel | /agents stop <id|name-prefix|all> | /agents continue <id|name> [message] | /agents transfer <id> [model] | \
/agents merge <id|name> | /agents resolve <id|name> | /agents clean [--older <days> | --keep <n>]";

/// `/sessions` usage line, shown on any bad argument (strict parse:
/// anything unrecognized deletes nothing).
pub(in crate::mode::tui) const SESSIONS_USAGE: &str =
    "Usage: /sessions [list] | /sessions clean [--older-than <N>d] [--all-but-active]";

/// What `/sessions clean` should delete. Protected sessions (current,
/// active, named, modified in the last hour) are kept in every mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mode::tui) enum SessionsClean {
    /// No flags: the configured `[session]` policy.
    Policy,
    /// `--older-than <N>d`: unmodified for at least N days.
    OlderThanDays(u64),
    /// `--all-but-active`: every unprotected session.
    AllButActive,
}

/// A parsed `/sessions` command.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::mode::tui) enum SessionsCmd {
    List,
    Clean(SessionsClean),
}

/// Parse the argument string after `/sessions`. Accepted: nothing or
/// `list`; `clean`; `clean --older-than <N>d` (the `d` is optional, and
/// `--older-than=<N>d` works too); `clean --all-but-active`. The two
/// flags are mutually exclusive. Anything else is `Err(SESSIONS_USAGE)`.
pub(in crate::mode::tui) fn parse_sessions_args(arg: &str) -> Result<SessionsCmd, String> {
    let usage = || SESSIONS_USAGE.to_string();
    let mut parts = arg.split_whitespace();
    match parts.next() {
        None | Some("list") | Some("ls") => match parts.next() {
            None => Ok(SessionsCmd::List),
            Some(_) => Err(usage()),
        },
        Some("clean") => {
            let mut mode = SessionsClean::Policy;
            while let Some(flag) = parts.next() {
                if mode != SessionsClean::Policy {
                    return Err(usage());
                }
                let days = |v: Option<&str>| -> Result<u64, String> {
                    let v = v.ok_or_else(usage)?;
                    let v = v.strip_suffix('d').unwrap_or(v);
                    v.parse::<u64>().map_err(|_| usage())
                };
                mode = match flag {
                    "--all-but-active" => SessionsClean::AllButActive,
                    "--older-than" => SessionsClean::OlderThanDays(days(parts.next())?),
                    f => match f.strip_prefix("--older-than=") {
                        Some(v) => SessionsClean::OlderThanDays(days(Some(v))?),
                        None => return Err(usage()),
                    },
                };
            }
            Ok(SessionsCmd::Clean(mode))
        }
        _ => Err(usage()),
    }
}

/// What `/agents continue <agent>` says when no message is given.
pub(in crate::mode::tui) const CONTINUE_DEFAULT: &str = "Continue from where you stopped: finish the remaining work of your task, then write your report.";

/// What `/agents stop` was asked to stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) enum AgentStopTarget {
    /// Every live agent.
    All,
    /// An agent id (`a3`) or a prefix of an agent's name.
    Query(String),
}

/// A parsed `/agents` command.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::mode::tui) enum AgentsCmd {
    /// Bare `/agents`: the interactive picker.
    Pick,
    /// `/agents list`: the non-interactive text listing.
    List,
    /// `/agents <id>`: open the panel.
    Panel(String),
    Stop(AgentStopTarget),
    Clean(crate::archive::CleanMode),
    /// `/agents close-panel`: close the live panel.
    ClosePanel,
    /// `/agents close`, the pre-rename spelling (hidden: not in the usage
    /// line or the palette). Closes the panel and says what it was renamed to.
    CloseLegacy,
    /// `/agents transfer <agent> [model]`: move an agent to another model.
    Transfer {
        query: String,
        model: Option<String>,
    },
    /// `/agents continue <agent> [message]`: continue an agent that ended
    /// (a limit, a failure, done) with its context, or add the message
    /// to the brief of one still running.
    Continue {
        query: String,
        message: Option<String>,
    },
    /// `/agents merge <agent>`: retry a kept worktree's merge now (M5).
    Merge(String),
    /// `/agents resolve <agent>`: dispatch a conflict-fix agent (M5).
    Resolve(String),
}

/// Parse the argument string after `/agents` (D-10, ARC-05). Accepted:
/// nothing (the picker); `list`; a bare agent id
/// (`a3`, which no subcommand can be mistaken for); `stop <id|name-prefix|all>`; `clean`,
/// `clean --older <u64>` and `clean --keep <usize>`. Anything else
/// (including a non-numeric or trailing-garbage value) is
/// `Err(AGENTS_USAGE)` and does nothing.
pub(in crate::mode::tui) fn parse_agents_args(arg: &str) -> Result<AgentsCmd, String> {
    let mut parts = arg.trim().split_whitespace();
    match parts.next() {
        None => Ok(AgentsCmd::Pick),
        Some(id) if looks_like_agent_id(&id.to_lowercase()) => match parts.next() {
            None => Ok(AgentsCmd::Panel(id.to_lowercase())),
            Some(_) => Err(AGENTS_USAGE.to_string()),
        },
        Some("close-panel") => match parts.next() {
            None => Ok(AgentsCmd::ClosePanel),
            Some(_) => Err(AGENTS_USAGE.to_string()),
        },
        Some("close") => match parts.next() {
            None => Ok(AgentsCmd::CloseLegacy),
            Some(_) => Err(AGENTS_USAGE.to_string()),
        },
        Some("continue") | Some("resume") => match parts.next() {
            None => Err(AGENTS_USAGE.to_string()),
            Some(query) => {
                let message = parts.collect::<Vec<_>>().join(" ");
                Ok(AgentsCmd::Continue {
                    query: query.to_string(),
                    message: (!message.trim().is_empty()).then_some(message),
                })
            }
        },
        Some("transfer") => match (parts.next(), parts.next(), parts.next()) {
            (Some(query), model, None) => Ok(AgentsCmd::Transfer {
                query: query.to_string(),
                model: model.map(str::to_string),
            }),
            _ => Err(AGENTS_USAGE.to_string()),
        },
        Some(sub @ ("merge" | "resolve")) => match (parts.next(), parts.next()) {
            (Some(q), None) if sub == "merge" => Ok(AgentsCmd::Merge(q.to_string())),
            (Some(q), None) => Ok(AgentsCmd::Resolve(q.to_string())),
            _ => Err(AGENTS_USAGE.to_string()),
        },
        Some("list") => match parts.next() {
            None => Ok(AgentsCmd::List),
            Some(_) => Err(AGENTS_USAGE.to_string()),
        },
        Some("stop") => {
            // A name prefix may contain spaces, so the whole remainder is the query.
            let query = parts.collect::<Vec<_>>().join(" ");
            if query.is_empty() {
                Err(AGENTS_USAGE.to_string())
            } else if query.eq_ignore_ascii_case("all") {
                Ok(AgentsCmd::Stop(AgentStopTarget::All))
            } else {
                Ok(AgentsCmd::Stop(AgentStopTarget::Query(query)))
            }
        }
        Some("clean") => match parts.next() {
            None => Ok(AgentsCmd::Clean(crate::archive::CleanMode::AllButCurrent)),
            Some("--older") => {
                let days = parts
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(|| AGENTS_USAGE.to_string())?;
                if parts.next().is_some() {
                    return Err(AGENTS_USAGE.to_string());
                }
                Ok(AgentsCmd::Clean(crate::archive::CleanMode::OlderThanDays(
                    days,
                )))
            }
            Some("--keep") => {
                let n = parts
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or_else(|| AGENTS_USAGE.to_string())?;
                if parts.next().is_some() {
                    return Err(AGENTS_USAGE.to_string());
                }
                Ok(AgentsCmd::Clean(crate::archive::CleanMode::KeepRecent(n)))
            }
            _ => Err(AGENTS_USAGE.to_string()),
        },
        _ => Err(AGENTS_USAGE.to_string()),
    }
}

/// `a` followed by digits: the shape of a registry agent id.
pub(in crate::mode::tui) fn looks_like_agent_id(q: &str) -> bool {
    agent_detail::is_agent_id(q)
}

/// What a name query matches: the agent's role (its agent name, or the
/// inline role) or its label, case-insensitively, as a prefix.
pub(in crate::mode::tui) fn agent_name_matches(
    info: &agents_strip::AgentInfo,
    query: &str,
) -> bool {
    let q = query.to_lowercase();
    info.role
        .iter()
        .chain(std::iter::once(&info.description))
        .any(|n| {
            let n = n.trim().to_lowercase();
            !n.is_empty() && n.starts_with(&q)
        })
}

/// Resolve a `/agents stop <query>` query to one agent id (pure). An id
/// is taken as is, and the registry says whether it exists or is already
/// over. A name must pick exactly one live agent: stopping is not
/// undoable, so an ambiguous prefix stops nothing and lists the ids.
pub(in crate::mode::tui) fn resolve_agent_query(
    query: &str,
    agents: &[agents_strip::AgentInfo],
) -> Result<String, String> {
    let q = query.trim();
    if looks_like_agent_id(&q.to_lowercase()) {
        return Ok(q.to_lowercase());
    }
    // The view holds the live agents only (the strip drops a finished one
    // on the next tick), so a name can only ever pick a live agent.
    let matching: Vec<&agents_strip::AgentInfo> = agents
        .iter()
        .filter(|a| !a.state.is_terminal() && agent_name_matches(a, q))
        .collect();
    match matching.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => Err(format!(
            "no running agent matches {q:?} (/agents lists them)"
        )),
        many => Err(format!(
            "{q:?} matches {} running agents ({}): give an id, or use `all`",
            many.len(),
            many.iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        )),
    }
}

/// One line of `/agents stop` output: the text and whether it is an error.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::mode::tui) struct AgentsOut {
    pub(in crate::mode::tui) text: String,
    pub(in crate::mode::tui) is_error: bool,
}

/// Carry out `/agents stop` against `reg` (`agents` is the strip's
/// view, which knows the agents' names). Stops only what was asked
/// for and says what happened, in-band: an unknown or finished id is a
/// message, not a failure. Never touches a turn.
pub(in crate::mode::tui) fn stop_agents(
    reg: &crate::agent_registry::AgentRegistry,
    agents: &[agents_strip::AgentInfo],
    target: &AgentStopTarget,
) -> Vec<AgentsOut> {
    let out = |text: String, is_error: bool| AgentsOut { text, is_error };
    let ids = match target {
        AgentStopTarget::All => {
            reg.mark_stop_source("all", "user");
            let stopped = reg.stop_all();
            return if stopped.is_empty() {
                vec![out("no running agents to stop".into(), true)]
            } else {
                vec![out(format!("stopped {}", stopped.join(", ")), false)]
            };
        }
        AgentStopTarget::Query(q) => match resolve_agent_query(q, agents) {
            Ok(id) => vec![id],
            Err(e) => return vec![out(e, true)],
        },
    };
    ids.into_iter()
        .map(|id| {
            reg.mark_stop_source(&id, "user");
            id
        })
        .map(|id| match reg.stop(&id) {
            Ok(()) => out(format!("stopped {id}"), false),
            Err(e) => out(e, true),
        })
        .collect()
}

/// The bare `/agents` picker over every agent of this run, finished ones
/// included (pure over `rows`; see [`open_agents_picker`] for the IO).
/// `None` when there is nothing to pick from.
pub(in crate::mode::tui) fn build_agents_picker(
    rows: &[agent_detail::AgentRow],
) -> Option<MenuState<String>> {
    if rows.is_empty() {
        return None;
    }
    let items = agent_detail::picker_items(rows)
        .into_iter()
        .map(|(label, desc, id)| MenuItem::new(label, desc, id))
        .collect();
    // Typing filters; Enter on no match does nothing (the list is closed).
    Some(MenuState::new(items).with_filter_only())
}

/// Bare `/agents`: read the registry (a snapshot, plus the head of each
/// agent's brief to name it) and build the picker, or say in one line why
/// there is none. Never blocks on an agent and never writes.
pub(in crate::mode::tui) fn open_agents_picker(
    reg: Option<&crate::agent_registry::AgentRegistry>,
    now: std::time::Instant,
) -> Result<MenuState<String>, String> {
    let Some(reg) = reg else {
        return Err("no agent registry in this session".to_string());
    };
    let rows = agent_detail::collect_rows(&reg.snapshot(), now);
    build_agents_picker(&rows).ok_or_else(|| "no agents in this session".to_string())
}
