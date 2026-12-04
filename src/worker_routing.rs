//! A profile's immutable worker roster. Discovery describes models; only
//! the implicit default or the profile/project pool intersection grants permission
//! to route to them.
use std::{collections::BTreeMap, path::Path};

use crate::{
    account::{AccountStore, ModelRef, ResolvedEndpoint},
    config::{Config, RoutingMode, WorkPreference, WorkersSection},
    discovery,
    models::{Tags, Tier},
};

#[derive(Clone, Debug)]
pub struct WorkerModel {
    pub id: String,
    pub account: String,
    pub model: String,
    pub tags: Tags,
    pub context: Option<u32>,
}

#[derive(Clone)]
pub struct WorkerRouting {
    store: AccountStore,
    policy: WorkersSection,
    default_account: String,
    pub mode: RoutingMode,
    pub preference: Option<WorkPreference>,
    pub(crate) home: std::path::PathBuf,
    pub models: Vec<WorkerModel>,
    pub default_id: String,
    /// The current endpoint's model when there is no explicit worker default.
    /// Projects can narrow the pool of alternatives, not disable inheritance.
    implicit_default: Option<(String, String)>,
    /// `[orchestrator] triage_model` (M6, `routing = "triage"` only).
    pub triage_model: Option<ModelRef>,
    /// Test hook: answer triage calls with this provider instead of
    /// resolving `triage_model` against the account store.
    pub(crate) triage_provider: Option<std::sync::Arc<dyn crate::agent::loop_::Provider>>,
    pub(crate) triage_timeout: std::time::Duration,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteRecord {
    pub account: Option<String>,
    pub model: Option<String>,
    pub source: Option<String>,
    pub reason: Option<String>,
}

impl RouteRecord {
    pub fn short_model(&self) -> Option<&str> {
        self.model
            .as_deref()
            .map(|s| s.rsplit('/').next().unwrap_or(s))
    }
}

pub fn model_label(account: &str, model: &str) -> String {
    if account.starts_with('@') {
        model.into()
    } else {
        format!("{account}/{model}")
    }
}

/// Chat-capable discovered models across all accounts. Speech, image,
/// embedding and similar models a gateway lists are dropped here, so they
/// never reach the setup wizard or a wildcard (`account/*`) pool.
pub fn discovered(home: &Path, store: &AccountStore) -> Vec<WorkerModel> {
    discovery::snapshots(home, store, None)
        .unwrap_or_default()
        .iter()
        .flat_map(|list| {
            list.models.iter().filter(|m| m.is_chat()).filter_map(|m| {
                let id = discovery::model_ref(&list.account, &m.id)?.to_string();
                Some(WorkerModel {
                    id,
                    account: list.account.clone(),
                    model: m.id.clone(),
                    tags: list.metadata(m),
                    context: list.context_window(m),
                })
            })
        })
        .collect()
}

impl WorkerRouting {
    pub fn new(
        home: &Path,
        store: AccountStore,
        cfg: &Config,
        parent: &ResolvedEndpoint,
    ) -> Option<Self> {
        let preference = cfg.work_preference();
        let mut policy = match preference {
            Some(_) => cfg.workers.clone().unwrap_or_default(),
            None => cfg.workers.clone()?,
        };
        // Unlike legacy pools, a preference never implicitly opts models in.
        if preference.is_some() {
            policy.pool.get_or_insert_with(Vec::new);
        }
        let default_account = cfg
            .named_model()
            .and_then(ModelRef::account)
            .unwrap_or(&parent.account_id)
            .to_owned();
        let mode = cfg.routing_mode();
        let inherited = if preference.is_some() {
            policy.pool.as_ref().is_some_and(Vec::is_empty)
        } else {
            policy.default.is_none()
        };
        let mut default_id = policy.default.as_ref().filter(|_| !inherited).map_or_else(
            || model_label(&parent.account_id, &parent.model),
            |m| model_label(m.account_or(&default_account), m.model()),
        );
        let mut models = BTreeMap::new();
        let implicit_default = inherited.then(|| (parent.account_id.clone(), parent.model.clone()));
        let mut insert = |mut m: WorkerModel| {
            if implicit_default.as_ref().is_some_and(|(a, model)| *a == m.account && *model == m.model)
                || policy.allows_model(&m.account, &m.model, &default_account)
            {
                apply_tier(&mut m, Some(&policy));
                models.entry(m.id.clone()).or_insert(m);
            }
        };
        for m in discovered(home, &store) {
            if m.tags != Tags::EMPTY || (preference.is_some() && policy.pool.iter().flatten().any(|r| !r.is_wildcard() && r.matches(&m.account, &m.model, &default_account))) {
                insert(m);
            }
        }
        // An exact pin is deliberate opt-in, including opaque/custom models
        // not present in a cache. A wildcard alone never opts them in.
        let pinned = policy
            .pool
            .iter()
            .flatten()
            .chain(policy.default.iter())
            .chain(policy.overrides.iter().flat_map(|o| o.values()));
        for r in pinned.filter(|r| !r.is_wildcard()) {
            let account = r.account_or(&default_account);
            if store.accounts().contains_key(account) || account == parent.account_id {
                // User intent wins, but say so: a tts/image model will fail as a worker.
                let kind = crate::models::capability(r.model());
                if kind != crate::models::ModelKind::Chat {
                    crate::note!(
                        "nanopi: worker pool entry {} looks like a {} model, not a chat model; keeping it because it is listed explicitly",
                        model_label(account, r.model()),
                        kind.as_str()
                    );
                }
                insert(catalogue_model(account, r.model()));
            }
        }
        if default_id == model_label(&parent.account_id, &parent.model) {
            insert(catalogue_model(&parent.account_id, &parent.model));
        }
        if preference.is_some() && !models.contains_key(&default_id) {
            if let Some(first) = models.keys().next() { default_id = first.clone(); }
        }
        Some(Self {
            store,
            policy,
            default_account,
            mode,
            preference,
            home: home.into(),
            models: models.into_values().collect(),
            default_id,
            implicit_default,
            triage_model: cfg.orchestrator.as_ref().and_then(|o| o.triage_model.clone()),
            triage_provider: None,
            triage_timeout: crate::router::TRIAGE_TIMEOUT,
        })
    }

