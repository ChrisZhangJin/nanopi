//! A profile's immutable worker roster. Discovery describes models; only
//! the implicit default or the profile/project pool intersection grants permission
//! to route to them.
use std::{collections::BTreeMap, path::Path};

use crate::{
    account::{AccountStore, ModelRef, ResolvedEndpoint},
    config::{Config, WorkPreference, WorkersSection},
    discovery,
    agent::difficulty::Difficulty,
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
    /// Uniform index in `0..n` (`n > 0`). A test hook; random otherwise.
    pub(crate) pick: fn(usize) -> usize,
    /// Uniform draw in [0,1) for scored routing. A test hook; random otherwise.
    pub(crate) uniform: fn() -> f64,
    /// `[orchestrator] auto_explore`: Auto's uniform exploration rate.
    pub auto_explore: f64,
    /// `[orchestrator] auto_strategy = "random"`: Auto keeps the uniform shuffle.
    pub auto_random: bool,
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
            pick: random_index,
            uniform: random_uniform,
            auto_explore: cfg.auto_explore(),
            auto_random: cfg.auto_strategy() == "random",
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
            },
        ))
    }

    /// Whether a configured override or the agent file decides the model,
    /// so the profile preference gets no say.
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
            Some(WorkPreference::HighQuality) => ("high_quality", "High Quality: capability first"),
            Some(WorkPreference::Economy) => ("economy", "Economy: cost first among workers that succeed"),
            Some(WorkPreference::Auto) if self.auto_random => ("auto", "Auto: random pick among eligible workers"),
            Some(WorkPreference::Auto) => ("auto", "Auto: scored by measured success, cost and speed"),
            _ => ("default", "Profile worker roster"),
        }
    }

    /// Profile preference order within the effective roster. Economy uses a
    /// single snapshot per dispatch; measured models beat unknowns, with
    /// exact qualified IDs breaking ties (and defining cold-start order).
    #[cfg(test)]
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
            Some(WorkPreference::Economy) => {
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

    /// Score `candidates` for this preference (Auto when unset) from the
    /// outcome rows of this `difficulty`, latency samples and per-model
    /// `load` in [0,1]. Missing rows mean "no samples": the tier prior alone.
    pub(crate) fn score(
        &self, candidates: &[&WorkerModel], difficulty: Difficulty,
        latency: &BTreeMap<String, crate::provider::latency::Stats>,
        outcomes: &[crate::stats::outcome::OutcomeAgg], load: impl Fn(&WorkerModel) -> f64,
    ) -> Vec<Scored> {
        let balance = self.balance_pressures();
        let inputs: Vec<CandidateInput> = candidates.iter().map(|m| {
            let row = outcomes.iter().find(|o| o.account == m.account && o.model == m.model && o.difficulty == difficulty.as_str());
            let measured = |v: f64| (v.is_finite() && v > 0.0).then_some(v);
            CandidateInput {
                id: m.id.clone(),
                model: m.model.clone(),
                tier_prior: model_prior(m),
                w_succ: row.map_or(0.0, |o| o.w_succ),
                w_fail: row.map_or(0.0, |o| o.w_fail),
                n: row.map_or(0, |o| o.n.min(u32::MAX as u64) as u32),
                cost_score: m.tags.cost.map_or(3.0, f64::from),
                mean_tokens: row.and_then(|o| measured(o.avg_tokens)),
                mean_ms: row.and_then(|o| measured(o.avg_duration_ms))
                    .or_else(|| latency.get(&m.id).and_then(|s| s.mean_complete_ms())),
                load: load(m).clamp(0.0, 1.0),
                low_balance: balance.get(&m.account).copied().unwrap_or(0.0),
            }
        }).collect();
        let pref = self.preference.unwrap_or(WorkPreference::Auto);
        let uniform = self.uniform;
        score_candidates(pref, &inputs, self.auto_explore, &mut || uniform())
    }

    /// Low-balance pressure per account from the balance cache under the
    /// routing home (never the network), plus a throttled background
    /// refresh. Unreadable data means no pressure.
    fn balance_pressures(&self) -> BTreeMap<String, f64> {
        crate::provider::balance::refresh_throttled(&self.home, &self.store);
        crate::provider::balance::pressures(&self.home, &self.store)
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

    /// The global account/model switch or token quota holding `m` back
    /// (`crate::account_gate`), from this roster's account snapshot.
    pub fn gate(&self, m: &WorkerModel) -> Option<String> {
        crate::account_gate::model_gate(&self.home, &self.store, &m.account, &m.model)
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

/// One eligible worker's measured inputs to [`score_candidates`].
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateInput {
    pub id: String,
    pub model: String,
    /// Prior success rate (tier-based, see [`crate::stats::outcome::tier_prior`]).
    pub tier_prior: f64,
    pub w_succ: f64,
    pub w_fail: f64,
    pub n: u32,
    /// Catalogue cost score 1–5; 3 when unknown.
    pub cost_score: f64,
    pub mean_tokens: Option<f64>,
    pub mean_ms: Option<f64>,
    /// Running/queued workers on this model ÷ account concurrency, in [0,1].
    pub load: f64,
    /// Low-balance pressure in [0,1] (see [`crate::provider::balance::low_pressure`]).
    pub low_balance: f64,
}

/// A candidate's utility breakdown: `utility = p − λc·cost − λt·time − penalty`.
#[derive(Debug, Clone, PartialEq)]
pub struct Scored {
    pub id: String,
    pub p: f64,
    pub cost: f64,
    pub time: f64,
    pub penalty: f64,
    /// The low-balance part of `penalty`.
    pub balance_penalty: f64,
    pub utility: f64,
    pub explored: bool,
    pub n: u32,
    /// Smoothed posterior mean (the tier prior alone when `n == 0`); what
    /// the route reason reports, unlike the Thompson draw in `p`.
    pub mean: f64,
}

/// Default Auto exploration rate (`[orchestrator] auto_explore`).
pub const DEFAULT_AUTO_EXPLORE: f64 = 0.05;

/// Prior strength of the Beta posterior (matches `smoothed_success`).
const PRIOR_STRENGTH: f64 = 4.0;

/// `(λc, λt)` per preference: High Quality barely looks at cost and time,
/// Economy trades up to 0.4 success for the cheapest worker.
fn weights(pref: WorkPreference) -> (f64, f64) {
    match pref {
        WorkPreference::HighQuality => (0.05, 0.05),
        WorkPreference::Auto => (0.20, 0.10),
        WorkPreference::Economy => (0.40, 0.10),
    }
}

/// Min-max normalise the known values to [0,1]; unknowns get `unknown`.
/// With a single known value (or all equal) the known ones are 0.
fn normalise(values: &[Option<f64>], unknown: f64) -> Vec<f64> {
    let known = values.iter().flatten().copied();
    let (lo, hi) = known.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
    values.iter().map(|v| match v {
        Some(v) if hi > lo => (v - lo) / (hi - lo),
        Some(_) => 0.0,
        None => unknown,
    }).collect()
}

/// Score and order `inputs` (best first; ties by id). High Quality and
/// Economy use the posterior mean and never call `rng`; Auto draws a
/// Thompson sample from `Beta(w_succ + 4·prior, w_fail + 4·(1 − prior))`
/// and, with probability `explore`, replaces it with a uniform draw.
/// `rng` yields uniforms in [0,1).
pub fn score_candidates(
    pref: WorkPreference, inputs: &[CandidateInput], explore: f64, rng: &mut dyn FnMut() -> f64,
) -> Vec<Scored> {
    let (lc, lt) = weights(pref);
    let known_tokens: Vec<f64> = inputs.iter().filter_map(|c| c.mean_tokens).collect();
    let avg_tokens = if known_tokens.is_empty() { 1.0 } else { known_tokens.iter().sum::<f64>() / known_tokens.len() as f64 };
    let raw_cost: Vec<Option<f64>> = inputs.iter()
        .map(|c| Some(c.cost_score * c.mean_tokens.unwrap_or(avg_tokens)))
        .collect();
    let cost = normalise(&raw_cost, 0.0);
    let time = normalise(&inputs.iter().map(|c| c.mean_ms).collect::<Vec<_>>(), 0.5);
    let mut scored: Vec<Scored> = inputs.iter().enumerate().map(|(i, c)| {
        let prior = c.tier_prior.clamp(0.0, 1.0);
        let (s, f) = (c.w_succ.max(0.0), c.w_fail.max(0.0));
        let mean = (s + PRIOR_STRENGTH * prior) / (s + f + PRIOR_STRENGTH);
        let (mut p, mut explored) = (mean, false);
        if pref == WorkPreference::Auto {
            if explore > 0.0 && rng() < explore {
                (p, explored) = (rng(), true);
            } else {
                p = sample_beta(s + PRIOR_STRENGTH * prior, f + PRIOR_STRENGTH * (1.0 - prior), rng);
            }
        }
        let balance_penalty = 0.20 * c.low_balance.clamp(0.0, 1.0);
        let penalty = 0.10 * c.load.clamp(0.0, 1.0) + balance_penalty;
        let utility = p - lc * cost[i] - lt * time[i] - penalty;
        Scored { id: c.id.clone(), p, cost: cost[i], time: time[i], penalty, balance_penalty, utility, explored, n: c.n, mean }
    }).collect();
    scored.sort_by(|a, b| b.utility.total_cmp(&a.utility).then_with(|| a.id.cmp(&b.id)));
    scored
}

/// A model's smoothed success over all difficulties and its raw sample
/// count, or `None` without samples.
pub(crate) fn model_success(m: &WorkerModel, outcomes: &[crate::stats::outcome::OutcomeAgg]) -> Option<(f64, u64)> {
    let rows = outcomes.iter().filter(|o| o.account == m.account && o.model == m.model);
    let (s, f, n) = rows.fold((0.0, 0.0, 0u64), |(s, f, n), o| (s + o.w_succ, f + o.w_fail, n + o.n));
    (n > 0).then(|| (crate::stats::outcome::smoothed_success(s, f, model_prior(m)), n))
}

/// The longest route reason [`route_reason`] renders, in characters.
pub const ROUTE_REASON_MAX: usize = 200;

/// A roster id without its account prefix (`acct/org/model` → `org/model`).
fn short_id(id: &str) -> &str {
    id.split_once('/').map_or(id, |(_, m)| m)
}

fn success_text(s: &Scored, label: bool) -> String {
    match (s.n, label) {
        (0, _) => format!("prior {:.2}", s.mean),
        (n, true) => format!("success {:.2} (n={n})", s.mean),
        (n, false) => format!("{:.2} (n={n})", s.mean),
    }
}

/// One line explaining why `chosen` won under `pref`: its success (or
/// prior), whether Auto explored, and how up to two other candidates
/// compared. `chosen` need not be `scored[0]`: better-scored candidates
/// skipped by guards are shown as unavailable. At most
/// [`ROUTE_REASON_MAX`] characters.
pub fn route_reason(pref: WorkPreference, scored: &[Scored], chosen: &str) -> String {
    let Some(ci) = scored.iter().position(|s| s.id == chosen) else {
        return format!("{}: {}", pref.label(), short_id(chosen)).chars().take(ROUTE_REASON_MAX).collect();
    };
    let c = &scored[ci];
    let head = if c.explored { format!("{} (explore)", pref.label()) } else { pref.label().to_string() };
    let mut line = format!("{head}: {} — {}", short_id(&c.id), success_text(c, true));
    if c.balance_penalty > 1e-9 {
        line.push_str(" (low balance)");
    }
    let others: Vec<String> = scored.iter().enumerate().filter(|(i, _)| *i != ci).take(2).map(|(i, o)| {
        let why = if i < ci {
            Some("unavailable")
        } else if o.mean > c.mean + 0.005 {
            let busy = |s: &Scored| s.penalty - s.balance_penalty;
            [(o.cost - c.cost, "costlier"), (o.time - c.time, "slower"), (busy(o) - busy(c), "busier"),
                (o.balance_penalty - c.balance_penalty, "low balance")]
                .into_iter().filter(|(d, _)| *d > 1e-9).max_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, w)| w)
                .or((pref == WorkPreference::Auto).then_some("sampled lower"))
        } else {
            None
        };
        let base = format!("{} {}", short_id(&o.id), success_text(o, false));
        why.map_or(base.clone(), |w| format!("{base} ({w})"))
    }).collect();
    if !others.is_empty() {
        line.push_str(&format!(" · beats {}", others.join(", ")));
    }
    if line.chars().count() > ROUTE_REASON_MAX {
        line = line.chars().take(ROUTE_REASON_MAX - 1).collect::<String>() + "…";
    }
    line
}

/// The top `max` scored candidates for dispatch metadata.
pub fn route_candidates_json(scored: &[Scored], max: usize) -> serde_json::Value {
    let r = |v: f64| (v * 1000.0).round() / 1000.0;
    serde_json::Value::Array(scored.iter().take(max).map(|s| serde_json::json!({
        "id": s.id, "p": r(s.p), "utility": r(s.utility), "n": s.n, "explored": s.explored,
    })).collect())
}

/// A standard normal draw (Box–Muller) from two uniforms in [0,1).
fn sample_normal(rng: &mut dyn FnMut() -> f64) -> f64 {
    let u1 = 1.0 - rng(); // (0,1]
    let u2 = rng();
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

/// `Gamma(shape, 1)`: Marsaglia–Tsang, boosted for `shape < 1`.
fn sample_gamma(shape: f64, rng: &mut dyn FnMut() -> f64) -> f64 {
    if shape < 1.0 {
        let u = 1.0 - rng(); // (0,1]
        return sample_gamma(shape + 1.0, rng) * u.powf(1.0 / shape);
    }
    let d = shape - 1.0 / 3.0;
    let c = 1.0 / (9.0 * d).sqrt();
    // A degenerate source (e.g. a constant test hook) never accepts; fall
    // back to the mean instead of spinning.
    for _ in 0..256 {
        let x = sample_normal(rng);
        let v = (1.0 + c * x).powi(3);
        if v <= 0.0 {
            continue;
        }
        let u = 1.0 - rng();
        if u.ln() < 0.5 * x * x + d - d * v + d * v.ln() {
            return d * v;
        }
    }
    shape
}

/// A `Beta(a, b)` draw as `X / (X + Y)` with `X ~ Gamma(a)`, `Y ~ Gamma(b)`.
pub(crate) fn sample_beta(a: f64, b: f64, rng: &mut dyn FnMut() -> f64) -> f64 {
    let (a, b) = (a.max(1e-6), b.max(1e-6));
    let x = sample_gamma(a, rng);
    let y = sample_gamma(b, rng);
    if x + y > 0.0 { x / (x + y) } else { 0.5 }
}

/// A uniform draw in [0,1), seeded like [`random_index`]. Not cryptographic.
pub(crate) fn random_uniform() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    (h.finish() >> 11) as f64 / (1u64 << 53) as f64
}

/// Prior success of a roster model: curated frontier, else its (profile
/// overridable) tier tag, else the unknown prior.
pub(crate) fn model_prior(m: &WorkerModel) -> f64 {
    if crate::models::is_frontier(&m.model) {
        return crate::stats::outcome::tier_prior(&m.model);
    }
    match m.tags.tier {
        Some(Tier::Frontier) => 0.85,
        Some(Tier::Mid) => 0.7,
        Some(Tier::Small) => 0.55,
        None => crate::stats::outcome::tier_prior(&m.model),
    }
}

/// Decay-weighted outcome rows from `stats.db`, cached in-process for 60 s
/// per db path (so tests with their own home never see another's rows).
/// Any failure (or `cfg(test)` without an explicit home) is "no samples".
pub(crate) fn load_outcomes(now_ms: i64) -> Vec<crate::stats::outcome::OutcomeAgg> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    type Cached = (std::path::PathBuf, Instant, Vec<crate::stats::outcome::OutcomeAgg>);
    static CACHE: Mutex<Option<Cached>> = Mutex::new(None);
    if cfg!(test) && crate::paths::base_override().is_none() {
        return Vec::new();
    }
    let Some(path) = crate::stats::db_path() else {
        return Vec::new();
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached, at, rows)) = cache.as_ref() {
        if *cached == path && at.elapsed() < Duration::from_secs(60) {
            return rows.clone();
        }
    }
    let rows = crate::stats::tool_durations::Store::open_with_timeout(&path, Duration::from_millis(200))
        .and_then(|s| s.outcome_stats(now_ms, crate::stats::outcome::OUTCOME_HALF_LIFE_DAYS))
        .unwrap_or_default();
    *cache = Some((path, Instant::now(), rows.clone()));
    rows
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
    fn auto_without_pin_picks_uniformly_among_allowed() {
        let (home, store, mut cfg, ep) = fixture();
        cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Auto);
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        // Only the roster is a worker: no external service can be picked.
        assert_eq!(r.ids(), ["alpha/gpt-5.4", "beta/claude-sonnet-4-5", "beta/org/custom"]);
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

    /// Economy mode ranks by measured mean completion time: ordering is by
    /// milliseconds, unmeasured models last, ties by id.
    #[test]
    fn fast_ranking_orders_by_millisecond_samples() {
        let (home, store, mut cfg, ep) = fixture();
        cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Economy);
        std::fs::write(
            home.path().join("model-latency.json"),
            r#"{
                "beta/org/custom": {"complete_count": 4, "complete_total_ms": 800},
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
    fn cand(id: &str, prior: f64, s: f64, f: f64, cost: f64) -> CandidateInput {
        CandidateInput {
            id: id.into(), model: id.into(), tier_prior: prior, w_succ: s, w_fail: f, n: (s + f) as u32,
            cost_score: cost, mean_tokens: None, mean_ms: None, load: 0.0, low_balance: 0.0,
        }
    }

    /// A deterministic xorshift64* uniform source in [0,1).
    fn seeded(seed: u64) -> impl FnMut() -> f64 {
        let mut x = seed.max(1);
        move || {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    fn order(s: &[Scored]) -> Vec<&str> {
        s.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn scoring_cold_start_high_quality_puts_frontier_first() {
        let inputs = [cand("small", 0.55, 0.0, 0.0, 1.0), cand("frontier", 0.85, 0.0, 0.0, 5.0)];
        let s = score_candidates(WorkPreference::HighQuality, &inputs, 0.05, &mut seeded(1));
        assert_eq!(order(&s), ["frontier", "small"]);
        assert!(s.iter().all(|s| !s.explored && s.n == 0));
        assert_eq!((s[0].cost, s[1].cost), (1.0, 0.0));
        assert_eq!(s[0].time, 0.5, "unknown time is the midpoint");
    }

    #[test]
    fn scoring_economy_prefers_cheap_at_equal_success_but_not_a_failing_one() {
        let even = [cand("dear", 0.7, 6.0, 2.0, 5.0), cand("cheap", 0.7, 6.0, 2.0, 1.0)];
        assert_eq!(order(&score_candidates(WorkPreference::Economy, &even, 0.0, &mut seeded(2))), ["cheap", "dear"]);
        // 2/10 successes on the cheap model: posterior ≈ 0.30 < 0.85 − 0.40.
        let failing = [cand("cheap", 0.55, 2.0, 8.0, 1.0), cand("frontier", 0.85, 0.0, 0.0, 5.0)];
        let s = score_candidates(WorkPreference::Economy, &failing, 0.0, &mut seeded(3));
        assert_eq!(order(&s), ["frontier", "cheap"]);
        assert_eq!(s[1].n, 10);
    }

    #[test]
    fn scoring_high_quality_and_economy_ignore_the_rng() {
        let mut inputs = vec![cand("a", 0.7, 3.0, 1.0, 2.0), cand("b", 0.85, 1.0, 1.0, 5.0), cand("c", 0.55, 9.0, 1.0, 1.0)];
        inputs[0].mean_ms = Some(1000.0);
        inputs[2].mean_ms = Some(4000.0);
        for pref in [WorkPreference::HighQuality, WorkPreference::Economy] {
            let x = score_candidates(pref, &inputs, 0.5, &mut seeded(7));
            let y = score_candidates(pref, &inputs, 0.5, &mut || 0.0);
            assert_eq!(x, y, "{pref:?}");
        }
    }

    #[test]
    fn scoring_auto_explores_with_probability_one() {
        let inputs = [cand("a", 0.7, 3.0, 1.0, 2.0), cand("b", 0.85, 0.0, 0.0, 5.0)];
        let s = score_candidates(WorkPreference::Auto, &inputs, 1.0, &mut seeded(11));
        assert!(s.iter().all(|s| s.explored), "{s:?}");
        let s = score_candidates(WorkPreference::Auto, &inputs, 0.0, &mut seeded(11));
        assert!(s.iter().all(|s| !s.explored && (0.0..=1.0).contains(&s.p)), "{s:?}");
    }

    #[test]
    fn scoring_load_pushes_a_slightly_better_candidate_back() {
        let mut inputs = vec![cand("better", 0.75, 0.0, 0.0, 3.0), cand("other", 0.70, 0.0, 0.0, 3.0)];
        assert_eq!(order(&score_candidates(WorkPreference::HighQuality, &inputs, 0.0, &mut seeded(5))), ["better", "other"]);
        inputs[0].load = 1.0;
        let s = score_candidates(WorkPreference::HighQuality, &inputs, 0.0, &mut seeded(5));
        assert_eq!(order(&s), ["other", "better"]);
        assert!((s[1].penalty - 0.10).abs() < 1e-12);
    }

    #[test]
    fn scoring_ties_break_by_id() {
        let inputs = [cand("b", 0.7, 0.0, 0.0, 3.0), cand("a", 0.7, 0.0, 0.0, 3.0)];
        assert_eq!(order(&score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(1))), ["a", "b"]);
    }

    fn sc(id: &str, mean: f64, n: u32, cost: f64, utility: f64) -> Scored {
        Scored { id: id.into(), p: mean, cost, time: 0.5, penalty: 0.0, balance_penalty: 0.0, utility, explored: false, n, mean }
    }

    #[test]
    fn low_balance_lowers_the_score_and_shows_in_the_reason() {
        let (home, store, cfg, ep) = fixture();
        let mut r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        r.preference = Some(WorkPreference::HighQuality);
        let candidates = r.ranked(None);
        let base = r.score(&candidates, Difficulty::Easy, &BTreeMap::new(), &[], |_| 0.0);
        let util = |s: &[Scored], id: &str| s.iter().find(|x| x.id == id).unwrap().utility;
        assert!(base.iter().all(|s| s.balance_penalty == 0.0));
        // Hand-written cache: alpha (a usage-free LiteLLM gateway) at 5% of budget.
        std::fs::write(home.path().join("accounts.toml"), std::fs::read_to_string(home.path().join("accounts.toml")).unwrap()
            + "[accounts.alpha.balance]\nprovider = 'litellm'\n").unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        std::fs::write(home.path().join("balance.json"), format!(r#"{{"accounts":{{"alpha":{{"status":{{"account":"alpha",
            "kind":{{"type":"spend","currency":"USD","spent":95.0,"budget":100.0}},"fetched_at":{now},"exhausted":false,
            "remaining_ratio":0.05,"low":true,"error":null}},"attempted_at":{now}}}}}}}"#)).unwrap();
        let store = AccountStore::load_in(home.path()).unwrap();
        let mut r2 = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        r2.preference = Some(WorkPreference::HighQuality);
        let low = r2.score(&candidates, Difficulty::Easy, &BTreeMap::new(), &[], |_| 0.0);
        let a = low.iter().find(|s| s.id == "alpha/gpt-5.4").unwrap();
        assert!((a.balance_penalty - 0.15).abs() < 1e-9, "{a:?}");
        assert!(util(&low, "alpha/gpt-5.4") < util(&base, "alpha/gpt-5.4") - 0.1);
        assert_eq!(util(&low, "beta/org/custom"), util(&base, "beta/org/custom"));
        let reason = route_reason(WorkPreference::Economy, &low, "alpha/gpt-5.4");
        assert!(reason.contains("(low balance)"), "{reason}");
        let mut s = [sc("a/x", 0.6, 3, 0.0, 0.6), sc("b/y", 0.9, 3, 0.0, 0.5)];
        s[1].balance_penalty = 0.2;
        s[1].penalty = 0.2;
        assert!(route_reason(WorkPreference::Economy, &s, "a/x").ends_with("y 0.90 (n=3) (low balance)"));
    }

    #[test]
    fn route_reason_names_winner_and_compares_others() {
        let s = [sc("a/mimo-v2.6-flash", 0.86, 9, 0.1, 0.8), sc("b/opus-5-5", 0.93, 4, 1.0, 0.7), sc("a/glm-5.3-flash", 0.58, 8, 0.0, 0.5)];
        assert_eq!(route_reason(WorkPreference::Auto, &s, "a/mimo-v2.6-flash"),
            "Auto: mimo-v2.6-flash — success 0.86 (n=9) · beats opus-5-5 0.93 (n=4) (costlier), glm-5.3-flash 0.58 (n=8)");
        // The pick behind a skipped, better-scored candidate.
        let r = route_reason(WorkPreference::Economy, &s, "b/opus-5-5");
        assert!(r.starts_with("Economy: opus-5-5 — success 0.93 (n=4) · beats mimo-v2.6-flash 0.86 (n=9) (unavailable)"), "{r}");
    }

    #[test]
    fn route_reason_explore_and_prior_and_length() {
        let mut s = vec![sc("x/fresh", 0.85, 0, 0.0, 0.9), sc("x/old", 0.6, 3, 0.0, 0.5)];
        s[0].explored = true;
        assert_eq!(route_reason(WorkPreference::Auto, &s, "x/fresh"), "Auto (explore): fresh — prior 0.85 · beats old 0.60 (n=3)");
        assert_eq!(route_reason(WorkPreference::HighQuality, &s[1..], "x/old"), "High Quality: old — success 0.60 (n=3)");
        let long = [sc(&"m".repeat(150), 0.9, 1, 0.0, 1.0), sc(&"n".repeat(150), 0.5, 1, 0.0, 0.0)];
        let r = route_reason(WorkPreference::Auto, &long, &long[0].id);
        assert_eq!(r.chars().count(), ROUTE_REASON_MAX);
        assert!(r.ends_with('…'));
    }

    #[test]
    fn beta_sampling_mean_is_close() {
        let mut rng = seeded(42);
        for (a, b) in [(2.0, 5.0), (0.5, 0.5), (8.0, 2.0), (0.3, 3.0)] {
            let mean = (0..1000).map(|_| sample_beta(a, b, &mut rng)).sum::<f64>() / 1000.0;
            assert!((mean - a / (a + b)).abs() < 0.05, "Beta({a},{b}) mean {mean}");
        }
        assert!((0..1000).map(|_| random_uniform()).all(|u| (0.0..1.0).contains(&u)));
    }
}
