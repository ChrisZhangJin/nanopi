//! A profile's immutable worker roster. Discovery describes models; only
//! the implicit default or the profile/project pool intersection grants permission
//! to route to them.
use std::{collections::BTreeMap, path::Path};

use crate::{
    account::{AccountStore, ModelRef, ResolvedEndpoint},
    config::{Config, DecisionService, WorkPreference, WorkersSection},
    discovery,
    feedback::Difficulty,
    models::{Tags, Tier},
};

#[derive(Clone, Debug)]
pub struct WorkerModel {
    pub id: String,
    pub account: String,
    pub model: String,
    pub tags: Tags,
    pub context: Option<u32>,
    /// The hardest task this model takes: curated frontier models `hard`,
    /// every other model `medium`, unless `[workers.max_difficulty]` names
    /// its exact qualified id.
    pub max_difficulty: Difficulty,
}

/// Default ceiling of a model before any profile override.
pub fn default_max_difficulty(model: &str) -> Difficulty {
    if crate::models::is_frontier(model) { Difficulty::Hard } else { Difficulty::Medium }
}

/// The refusal for a task harder than every eligible model takes. `best`
/// is the highest difficulty some eligible model takes; `None` means no
/// model is available at all (a plain error, nothing to split for).
pub fn difficulty_error(task: Difficulty, steps: usize, best: Option<Difficulty>) -> String {
    match best {
        Some(best) => format!(
            "No eligible worker model takes a {} task ({steps} plan steps). The highest difficulty \
             available now is {} (at most {} steps per agent). Split the work into smaller tasks of \
             at most {} steps each and dispatch them as a chain (one after another) or in parallel.",
            task.as_str(), best.as_str(), best.max_steps(), best.max_steps()
        ),
        None => "No worker models are available in the active profile/project pool".into(),
    }
}

/// The refusal for an explicitly chosen model (inline `model`, override or
/// agent file) below the task's difficulty.
pub fn pinned_difficulty_error(id: &str, max: Difficulty, task: Difficulty, steps: usize) -> String {
    format!(
        "Worker model {id} takes at most {} tasks (up to {} plan steps), but this task is {} \
         ({steps} steps). Split the work into tasks of at most {} steps and dispatch them as a \
         chain (one after another) or in parallel, or pin a model that takes {} tasks.",
        max.as_str(), max.max_steps(), task.as_str(), max.max_steps(), task.as_str()
    )
}

#[derive(Clone)]
pub struct WorkerRouting {
    store: AccountStore,
    policy: WorkersSection,
    default_account: String,
    pub preference: Option<WorkPreference>,
    pub(crate) home: std::path::PathBuf,
    pub models: Vec<WorkerModel>,
    pub default_id: String,
    /// The current endpoint's model when there is no explicit worker default.
    /// Projects can narrow the pool of alternatives, not disable inheritance.
    implicit_default: Option<(String, String)>,
    /// `[orchestrator.decision]`: the SystemOne service Auto may consult.
    /// Only answers a routing question; never part of `models`.
    pub decision: Option<DecisionService>,
    /// Uniform index in `0..n` (`n > 0`). A test hook; random otherwise.
    pub(crate) pick: fn(usize) -> usize,
}