    /// Whether omitting `model` runs the worker on the orchestrator's own
    /// (current) model because no `[workers] default` is configured.
    pub fn default_is_own(&self) -> bool {
        self.implicit_default.is_some()
    }

    /// Whether the roster offers anything besides the default model.
    pub fn has_choice(&self) -> bool {
        self.models.iter().any(|m| m.id != self.default_id)
    }

    pub fn ids(&self) -> Vec<&str> {
        self.models.iter().map(|m| m.id.as_str()).collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn resolve(
        &self,
        parent: &ResolvedEndpoint,
        name: &str,
        role: Option<&str>,
        file: Option<&str>,
        choice: Option<&str>,
        reason: Option<&str>,
        additional: Option<&WorkersSection>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(ResolvedEndpoint, RouteRecord), String> {
        let (model, route) = self.select(name, role, file, choice, reason, additional)?;
        Ok((self.endpoint(parent, model, env)?, route))
    }

    pub(crate) fn select(
        &self,
        name: &str,
        role: Option<&str>,
        file: Option<&str>,
        choice: Option<&str>,
        reason: Option<&str>,
        additional: Option<&WorkersSection>,
    ) -> Result<(&WorkerModel, RouteRecord), String> {
        if matches!(self.preference, Some(WorkPreference::Fast | WorkPreference::HighQuality))
            && !self.pinned(name, role, file)
        {
            let (source, why) = self.preference_route();
            return self.ranked(additional).first().map(|m| (*m, RouteRecord {
                account: Some(m.account.clone()), model: Some(m.model.clone()),
                source: Some(source.into()), reason: Some(why.into()),
            })).ok_or_else(|| "No worker models in the active profile/project pool".into());
        }
        self.select_from(name, role, file, choice, reason, "orchestrator", additional)
    }

    /// Whether a configured override or the agent file decides the model,
    /// so neither the orchestrator nor a triage gets a say.
    pub(crate) fn pinned(&self, name: &str, role: Option<&str>, file: Option<&str>) -> bool {
        file.is_some()
            || self.policy.overrides.as_ref().is_some_and(|m| {
                m.contains_key(name) || role.is_some_and(|r| m.contains_key(r))
            })
    }

    /// The triage's account and model, resolved like any worker endpoint.
    /// Never part of the worker pool: it only answers a routing question.
    pub(crate) fn triage_endpoint(
        &self,
        parent: &ResolvedEndpoint,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<ResolvedEndpoint, String> {
        let Some(r) = self.triage_model.as_ref() else {
            return Ok(parent.clone());
        };
        if r.is_wildcard() { return Err("Triage requires an exact model".into()); }
        let account = r.account_or(&self.default_account);
        // A legacy (implicit) account has no store entry: reuse the
        // parent's connection, as worker routing does.
        if account == parent.account_id && account.starts_with('@') {
            return Ok(ResolvedEndpoint { model: r.model().to_owned(), ..parent.clone() });
        }
        self.store.resolve_model(r, &self.default_account, env)
    }

    /// [`select`](Self::select) with the label recorded for an explicit
    /// choice (`orchestrator` or `triage`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn select_from(
        &self,
        name: &str,
        role: Option<&str>,
        file: Option<&str>,
        choice: Option<&str>,
        reason: Option<&str>,
        chooser: &'static str,
        additional: Option<&WorkersSection>,
    ) -> Result<(&WorkerModel, RouteRecord), String> {
        let pinned = self
            .policy
            .overrides
            .as_ref()
            .and_then(|m| m.get(name).or_else(|| m.get(role?)));
        let (raw, source) = if let Some(m) = pinned {
            (m.to_string(), "override")
        } else if let Some(m) = file {
            (m.to_owned(), "agent_file")
        } else if let Some(m) = choice.filter(|_| self.preference.is_some() || self.mode != RoutingMode::Fixed) {
            (m.to_owned(), chooser)
        } else {
            (self.default_id.clone(), "default")
        };
        let reject = || {
            let ids = self
                .models
                .iter()
                .filter(|m| self.allows(m, additional))
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>();
            format!(
                "Worker model is not available in the pool. Allowed models: {}",
                if ids.is_empty() {
                    "(none)".into()
                } else {
                    ids.join(", ")
                }
            )
        };
        // Match canonical IDs first, then support a bare ID on the profile's
        // orchestrator account (including implicit legacy accounts).
        let m = self
            .models
            .iter()
            .find(|m| m.id == raw)
            .or_else(|| {
                self.models.iter().find(|m| {
                    !raw.contains('/') && m.account == self.default_account && m.model == raw
                })
            })
            .filter(|m| self.allows(m, additional))
            .ok_or_else(reject)?;
        Ok((
            m,
            RouteRecord {
                account: Some(m.account.clone()),
                model: Some(m.model.clone()),
                source: Some(source.into()),
                reason: (source == chooser && choice.is_some())
                    .then_some(reason)
                    .flatten()
                    .map(str::to_owned),
            },
        ))
    }

    pub(crate) fn preference_route(&self) -> (&'static str, &'static str) {
        match self.preference {
            Some(WorkPreference::HighQuality) => ("high_quality", "High Quality: curated Frontier models first"),
            Some(WorkPreference::Fast) => ("fast", "Fast: measured completion latency first"),
            _ => ("default", "Profile worker roster"),
        }
    }

    /// Profile preference order within the effective roster. Fast uses a
    /// single snapshot per dispatch; measured models beat unknowns, with
    /// exact qualified IDs breaking ties (and defining cold-start order).
    pub(crate) fn ranked(&self, additional: Option<&WorkersSection>) -> Vec<&WorkerModel> {
        let mut candidates: Vec<_> = self.models.iter().filter(|m| self.allows(m, additional)).collect();
        match self.preference {
            Some(WorkPreference::Fast) => {
                let stats = self.latency();
                let latency = |m: &WorkerModel| stats.get(&m.id).and_then(|s| s.mean_complete_us()).unwrap_or(f64::INFINITY);
                candidates.sort_by(|a, b| latency(a).total_cmp(&latency(b)).then_with(|| a.id.cmp(&b.id)));
            }
            Some(WorkPreference::HighQuality) => {
                candidates.sort_by_key(|m| (!crate::models::is_frontier(&m.model), m.id.as_str()));
            }
            _ => candidates.sort_by_key(|m| (m.id != self.default_id, m.id.as_str())),
        }
        candidates
    }

    pub(crate) fn metadata(&self, account: &str, model: &str) -> Option<&WorkerModel> {
        self.models.iter().find(|m| m.account == account && m.model == model)
    }

    pub(crate) fn latency(&self) -> BTreeMap<String, crate::provider::latency::Stats> {
        crate::provider::latency::snapshot(&self.home)
    }

    pub(crate) fn may_fallback(&self, primary: &WorkerModel, next: &WorkerModel) -> bool {
        self.policy.fallback_cross_account() || primary.account == next.account
    }

    pub(crate) fn fallbacks<'a>(
        &'a self,
        primary: &WorkerModel,
        additional: Option<&WorkersSection>,
    ) -> Vec<&'a WorkerModel> {
        self.policy.fallback.iter().flatten().filter(|r| !r.is_wildcard())
            .filter_map(|r| self.metadata(r.account_or(&self.default_account), r.model()))
            .filter(|m| self.allows(m, additional)
                && self.may_fallback(primary, m))
            .collect()
    }

