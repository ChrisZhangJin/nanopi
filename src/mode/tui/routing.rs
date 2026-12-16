use super::*;

pub(super) fn command_lines(
    term: &mut Term,
    lines: impl IntoIterator<Item = String>,
) -> Result<()> {
    for line in lines {
        insert_line(term, Line::from(line))?;
    }
    Ok(())
}

pub(super) fn account_pool_hint(id: &str) -> String {
    format!("Profile unchanged. Use /profile edit to select models from {id}.")
}

#[cfg(test)]
pub(super) fn validate_named_chat_model(
    home: &std::path::Path,
    store: &crate::account::AccountStore,
    reference: &crate::account::ModelRef,
    default_account: &str,
) -> std::result::Result<(), String> {
    let id = reference.account_or(default_account);
    let account = store
        .accounts()
        .get(id)
        .ok_or_else(|| format!("Unknown account `{id}`; use /account add {id} first"))?;
    if reference.is_wildcard() {
        return Err("Choose an exact chat model, not account/*".into());
    }
    let list = crate::discovery::snapshot(home, id, account);
    let chat = list
        .models
        .iter()
        .find(|m| m.id == reference.model())
        .map_or_else(
            || crate::models::is_chat_model(reference.model()),
            |m| m.is_chat(),
        );
    if !chat {
        return Err("Choose a chat model; this model is not chat-capable".into());
    }
    Ok(())
}

pub(super) fn pool_overlaps_project(
    reference: &crate::account::ModelRef,
    project: &[crate::account::ModelRef],
    default_account: &str,
) -> bool {
    project.iter().any(|p| {
        p.account_or(default_account) == reference.account_or(default_account)
            && (p.is_wildcard() || reference.is_wildcard() || p.model() == reference.model())
    })
}

pub(super) fn routing_show_lines(
    profile: &str,
    current: (&str, &str),
    enabled: bool,
    cfg: &crate::config::Config,
    lists: &[crate::discovery::ModelList],
    routing: Option<&crate::worker_routing::WorkerRouting>,
    width: usize,
) -> Vec<Line<'static>> {
    use crate::discovery::Source;
    let account = cfg
        .named_model()
        .and_then(|m| m.account())
        .unwrap_or(current.0);
    let model = crate::worker_routing::model_label(current.0, current.1);
    let mut block = StatusBlock::new("Orchestrator", width, 18);
    block.field("Mode", orchestrator_mode(enabled));
    block.field("Profile", profile);
    block.field("Orchestrator", &model);
    if let Some(reason) = crate::config::disabled_model(&cfg.disabled_models, current.0, current.1)
        .or_else(|| {
            crate::paths::nanopi_home()
                .and_then(|h| crate::provider::health::snapshot(&h).block(current.0, current.1))
        })
    {
        block.row(
            4,
            &format!("unavailable: {reason}; not replaced automatically"),
            Style::new().fg(Color::Yellow),
        );
    }
    if !cfg.disabled_models.is_empty() {
        block.field(
            "Disabled",
            cfg.disabled_models
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if let Some(saved) = cfg
        .orchestrator
        .as_ref()
        .filter(|o| !o.legacy_compat)
        .and_then(|o| o.model.as_ref())
        .map(ToString::to_string)
        .or_else(|| cfg.model.clone())
        .filter(|m| m != &model)
    {
        block.field("Profile model", saved);
    }
    if let Some(preference) = cfg.work_preference() {
        block.field("Work preference", preference.label());
    } else {
        block.field("Routing", "fixed");
    }
    let health = crate::paths::nanopi_home()
        .map(|h| crate::provider::health::snapshot(&h))
        .unwrap_or_default();
    let status = |r: &crate::account::ModelRef, in_pool: bool| -> String {
        let id = r.account_or(account);
        if !r.is_wildcard() {
            if let Some(block) = crate::config::disabled_model(&cfg.disabled_models, id, r.model())
                .or_else(|| health.block(id, r.model()))
            {
                return format!("unavailable: {block}");
            }
        } else if let Some(rule) = cfg
            .disabled_models
            .iter()
            .find(|d| d.is_wildcard() && d.account() == Some(id))
        {
            return format!("unavailable: disabled by profile rule {rule}");
        }
        if in_pool
            && !routing.is_some_and(|route| {
                route
                    .models
                    .iter()
                    .any(|m| r.matches(&m.account, &m.model, account))
            })
            && cfg
                .workers
                .as_ref()
                .and_then(|w| w.project_pool.as_ref())
                .is_some_and(|p| !pool_overlaps_project(r, p, account))
        {
            return "unavailable: excluded by project pool".into();
        }
        let Some(list) = lists.iter().find(|l| l.account == id) else {
            return if id == current.0 && id.starts_with('@') {
                "unverified: implicit account (no discovery snapshot)"
            } else {
                "unavailable: account not configured"
            }
            .into();
        };
        let eligible = |m: &&crate::discovery::ListedModel| {
            m.is_chat()
                && (!r.is_wildcard() || list.is_annotated(m))
                && r.matches(id, &m.id, account)
                && (!in_pool
                    || cfg
                        .workers
                        .as_ref()
                        .is_none_or(|w| w.allows_model(id, &m.id, account)))
        };
        let count = list.models.iter().filter(eligible).count();
        if list
            .models
            .iter()
            .any(|m| m.id == r.model() && !m.is_chat())
        {
            "unavailable for chat: listed as non-chat".into()
        } else if list.diagnostic.is_some() || list.stale {
            format!(
                "unverified: {} ({count} eligible in offline snapshot)",
                if list.diagnostic.is_some() {
                    "last discovery failed"
                } else {
                    "stale cache"
                }
            )
        } else if list.source == Source::Catalogue {
            format!("unverified: offline catalogue only ({count} eligible)")
        } else if count == 0 {
            "unverified: no eligible model advertised in cache".into()
        } else {
            format!("cached discovery: {count} eligible (not live-verified)")
        }
    };
    let workers = cfg.workers.as_ref();
    match workers.and_then(|w| w.pool.as_deref()) {
        None => block.muted(
            "Profile pool",
            if cfg.work_preference().is_some() {
                "inherits orchestrator model"
            } else if workers.is_some() {
                "not set (no profile allowlist)"
            } else {
                "not set (single-endpoint routing)"
            },
        ),
        Some([]) => block.muted("Profile pool", "empty (no listed alternatives)"),
        Some(pool) => {
            block.group("Profile pool");
            for entry in pool {
                block.row(4, &entry.to_string(), Style::default());
                block.row(6, &status(entry, true), STATUS_DIM);
            }
        }
    }
    if let Some(pool) = workers.and_then(|w| w.project_pool.as_ref()) {
        if pool.is_empty() {
            block.muted("Project restriction", "empty (no listed alternatives)");
        } else {
            block.group("Project restriction");
            for entry in pool {
                block.row(4, &entry.to_string(), Style::default());
            }
        }
    }
    if let Some(routing) = routing {
        let ids = routing.ids();
        let inherited = routing.default_is_own();
        let available = ids.contains(&routing.default_id.as_str());
        let default = if inherited {
            "inherits orchestrator model"
        } else {
            &routing.default_id
        };
        block.field("Worker default", default);
        if !available {
            block.row(4, "unavailable (not in runtime roster)", STATUS_DIM);
        }
        if inherited
            && ids.as_slice() == [routing.default_id.as_str()]
            && (model == routing.default_id
                || cfg.named_model().is_some_and(|saved| {
                    saved.to_string() == routing.default_id && cfg.work_preference().is_some()
                }))
        {
            block.muted("Runtime roster", "orchestrator model only (inherited)");
        } else if ids.is_empty() {
            block.muted("Runtime roster", "empty");
        } else {
            block.group("Runtime roster");
            let stats = routing.latency();
            for id in ids {
                block.row(4, id, Style::default());
                if let Some(m) = routing.models.iter().find(|m| m.id == id) {
                    if let Some(reason) =
                        crate::config::disabled_model(&cfg.disabled_models, &m.account, &m.model)
                            .or_else(|| health.block(&m.account, &m.model))
                    {
                        block.row(
                            6,
                            &format!("skipped: {reason}"),
                            Style::new().fg(Color::Yellow),
                        );
                    }
                }
                if let Some(sample) = stats.get(id) {
                    let ms =
                        |t: Option<f64>| t.map_or_else(|| "—".into(), |t| format!("{t:.0} ms"));
                    block.row(
                        6,
                        &format!(
                            "Mean: first text {}, complete {}",
                            ms(sample.mean_visible_ms()),
                            ms(sample.mean_complete_ms())
                        ),
                        STATUS_DIM,
                    );
                }
            }
        }
    }
    block.lines
}

/// A profile reference naming an account the store does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RefProblem {
    /// Which entry: `orchestrator`, `worker default`, `worker pool #N` (1-based).
    pub(super) field: String,
    pub(super) reference: String,
    pub(super) reason: String,
}

