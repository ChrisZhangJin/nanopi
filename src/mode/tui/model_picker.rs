use super::*;

/// Bare `/model`: picker over every account's discovered (cached) models.
pub(super) async fn open_model_picker(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    let mut items = Vec::new();
    // Snapshot first: the Agent is out of its slot during a turn, and
    // the picker only needs the current model and endpoint to mark it.
    let (current, base_url) = match agent_slot.lock().await.as_ref() {
        Some(a) => (a.model.clone(), a.base_url.clone()),
        None => match &app.session_conn {
            Some((model, url, _)) => (model.clone(), url.clone()),
            None => {
                return command_lines(term, ["model: wait for the current turn to finish".into()])
            }
        },
    };
    if let Some(home) = crate::paths::nanopi_home() {
        let health = crate::provider::health::snapshot(&home);
        let latency = crate::provider::latency::snapshot(&home);
        match crate::account::AccountStore::load_in(&home) {
            Ok(store) => {
                for (id, account) in store.accounts() {
                    let list = crate::discovery::snapshot(&home, id, account);
                    for m in &list.models {
                        // Globally switched-off accounts/models are hidden (even the
                        // current one); typing the id still hits the disabled check.
                        if !picker_lists(account, &m.id) {
                            continue;
                        }
                        // Speech/image/embedding ids can't drive a chat; still reachable by typing the id.
                        if !m.is_chat() && !(id == &app.account_id && m.id == current) {
                            continue;
                        }
                        let Some(reference) = crate::discovery::model_ref(id, &m.id) else {
                            continue;
                        };
                        let ctx = list
                            .context_window(m)
                            .map(crate::models::fmt_tokens)
                            .unwrap_or_else(|| "?".into());
                        let marker = if id == &app.account_id && m.id == current {
                            " · current"
                        } else {
                            ""
                        };
                        let unavailable = health
                            .block(id, &m.id)
                            .map(|_| " · temporarily unavailable")
                            .unwrap_or_default();
                        let label = reference.to_string();
                        let metrics = crate::models::latency_label(
                            list.metadata(m),
                            latency.get(&label).and_then(|x| x.mean_complete_ms()),
                        );
                        items.push(MenuItem::new(
                            label,
                            format!(
                                "{metrics}{marker}{unavailable} · {ctx} ctx · {}",
                                list.source.as_str()
                            ),
                            ModelChoice::Named(reference),
                        ));
                    }
                }
            }
            Err(e) => command_lines(term, [format!("model: {e}")])?,
        }
    }
    // Keep the legacy/CLI account usable even with no named accounts.
    if app.account_id.starts_with('@') {
        let vendor =
            crate::vendor::pick_vendor(app.cfg_provider.as_deref(), Some(&base_url), &current);
        let mut active = crate::models::models_for_vendor(vendor.id());
        if !active.iter().any(|m| m.id == current) {
            let metrics = crate::models::latency_label(
                crate::models::lookup(&current).map_or(crate::models::Tags::EMPTY, |m| m.metadata),
                None,
            );
            items.push(MenuItem::new(
                &current,
                format!("{metrics} · current"),
                ModelChoice::Current(current.clone()),
            ));
        }
        items.extend(active.drain(..).map(|m| {
            MenuItem::new(
                m.id,
                format!(
                    "{}{} · {} ctx",
                    crate::models::latency_label(m.metadata, None),
                    if m.id == current { " · current" } else { "" },
                    crate::models::fmt_tokens(m.context_window)
                ),
                ModelChoice::Current(m.id.to_owned()),
            )
        }));
    }
    app.model_picker = Some(MenuState::new(items).with_free_text());
    Ok(())
}

/// Whether bare `/model` lists `model` of `account`: not switched off globally.
fn picker_lists(account: &crate::account::Account, model: &str) -> bool {
    crate::account_gate::disabled_reason(account, model).is_none()
}

/// `/model refresh [account]`: force a discovery refresh so the picker that
/// follows reads fresh listings from the cache.
pub(super) async fn refresh_models(term: &mut Term, id: Option<&str>) -> Result<()> {
    use crate::{account::AccountStore, discovery};
    let result: std::result::Result<Vec<String>, String> = async {
        let home = crate::paths::nanopi_home().ok_or("cannot resolve ~/.nanopi")?;
        let store = AccountStore::load_in(&home)?;
        let lists = discovery::refresh_accounts(&home, &store, id, true).await?;
        if lists.is_empty() {
            return Ok(vec!["model refresh: no accounts configured".into()]);
        }
        Ok(lists
            .iter()
            .map(|l| match &l.diagnostic {
                Some(note) => format!(
                    "[refreshed {} · {} · {} models · {note}]",
                    l.account,
                    l.source.as_str(),
                    l.models.len()
                ),
                None => format!(
                    "[refreshed {} · {} · {} models]",
                    l.account,
                    l.source.as_str(),
                    l.models.len()
                ),
            })
            .collect())
    }
    .await;
    command_lines(
        term,
        result.unwrap_or_else(|e| vec![format!("model refresh: {e}")]),
    )
}