    pub(crate) fn resume(
        &self,
        parent: &ResolvedEndpoint,
        account: &str,
        model: &str,
        additional: Option<&WorkersSection>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<ResolvedEndpoint, String> {
        let m = self
            .models
            .iter()
            .find(|m| m.account == account && m.model == model && self.allows(m, additional))
            .ok_or("The original worker route is no longer in the active pool")?;
        self.endpoint(parent, m, env)
    }

    pub(crate) fn endpoint(
        &self,
        parent: &ResolvedEndpoint,
        m: &WorkerModel,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<ResolvedEndpoint, String> {
        if parent.account_id == m.account && (m.model == parent.model || m.account.starts_with('@')) {
            Ok(ResolvedEndpoint {
                model: m.model.clone(),
                ..parent.clone()
            })
        } else {
            let r = discovery::model_ref(&m.account, &m.model)
                .ok_or("Invalid worker model reference")?;
            self.store.resolve_model(&r, &self.default_account, env)
        }
    }

    pub(crate) fn allows(&self, m: &WorkerModel, additional: Option<&WorkersSection>) -> bool {
        if self.implicit_default.as_ref().is_some_and(|(a, model)| *a == m.account && *model == m.model) {
            return true;
        }
        self.policy.allows_model(&m.account, &m.model, &self.default_account)
            && additional.is_none_or(|w| w.allows_model(&m.account, &m.model, &self.default_account))
    }
}

#[cfg(test)]
impl WorkerRouting {
    pub(crate) fn policy_overrides_for_test(&mut self, name: &str, model: &str) {
        self.policy.overrides.get_or_insert_with(Default::default).insert(name.into(), model.parse().unwrap());
    }
}

pub(crate) fn apply_tier(m: &mut WorkerModel, workers: Option<&WorkersSection>) {
    if let Some(tier) = workers.and_then(|w| w.tiers.as_ref()).and_then(|t| t.get(&m.id)) {
        m.tags.tier = Some(*tier);
    }
}

pub(crate) fn catalogue_model(account: &str, model: &str) -> WorkerModel {
    WorkerModel {
        id: model_label(account, model),
        account: account.into(),
        model: model.into(),
        tags: crate::models::lookup(model).map_or(Tags::EMPTY, |m| m.metadata),
        context: crate::models::context_window(model),
    }
}

pub fn describe(m: &WorkerModel) -> String {
    let tier = if crate::models::is_frontier(&m.model) { "frontier" } else {
        match m.tags.tier {
            Some(Tier::Small) => "small",
            Some(Tier::Mid) => "mid",
            _ => "non-frontier",
        }
    };
    let score = |v: Option<u8>| v.map_or("–".into(), |v| v.to_string());
    let short = m.context.map_or("–".into(), |n| {
        if n >= 1000 {
            format!("{}k", n / 1000)
        } else {
            n.to_string()
        }
    });
    let mut notes = Vec::new();
    for (v, label) in [
        (m.tags.vision, "vision"),
        (m.tags.tools, "tools"),
        (m.tags.reasoning, "reasoning"),
    ] {
        match v {
            Some(true) => notes.push(label.into()),
            Some(false) => notes.push(format!("no {label}")),
            None => {}
        }
    }
    notes.extend(m.tags.tags.unwrap_or_default().iter().take(4).map(|s| {
        s.chars()
            .filter(|c| !c.is_control() && *c != '|')
            .take(32)
            .collect()
    }));
    format!(
        "{tier} | {} | {} | {short} | {}",
        score(m.tags.cost),
        score(m.tags.speed),
        notes.join(", ")
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fixture() -> (tempfile::TempDir, AccountStore, Config, ResolvedEndpoint) {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("accounts.toml"),
            r#"
[accounts.alpha]
base_url = 'http://127.0.0.1:11/v1'
vendor = 'openai'
key_env = 'ALPHA_TEST_TOKEN'
[accounts.beta]
base_url = 'http://127.0.0.1:12/v1'
vendor = 'anthropic'
key_env = 'BETA_TEST_TOKEN'
"#,
        )
        .unwrap();
        let store = AccountStore::load_in(home.path()).unwrap();
        let cfg = toml::from_str(
            r#"
[orchestrator]
model = 'alpha/gpt-5.4'
[workers]
default = 'alpha/gpt-5.4'
pool = ['alpha/gpt-5.4', 'beta/org/custom', 'beta/claude-sonnet-4-5']
[workers.overrides]
verifier = 'beta/claude-sonnet-4-5'
"#,
        )
        .unwrap();
        let ep = store
            .resolve_profile("default", &cfg, key, Default::default())
            .unwrap();
        (home, store, cfg, ep)
    }

    pub(crate) fn key(name: &str) -> Option<String> {
        match name {
            "ALPHA_TEST_TOKEN" => Some("fixture-alpha".into()),
            "BETA_TEST_TOKEN" => Some("fixture-beta".into()),
            _ => None,
        }
    }

    #[test]
    fn precedence_pool_and_fixed_routing() {
        let (home, store, mut cfg, ep) = fixture();
        let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
        let choose = |name, role, file, choice| {
            r.resolve(&ep, name, role, file, choice, Some("audit"), None, key)
        };
        for (name, role, file, choice, expected, source) in [
            (
                "verifier",
                None,
                Some("beta/org/custom"),
                Some("gpt-5.4"),
                "claude-sonnet-4-5",
                "override",
            ),
            (
                "agent",
                Some("verifier"),
                None,
                None,
                "claude-sonnet-4-5",
                "override",
            ),
            (
                "agent",
                None,
                Some("beta/org/custom"),
                Some("gpt-5.4"),
                "org/custom",
                "agent_file",
            ),
            (
                "agent",
                None,
                None,
                Some("beta/org/custom"),
                "org/custom",
                "orchestrator",
            ),
            (
                "agent",
                None,
                None,
                Some("gpt-5.4"),
                "gpt-5.4",
                "orchestrator",
            ),
            ("agent", None, None, None, "gpt-5.4", "default"),
        ] {
            let (selected, route) = choose(name, role, file, choice).unwrap();
            assert_eq!(selected.model, expected);
            assert_eq!(route.source.as_deref(), Some(source));
            assert_eq!(
                route.reason.as_deref(),
                (source == "orchestrator").then_some("audit")
            );
            assert_eq!(
                selected.api_key,
                if selected.account_id == "beta" {
                    "fixture-beta"
                } else {
                    "fixture-alpha"
                }
            );
        }
        let err = choose("agent", None, None, Some("beta/outside")).unwrap_err();
        assert!(err.contains("alpha/gpt-5.4, beta/claude-sonnet-4-5, beta/org/custom"));
        assert!(!err.contains("outside"));
        cfg.orchestrator.as_mut().unwrap().routing = Some(RoutingMode::Fixed);
        let fixed = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        let (e, route) = fixed
            .resolve(
                &ep,
                "agent",
                None,
                None,
                Some("beta/org/custom"),
                None,
                None,
                key,
            )
            .unwrap();
        assert_eq!(e.model, "gpt-5.4");
        assert_eq!(route.source.as_deref(), Some("default"));
    }

    #[test]
    fn implicit_default_is_orchestrator_model_even_outside_pool() {
        let (home, store, mut cfg, ep) = fixture();
        let w = cfg.workers.as_mut().unwrap();
        w.default = None;
        w.pool = Some(vec!["beta/claude-sonnet-4-5".parse().unwrap()]);
        let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
        assert!(r.default_is_own() && r.has_choice());
        assert_eq!(r.default_id, "alpha/gpt-5.4");
        assert_eq!(r.ids(), ["alpha/gpt-5.4", "beta/claude-sonnet-4-5"]);
        let (e, route) = r.resolve(&ep, "agent", None, None, None, None, None, key).unwrap();
        assert_eq!((e.account_id.as_str(), e.model.as_str(), route.source.as_deref()), ("alpha", "gpt-5.4", Some("default")));
        // The orchestrator may still pick a pool model, and its own model explicitly.
        let (e, _) = r.resolve(&ep, "agent", None, None, Some("beta/claude-sonnet-4-5"), None, None, key).unwrap();
        assert_eq!(e.api_key, "fixture-beta");
        assert!(r.resolve(&ep, "agent", None, None, Some("alpha/gpt-5.4"), None, None, key).is_ok());
        // A project pool narrows the alternatives, not the implicit default.
        let project: Config = toml::from_str("[workers]\npool=['beta/org/custom']").unwrap();
        assert!(r.resolve(&ep, "agent", None, None, None, None, project.workers.as_ref(), key).is_ok());
        assert!(r.resolve(&ep, "agent", None, None, Some("beta/claude-sonnet-4-5"), None, project.workers.as_ref(), key).is_err());
        // Empty pool: only the orchestrator model; nothing to choose.
        cfg.workers.as_mut().unwrap().pool = Some(vec![]);
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        assert_eq!(r.ids(), ["alpha/gpt-5.4"]);
        assert!(!r.has_choice());
        assert!(r.resolve(&ep, "agent", None, None, None, None, None, key).is_ok());
    }

    #[test]
    fn implicit_default_follows_model_switch_but_explicit_default_wins() {
        let (home, store, mut cfg, ep) = fixture();
        cfg.workers.as_mut().unwrap().default = None;
        cfg.workers.as_mut().unwrap().pool = Some(vec![]);
        // `/model beta/claude-sonnet-4-5` rebuilds routing with the new parent.
        let switched = store.resolve_model(&"beta/claude-sonnet-4-5".parse().unwrap(), "alpha", key).unwrap();
        let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &switched).unwrap();
        assert_eq!(r.default_id, "beta/claude-sonnet-4-5");
        assert_eq!(r.ids(), ["beta/claude-sonnet-4-5"]);
        let (e, _) = r.resolve(&switched, "agent", None, None, None, None, None, key).unwrap();
        assert_eq!((e.account_id.as_str(), e.model.as_str(), e.api_key.as_str()), ("beta", "claude-sonnet-4-5", "fixture-beta"));
        // A raw provider id on the current account (no store entry needed).
        let raw = ResolvedEndpoint { model: "org/opaque".into(), ..ep.clone() };
        let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &raw).unwrap();
        let (e, _) = r.resolve(&raw, "agent", None, None, None, None, None, key).unwrap();
        assert_eq!((e.model.as_str(), e.api_key.as_str()), ("org/opaque", "fixture-alpha"));
        // Back-compat: a hand-written default still decides, whatever the parent.
        let w = cfg.workers.as_mut().unwrap();
        w.default = Some("beta/org/custom".parse().unwrap());
        w.pool = None;
        let r = WorkerRouting::new(home.path(), store, &cfg, &switched).unwrap();
        assert!(!r.default_is_own());
        assert_eq!(r.default_id, "beta/org/custom");
        let (e, route) = r.resolve(&switched, "agent", None, None, None, None, None, key).unwrap();
        assert_eq!((e.model.as_str(), route.source.as_deref()), ("org/custom", Some("default")));
    }