/// A uniformly random index in `0..n` (`n > 0`). Not cryptographic: it only
/// spreads Auto dispatches across equally eligible workers.
pub(crate) fn random_index(n: usize) -> usize {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    assert!(n > 0, "random_index needs a non-empty range");
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    (h.finish() % n as u64) as usize
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteRecord {
    pub account: Option<String>,
    pub model: Option<String>,
    pub source: Option<String>,
    pub reason: Option<String>,
    /// SystemOne `x_systemone.decision_id` for Auto routes it decided; kept
    /// across failover attempts so outcomes can be attributed later.
    pub decision_id: Option<String>,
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
                    max_difficulty: default_max_difficulty(&m.id),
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
                apply_profile_metadata(&mut m, Some(&policy));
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
            preference,
            home: home.into(),
            models: models.into_values().collect(),
            default_id,
            implicit_default,
            decision: cfg.decision_service().cloned(),
            pick: random_index,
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

    pub fn resolve(
        &self,
        parent: &ResolvedEndpoint,
        difficulty: Difficulty,
        name: &str,
        role: Option<&str>,
        file: Option<&str>,
        additional: Option<&WorkersSection>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(ResolvedEndpoint, RouteRecord), String> {
        let (model, route) = self.select(difficulty, name, role, file, additional)?;
        Ok((self.endpoint(parent, model, env)?, route))
    }

    /// The configured route without dispatch-time guards: an override or
    /// agent-file pin, else the profile preference (Auto picks uniformly
    /// at random among models that take `difficulty`), else the fixed
    /// default. A pin or default below `difficulty` is refused.
    pub(crate) fn select(
        &self,
        difficulty: Difficulty,
        name: &str,
        role: Option<&str>,
        file: Option<&str>,
        additional: Option<&WorkersSection>,
    ) -> Result<(&WorkerModel, RouteRecord), String> {
        if self.preference.is_some() && !self.pinned(name, role, file) {
            let (source, why) = self.preference_route();
            let ranked = self.rank_with_latency(additional, difficulty).0;
            let m = match self.preference {
                Some(WorkPreference::Auto) if !ranked.is_empty() => ranked[(self.pick)(ranked.len())],
                _ => *ranked.first().ok_or_else(|| {
                    difficulty_error(difficulty, difficulty.max_steps(), self.highest_difficulty(additional, |_| true))
                })?,
            };
            return Ok((m, RouteRecord {
                account: Some(m.account.clone()), model: Some(m.model.clone()),
                source: Some(source.into()), reason: Some(why.into()), ..Default::default()
            }));
        }
        let pinned = self
            .policy
            .overrides
            .as_ref()
            .and_then(|m| m.get(name).or_else(|| m.get(role?)));
        let (raw, source) = if let Some(m) = pinned {
            (m.to_string(), "override")
        } else if let Some(m) = file {
            (m.to_owned(), "agent_file")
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
        if m.max_difficulty < difficulty {
            return Err(if source == "default" {
                difficulty_error(difficulty, difficulty.max_steps(), Some(m.max_difficulty))
            } else {
                pinned_difficulty_error(&m.id, m.max_difficulty, difficulty, difficulty.max_steps())
            });
        }
        Ok((
            m,
            RouteRecord {
                account: Some(m.account.clone()),
                model: Some(m.model.clone()),
                source: Some(source.into()),
                reason: None,
                decision_id: None,
            },
        ))
    }

    /// Whether a configured override or the agent file decides the model,
    /// so the profile preference (and any decision service) gets no say.
    pub(crate) fn pinned(&self, name: &str, role: Option<&str>, file: Option<&str>) -> bool {
        file.is_some()
            || self.policy.overrides.as_ref().is_some_and(|m| {
                m.contains_key(name) || role.is_some_and(|r| m.contains_key(r))
            })
    }

    /// Shuffle in place with [`pick`](Self::pick) (Fisher–Yates).
    pub(crate) fn shuffle<T>(&self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, (self.pick)(i + 1));
        }
    }

    pub(crate) fn preference_route(&self) -> (&'static str, &'static str) {
        match self.preference {
            Some(WorkPreference::HighQuality) => ("high_quality", "High Quality: curated Frontier models first"),
            Some(WorkPreference::Fast) => ("fast", "Fast: measured completion latency first"),
            Some(WorkPreference::Auto) => ("auto", "Auto: random pick among eligible workers"),
            _ => ("default", "Profile worker roster"),
        }
    }

    /// Profile preference order within the effective roster. Fast uses a
    /// single snapshot per dispatch; measured models beat unknowns, with
    /// exact qualified IDs breaking ties (and defining cold-start order).
    pub(crate) fn ranked(&self, additional: Option<&WorkersSection>) -> Vec<&WorkerModel> {
        self.rank_with_latency(additional, Difficulty::Easy).0
    }

    /// The routing filter: allowed models that take a `difficulty` task,
    /// in profile preference order.
    pub(crate) fn rank_with_latency(
        &self, additional: Option<&WorkersSection>, difficulty: Difficulty,
    ) -> (Vec<&WorkerModel>, BTreeMap<String, crate::provider::latency::Stats>) {
        let mut stats = BTreeMap::new();
        let mut candidates: Vec<_> = self.models.iter()
            .filter(|m| self.allows(m, additional) && m.max_difficulty >= difficulty)
            .collect();
        match self.preference {
            Some(WorkPreference::Fast) => {
                stats = self.latency();
                let latency = |m: &WorkerModel| stats.get(&m.id).and_then(|s| s.mean_complete_ms()).unwrap_or(f64::INFINITY);
                candidates.sort_by(|a, b| latency(a).total_cmp(&latency(b)).then_with(|| a.id.cmp(&b.id)));
            }
            Some(WorkPreference::HighQuality) => {
                candidates.sort_by_key(|m| (!crate::models::is_frontier(&m.model), m.id.as_str()));
            }
            _ => candidates.sort_by_key(|m| (m.id != self.default_id, m.id.as_str())),
        }
        (candidates, stats)
    }

    /// The highest difficulty any model a dispatch could route to takes:
    /// the allowed roster under a preference, the fixed default otherwise.
    /// `usable` adds dispatch-time guards (health, budget, capabilities).
    pub fn highest_difficulty(
        &self, additional: Option<&WorkersSection>, usable: impl Fn(&WorkerModel) -> bool,
    ) -> Option<Difficulty> {
        let fixed = self.preference.is_none();
        self.models.iter()
            .filter(|m| self.allows(m, additional) && (!fixed || m.id == self.default_id) && usable(m))
            .map(|m| m.max_difficulty)
            .max()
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
        if additional.is_some_and(|w| !w.allows_model(account, model, &self.default_account)) {
            return Err("The original worker route is no longer allowed by the project".into());
        }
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

/// Profile classifications keyed by exact qualified id: `[workers.tiers]`
/// and `[workers.max_difficulty]`.
pub(crate) fn apply_profile_metadata(m: &mut WorkerModel, workers: Option<&WorkersSection>) {
    if let Some(tier) = workers.and_then(|w| w.tiers.as_ref()).and_then(|t| t.get(&m.id)) {
        m.tags.tier = Some(*tier);
    }
    if let Some(max) = workers.and_then(|w| w.max_difficulty.as_ref()).and_then(|t| t.get(&m.id)) {
        m.max_difficulty = *max;
    }
}

pub(crate) fn catalogue_model(account: &str, model: &str) -> WorkerModel {
    WorkerModel {
        id: model_label(account, model),
        account: account.into(),
        model: model.into(),
        tags: crate::models::lookup(model).map_or(Tags::EMPTY, |m| m.metadata),
        context: crate::models::context_window(model),
        max_difficulty: default_max_difficulty(model),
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
    fn precedence_is_override_then_agent_file_then_fixed_default() {
        let (home, store, cfg, ep) = fixture();
        let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
        for (name, role, file, expected, source) in [
            ("verifier", None, Some("beta/org/custom"), "claude-sonnet-4-5", "override"),
            ("agent", Some("verifier"), None, "claude-sonnet-4-5", "override"),
            ("agent", None, Some("beta/org/custom"), "org/custom", "agent_file"),
            ("agent", None, None, "gpt-5.4", "default"),
        ] {
            let (selected, route) = r.resolve(&ep, Difficulty::Easy, name, role, file, None, key).unwrap();
            assert_eq!(selected.model, expected);
            assert_eq!(route.source.as_deref(), Some(source));
            assert_eq!(selected.api_key, if selected.account_id == "beta" { "fixture-beta" } else { "fixture-alpha" });
        }
        let err = r.resolve(&ep, Difficulty::Easy, "agent", None, Some("beta/outside"), None, key).unwrap_err();
        assert!(err.contains("alpha/gpt-5.4, beta/claude-sonnet-4-5, beta/org/custom"));
        assert!(!err.contains("outside"));
    }

    #[test]
    fn auto_without_pin_picks_uniformly_among_allowed_and_never_the_decision_service() {
        let (home, store, mut cfg, ep) = fixture();
        let o = cfg.orchestrator.as_mut().unwrap();
        o.preference = Some(WorkPreference::Auto);
        o.decision = Some(DecisionService { base_url: "http://127.0.0.1:9".into(), model: Some("beta/org/custom".into()), key_env: None, timeout_ms: None });
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        // The decision service is configuration only: it never becomes a worker.
        assert!(r.decision.is_some() && !r.ids().contains(&"http://127.0.0.1:9"));
        let mut seen = std::collections::BTreeMap::<String, usize>::new();
        for _ in 0..600 {
            let (_, route) = r.resolve(&ep, Difficulty::Easy, "agent", None, None, None, key).unwrap();
            assert_eq!(route.source.as_deref(), Some("auto"));
            *seen.entry(route.model.unwrap()).or_default() += 1;
        }
        assert_eq!(seen.keys().map(String::as_str).collect::<Vec<_>>(), ["claude-sonnet-4-5", "gpt-5.4", "org/custom"]);
        assert!(seen.values().all(|n| *n > 100), "not uniform: {seen:?}");
        // Pins still win under Auto.
        let (e, route) = r.resolve(&ep, Difficulty::Easy, "verifier", None, None, None, key).unwrap();
        assert_eq!((e.model.as_str(), route.source.as_deref()), ("claude-sonnet-4-5", Some("override")));
    }

    /// Fast mode ranks by measured mean completion time: ordering is by
    /// milliseconds, unmeasured models last, ties by id. The file mixes a
    /// legacy `_us` entry with a new `_ms` entry — both read as ms.
    #[test]
    fn fast_ranking_orders_by_millisecond_samples() {
        let (home, store, mut cfg, ep) = fixture();
        cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Fast);
        std::fs::write(
            home.path().join("model-latency.json"),
            r#"{
                "beta/org/custom": {"complete_count": 4, "complete_total_us": 800000},
                "alpha/gpt-5.4": {"complete_count": 2, "complete_total_ms": 600}
            }"#,
        )
        .unwrap();
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        let (ranked, stats) = r.rank_with_latency(None, Difficulty::Easy);
        assert_eq!(
            ranked.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["beta/org/custom", "alpha/gpt-5.4", "beta/claude-sonnet-4-5"]
        );
        assert_eq!(stats["beta/org/custom"].mean_complete_ms(), Some(200.));
        assert_eq!(stats["alpha/gpt-5.4"].mean_complete_ms(), Some(300.));
    }

    #[test]
    fn shuffle_is_a_permutation_and_random_index_stays_in_range() {
        let (home, store, cfg, ep) = fixture();
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        let mut v: Vec<u32> = (0..50).collect();
        r.shuffle(&mut v);
        let mut sorted = v.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..50).collect::<Vec<_>>());
        assert!((0..1000).all(|_| random_index(3) < 3));
        assert_eq!(random_index(1), 0);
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
        let (e, route) = r.resolve(&ep, Difficulty::Easy, "agent", None, None, None, key).unwrap();
        assert_eq!((e.account_id.as_str(), e.model.as_str(), route.source.as_deref()), ("alpha", "gpt-5.4", Some("default")));
        // An agent file may still pin a pool model, or the orchestrator's own.
        let (e, _) = r.resolve(&ep, Difficulty::Easy, "agent", None, Some("beta/claude-sonnet-4-5"), None, key).unwrap();
        assert_eq!(e.api_key, "fixture-beta");
        assert!(r.resolve(&ep, Difficulty::Easy, "agent", None, Some("alpha/gpt-5.4"), None, key).is_ok());
        // A project pool narrows the alternatives, not the implicit default.
        let project: Config = toml::from_str("[workers]\npool=['beta/org/custom']").unwrap();
        assert!(r.resolve(&ep, Difficulty::Easy, "agent", None, None, project.workers.as_ref(), key).is_ok());
        assert!(r.resolve(&ep, Difficulty::Easy, "agent", None, Some("beta/claude-sonnet-4-5"), project.workers.as_ref(), key).is_err());
        // Empty pool: only the orchestrator model; nothing to choose.
        cfg.workers.as_mut().unwrap().pool = Some(vec![]);
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        assert_eq!(r.ids(), ["alpha/gpt-5.4"]);
        assert!(!r.has_choice());
        assert!(r.resolve(&ep, Difficulty::Easy, "agent", None, None, None, key).is_ok());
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
        let (e, _) = r.resolve(&switched, Difficulty::Easy, "agent", None, None, None, key).unwrap();
        assert_eq!((e.account_id.as_str(), e.model.as_str(), e.api_key.as_str()), ("beta", "claude-sonnet-4-5", "fixture-beta"));
        // A raw provider id on the current account (no store entry needed).
        let raw = ResolvedEndpoint { model: "org/opaque".into(), ..ep.clone() };
        let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &raw).unwrap();
        let (e, _) = r.resolve(&raw, Difficulty::Easy, "agent", None, None, None, key).unwrap();
        assert_eq!((e.model.as_str(), e.api_key.as_str()), ("org/opaque", "fixture-alpha"));
        // Back-compat: a hand-written default still decides, whatever the parent.
        let w = cfg.workers.as_mut().unwrap();
        w.default = Some("beta/org/custom".parse().unwrap());
        w.pool = None;
        let r = WorkerRouting::new(home.path(), store, &cfg, &switched).unwrap();
        assert!(!r.default_is_own());
        assert_eq!(r.default_id, "beta/org/custom");
        let (e, route) = r.resolve(&switched, Difficulty::Easy, "agent", None, None, None, key).unwrap();
        assert_eq!((e.model.as_str(), route.source.as_deref()), ("org/custom", Some("default")));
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
                Difficulty::Easy,
                "agent",
                None,
                Some("beta/claude-sonnet-4-5"),
                other.workers.as_ref(),
                key,
            )
            .unwrap_err();
        assert!(err.ends_with("(none)"));
    }

    /// The model ceiling: frontier `hard`, others `medium`, profile
    /// `[workers.max_difficulty]` overrides by exact id.
    #[test]
    fn max_difficulty_defaults_to_frontier_rule_and_profile_overrides() {
        let (home, store, mut cfg, ep) = fixture();
        let w = cfg.workers.as_mut().unwrap();
        w.pool.as_mut().unwrap().push("beta/claude-opus-5-5".parse().unwrap());
        w.max_difficulty = Some([("beta/org/custom".to_string(), Difficulty::Easy)].into());
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        let max = |id: &str| r.models.iter().find(|m| m.id == id).unwrap().max_difficulty;
        assert_eq!(max("beta/claude-opus-5-5"), Difficulty::Hard);
        assert_eq!(max("alpha/gpt-5.4"), Difficulty::Medium);
        assert_eq!(max("beta/org/custom"), Difficulty::Easy);
    }

    /// Routing filters by task difficulty before the preference order:
    /// hard → frontier only; medium → every model that takes medium;
    /// nothing eligible → the error names the highest available.
    #[test]
    fn routing_filters_by_difficulty_hard_medium_and_none() {
        let (home, store, mut cfg, ep) = fixture();
        cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Auto);
        cfg.workers.as_mut().unwrap().pool.as_mut().unwrap().push("beta/claude-opus-5-5".parse().unwrap());
        let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
        let ids = |d| r.rank_with_latency(None, d).0.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(Difficulty::Hard), ["beta/claude-opus-5-5"]);
        assert_eq!(ids(Difficulty::Medium).len(), 4);
        for _ in 0..50 {
            let (e, route) = r.resolve(&ep, Difficulty::Hard, "agent", None, None, None, key).unwrap();
            assert_eq!((e.model.as_str(), route.source.as_deref()), ("claude-opus-5-5", Some("auto")));
        }
        // An override below the task's difficulty is refused, not swapped.
        let err = r.resolve(&ep, Difficulty::Hard, "verifier", None, None, None, key).unwrap_err();
        assert!(err.contains("beta/claude-sonnet-4-5") && err.contains("at most medium") && err.contains("chain"), "{err}");
        assert!(r.resolve(&ep, Difficulty::Medium, "verifier", None, None, None, key).is_ok());
        // No frontier model: hard has no candidate; the error says medium = 8 steps.
        cfg.workers.as_mut().unwrap().pool.as_mut().unwrap().pop();
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        assert!(r.rank_with_latency(None, Difficulty::Hard).0.is_empty());
        assert_eq!(r.highest_difficulty(None, |_| true), Some(Difficulty::Medium));
        let err = r.resolve(&ep, Difficulty::Hard, "agent", None, None, None, key).unwrap_err();
        assert!(err.contains("highest difficulty available now is medium (at most 8 steps"), "{err}");
        assert!(err.contains("chain") && err.contains("parallel"), "{err}");
        assert_eq!(difficulty_error(Difficulty::Easy, 2, None), "No worker models are available in the active profile/project pool");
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