pub(super) fn picked_endpoint(
    choice: ModelChoice,
    app: &App,
    a: &Agent,
) -> std::result::Result<crate::account::ResolvedEndpoint, String> {
    use crate::account::{AccountStore, ModelRef, ResolvedEndpoint};
    let current = |model: String| {
        if model.is_empty()
            || model == "*"
            || model.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err("expected a model id or account/model".into());
        }
        Ok(ResolvedEndpoint {
            account_id: app.account_id.clone(),
            model,
            base_url: a.base_url.clone(),
            api_key: a.api_key.clone(),
            api_kind: app.api_kind.map(|k| match k {
                crate::provider::ApiKind::Openai => "openai".into(),
                crate::provider::ApiKind::Anthropic => "anthropic".into(),
            }),
            provider: app.cfg_provider.clone(),
            inline_think_tags: app.inline_think_tags,
            legacy_inline_key: false,
        })
    };
    let (reference, store) = match choice {
        ModelChoice::Current(model) => return current(model),
        ModelChoice::Named(reference) => {
            let home = crate::paths::nanopi_home().ok_or("cannot resolve ~/.nanopi")?;
            (reference, AccountStore::load_in(&home)?)
        }
        ModelChoice::Raw(model) => {
            let Some((first, _)) = model.split_once('/') else {
                return current(model);
            };
            let Some(home) = crate::paths::nanopi_home() else {
                return current(model);
            };
            let store = AccountStore::load_in(&home)?;
            // An unrecognized prefix is a raw provider ID (e.g. org/model).
            if !store.accounts().contains_key(first) {
                return current(model);
            }
            (model.parse::<ModelRef>()?, store)
        }
    };
    let mut ep = store.resolve_model(&reference, &app.account_id, |k| std::env::var(k).ok())?;
    // Globally disabled accounts/models (accounts.toml) cannot be switched
    // to, through the shared On/Off candidate filter.
    let home = crate::paths::nanopi_home().ok_or("cannot resolve ~/.nanopi")?;
    if let Some(why) = crate::profile::link::disabled_in(&home, &ep.account_id, &ep.model) {
        return Err(format!(
            "{}: {why} in accounts.toml",
            crate::worker_routing::model_label(&ep.account_id, &ep.model)
        ));
    }
    ep.inline_think_tags = app.inline_think_tags;
    Ok(ep)
}

pub(super) struct ModelProbe {
    pub(super) endpoint: crate::account::ResolvedEndpoint,
    pub(super) task: tokio::task::JoinHandle<std::result::Result<(), String>>,
}

impl ModelProbe {
    pub(super) fn start(endpoint: crate::account::ResolvedEndpoint) -> Self {
        let target = endpoint.clone();
        let task = tokio::spawn(async move { crate::provider::probe::model(&target).await });
        Self { endpoint, task }
    }
}

impl Drop for ModelProbe {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) fn model_probe_label(endpoint: &crate::account::ResolvedEndpoint) -> String {
    fit_width(
        &agents_strip::sanitize(&crate::worker_routing::model_label(
            &endpoint.account_id,
            &endpoint.model,
        )),
        80,
    )
}

pub(super) async fn apply_ready_model_probe(
    app: &mut App,
    agent: &mut Agent,
) -> Option<(String, std::result::Result<(), String>)> {
    if app.status == Status::Streaming
        || compacting(app)
        || !app
            .model_probe
            .as_ref()
            .is_some_and(|p| p.task.is_finished())
    {
        return None;
    }
    let mut probe = app.model_probe.take()?;
    let label = model_probe_label(&probe.endpoint);
    // No network wait here: the task is finished and only the most recent
    // selection is still in the slot.
    let outcome = (&mut probe.task)
        .await
        .unwrap_or_else(|_| Err("probe stopped".into()));
    if outcome.is_ok() {
        swap_endpoint(app, agent, &probe.endpoint);
        retarget_worker_routing(app, Some(agent), Some(&probe.endpoint));
    }
    Some((label, outcome))
}

pub(super) async fn finish_model_probe(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    if !app
        .model_probe
        .as_ref()
        .is_some_and(|p| p.task.is_finished())
    {
        return Ok(());
    }
    let mut slot = agent_slot.lock().await;
    let Some(agent) = slot.as_mut() else {
        return Ok(());
    };
    match apply_ready_model_probe(app, agent).await {
        Some((label, Ok(()))) => command_lines(term, [format!("[probe passed · session model → {label}] Use /profile edit to change the saved profile.")])?,
        Some((label, Err(reason))) => goal_line(term, &format!("[probe failed · {label}: {reason}] Current model unchanged."), Color::Yellow)?,
        None => return Ok(()),
    }
    redraw(term, app)
}