    #[test]
    fn triage_endpoint_resolves_named_account_and_ignores_wildcards() {
        let (home, store, mut cfg, ep) = fixture();
        cfg.orchestrator.as_mut().unwrap().triage_model = Some("beta/org/router".parse().unwrap());
        let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
        let triage = r.triage_endpoint(&ep, key).unwrap();
        assert_eq!((triage.account_id.as_str(), triage.model.as_str(), triage.api_key.as_str()), ("beta", "org/router", "fixture-beta"));
        // The triage only advises; it is never added to the worker pool.
        assert!(!r.ids().contains(&"beta/org/router"));
        cfg.orchestrator.as_mut().unwrap().triage_model = Some("beta/*".parse().unwrap());
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        assert!(r.triage_endpoint(&ep, key).is_err());
    }

    #[test]
    fn project_restriction_intersects_and_wildcard_needs_tags_or_exact_pin() {
        let (home, store, mut cfg, ep) = fixture();
        let w = cfg.workers.as_mut().unwrap();
        w.pool = Some(vec!["alpha/*".parse().unwrap(), "beta/*".parse().unwrap()]);
        w.project_pool = Some(vec!["beta/*".parse().unwrap()]);
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        assert!(r.ids().contains(&"beta/claude-sonnet-4-5"));
        assert!(!r.ids().contains(&"beta/org/custom"));
        let other: Config = toml::from_str("[workers]\npool=['alpha/*']").unwrap();
        let err = r
            .resolve(
                &ep,
                "agent",
                None,
                None,
                Some("beta/claude-sonnet-4-5"),
                None,
                other.workers.as_ref(),
                key,
            )
            .unwrap_err();
        assert!(err.ends_with("(none)"));
    }