impl RefProblem {
    /// One line: `orchestrator: a/m — no account "a" (accounts: x, y)`.
    pub(super) fn summary(&self) -> String {
        format!("{}: {} — {}", self.field, self.reference, self.reason)
    }
}

/// Offline check of the account references in a profile. An explicit
/// account must be in `account_ids` or be the implicit `@<profile>`.
pub(super) fn profile_ref_problems(
    profile: &str,
    cfg: &crate::config::Config,
    account_ids: &[&str],
) -> Vec<RefProblem> {
    let implicit = format!("@{profile}");
    let known = if account_ids.is_empty() {
        "no accounts configured".to_string()
    } else {
        let mut ids = account_ids.to_vec();
        ids.sort_unstable();
        format!("accounts: {}", ids.join(", "))
    };
    let mut out = Vec::new();
    let mut check = |field: String, r: &crate::account::ModelRef| {
        if let Some(id) = r.account() {
            if id != implicit && !account_ids.contains(&id) {
                out.push(RefProblem {
                    field,
                    reference: r.to_string(),
                    reason: format!("no account \"{id}\" ({known})"),
                });
            }
        }
    };
    if let Some(m) = cfg
        .orchestrator
        .as_ref()
        .filter(|o| !o.legacy_compat)
        .and_then(|o| o.model.as_ref())
    {
        check("orchestrator".into(), m);
    }
    if let Some(w) = &cfg.workers {
        if let Some(m) = &w.default {
            check("worker default".into(), m);
        }
        for (i, m) in w.pool.iter().flatten().enumerate() {
            check(format!("worker pool #{}", i + 1), m);
        }
    }
    out
}

pub(super) fn ref_problem_lines(problems: &[RefProblem]) -> Vec<Line<'static>> {
    let red = Style::new().fg(Color::Red);
    let mut lines: Vec<Line<'static>> = problems
        .iter()
        .map(|p| Line::from(Span::styled(format!("✗ {}", p.summary()), red)))
        .collect();
    if !lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "  /profile use will fail. Fix: /profile edit, or /account add <id>",
            red,
        )));
    }
    lines
}