pub(super) fn session_provider(
    app: &App,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Box<dyn crate::agent::loop_::Provider> {
    let vendor = crate::vendor::pick_vendor(app.cfg_provider.as_deref(), Some(base_url), model);
    let prompt_cache = crate::account::prompt_cache_override(
        crate::paths::nanopi_home().as_deref(),
        &app.account_id,
    );
    let provider = crate::provider::build(
        app.api_kind,
        base_url,
        api_key,
        model,
        Some(vendor),
        app.inline_think_tags,
        prompt_cache,
    );
    crate::provider::latency::wrap(
        provider,
        crate::paths::nanopi_home(),
        &app.account_id,
        model,
    )
}

pub(super) fn swap_endpoint(app: &mut App, a: &mut Agent, ep: &crate::account::ResolvedEndpoint) {
    app.model_probe = None; // profile/endpoint changes supersede pending probes
    if a.model != ep.model || app.account_id != ep.account_id {
        let qualify = |account: &str, model: &str| {
            if account.starts_with('@') {
                model.into()
            } else {
                format!("{account}/{model}")
            }
        };
        let _ = crate::session::append_entry(
            &a.session_path,
            &crate::session::SessionEntry::ModelChange {
                timestamp: crate::util::time::now_iso8601(),
                from: qualify(&app.account_id, &a.model),
                to: qualify(&ep.account_id, &ep.model),
            },
        );
    }
    app.api_kind = crate::provider::ApiKind::from_config_opt(ep.api_kind.as_deref());
    app.cfg_provider = ep.provider.clone();
    app.inline_think_tags = ep.inline_think_tags;
    let old_account = std::mem::replace(&mut app.account_id, ep.account_id.clone());
    let provider = session_provider(app, &ep.base_url, &ep.api_key, &ep.model);
    let old_provider = std::mem::replace(&mut a.provider, provider);
    a.compact_gate.arm_model_switch(
        (&old_account, &a.model),
        (&ep.account_id, &ep.model),
        old_provider,
        &a.context,
    );
    a.model = ep.model.clone();
    a.base_url = ep.base_url.clone();
    a.api_key = ep.api_key.clone();
    app.model = ep.model.clone();
    // A different account/model starts a fresh footer segment; earlier
    // ones stay in the ledger for `/usage`.
    a.main_usage.select(&app.account_id, &a.model);
    app.endpoint_usage = a.main_usage.current().clone();
    app.set_footer_vendor(ep.vendor(), &ep.base_url);
    // A session-only selection never rewrites profile settings.
}

pub(super) fn refresh_worker_routing(
    home: &std::path::Path,
    cfg: &crate::config::Config,
    ep: &crate::account::ResolvedEndpoint,
) {
    let store = crate::account::AccountStore::load_in(home).unwrap_or_default();
    crate::tool::agent::update_launch_spec(|s| {
        s.configure(home, store, cfg, ep.clone());
        let limits = cfg.agent.resolve();
        s.limits.max_turns = limits.max_turns;
        s.limits.token_budget = limits.token_budget;
        s.limits.timeout = std::time::Duration::from_secs(limits.timeout_secs);
    });
}

#[cfg(test)]
mod picker_tests {
    use super::picker_lists;
    use crate::account::{Account, ModelSettings};
    use crate::models::{latency_label, Tags};

    #[test]
    fn off_accounts_and_models_are_hidden() {
        let mut a = Account {
            base_url: "https://a.example/v1".into(),
            ..Default::default()
        };
        a.models.insert(
            "off".into(),
            ModelSettings {
                enabled: Some(false),
                ..Default::default()
            },
        );
        a.models.insert(
            "on".into(),
            ModelSettings {
                enabled: Some(true),
                ..Default::default()
            },
        );
        assert!(picker_lists(&a, "on"));
        assert!(picker_lists(&a, "unlisted"));
        assert!(!picker_lists(&a, "off"));
        a.enabled = Some(false);
        assert!(!picker_lists(&a, "on"));
        assert!(!picker_lists(&a, "unlisted"));
    }

    #[test]
    fn picker_labels_carry_latency_but_no_frontier_tier() {
        let fast = Tags {
            speed: Some(4),
            ..Tags::EMPTY
        };
        for (tags, ms, want) in [
            (Tags::EMPTY, Some(42.0), "avg complete 42 ms"),
            (fast, None, "catalogue speed 4/5"),
            (Tags::EMPTY, None, "Unknown latency"),
        ] {
            let s = latency_label(tags, ms);
            assert_eq!(s, want);
            assert!(!s.contains("rontier"), "{s}");
        }
    }
}