    #[test]
    fn wildcard_pool_excludes_non_chat_but_explicit_pin_wins() {
        let (home, store, mut cfg, ep) = fixture();
        let alpha = &store.accounts()["alpha"];
        discovery::seed_cache(home.path(), "alpha", alpha, &[
            "gpt-5.4", "openai/gpt-5", "tts-1", "gpt-image-1", "openai/high/1024-x-1024/gpt-image-1",
            "text-embedding-3-small", "whisper-1",
        ]);
        let all = discovered(home.path(), &store);
        assert!(all.iter().all(|m| crate::models::is_chat_model(&m.model)));
        // Prefixed id gets catalogue tags, so the wildcard picks it up.
        assert!(all.iter().any(|m| m.id == "alpha/openai/gpt-5" && m.tags != Tags::EMPTY));
        let w = cfg.workers.as_mut().unwrap();
        w.pool = Some(vec!["alpha/*".parse().unwrap(), "alpha/whisper-1".parse().unwrap()]);
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        let ids = r.ids();
        assert!(ids.contains(&"alpha/gpt-5.4") && ids.contains(&"alpha/openai/gpt-5"));
        for hidden in ["alpha/tts-1", "alpha/gpt-image-1", "alpha/text-embedding-3-small"] {
            assert!(!ids.contains(&hidden), "{hidden} leaked into {ids:?}");
        }
        assert!(ids.contains(&"alpha/whisper-1"), "explicit pin is honoured");
    }
}
