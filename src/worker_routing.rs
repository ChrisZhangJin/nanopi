//! A profile's immutable worker roster. Discovery describes models; only
//! the implicit default or the profile/project pool intersection grants permission
//! to route to them.
use std::{collections::BTreeMap, path::Path};

use crate::{
    account::{AccountStore, ModelRef, ResolvedEndpoint},
    agent::difficulty::Difficulty,
    config::{Config, WorkPreference, WorkersSection},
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
    /// The hardest task this model takes: curated frontier models `hard`,
    /// every other model `medium`, unless `[workers.max_difficulty]` names
    /// its exact qualified id.
    pub max_difficulty: Difficulty,
}

/// Default ceiling of a model before any profile override.
pub fn default_max_difficulty(model: &str) -> Difficulty {
    if crate::models::is_frontier(model) {
        Difficulty::Hard
    } else {
        Difficulty::Medium
    }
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
pub fn pinned_difficulty_error(
    id: &str,
    max: Difficulty,
    task: Difficulty,
    steps: usize,
) -> String {
    format!(
        "Worker model {id} takes at most {} tasks (up to {} plan steps), but this task is {} \
         ({steps} steps). Split the work into tasks of at most {} steps and dispatch them as a \
         chain (one after another) or in parallel, or pin a model that takes {} tasks.",
        max.as_str(),
        max.max_steps(),
        task.as_str(),
        max.max_steps(),
        task.as_str()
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
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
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
/// never reach the setup wizard or a wildcard (`account/*`) pool. A model
/// switched off in `accounts.toml` (or whose whole account is off) is
/// dropped too, through [`crate::profile::link::disabled_in`] — the same
/// candidate filter every model picker uses.
pub fn discovered(home: &Path, store: &AccountStore) -> Vec<WorkerModel> {
    discovery::snapshots(home, store, None)
        .unwrap_or_default()
        .iter()
        .flat_map(|list| {
            list.models
                .iter()
                .filter(|m| {
                    m.is_chat()
                        && crate::profile::link::disabled_in(home, &list.account, &m.id).is_none()
                })
                .filter_map(|m| {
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
            if implicit_default
                .as_ref()
                .is_some_and(|(a, model)| *a == m.account && *model == m.model)
                || policy.allows_model(&m.account, &m.model, &default_account)
            {
                apply_profile_metadata(&mut m, Some(&policy));
                models.entry(m.id.clone()).or_insert(m);
            }
        };
        for m in discovered(home, &store) {
            if m.tags != Tags::EMPTY
                || (preference.is_some()
                    && policy.pool.iter().flatten().any(|r| {
                        !r.is_wildcard() && r.matches(&m.account, &m.model, &default_account)
                    }))
            {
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
            if let Some(first) = models.keys().next() {
                default_id = first.clone();
            }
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
                Some(WorkPreference::Auto) if !ranked.is_empty() => {
                    ranked[(self.pick)(ranked.len())]
                }
                _ => *ranked.first().ok_or_else(|| {
                    difficulty_error(
                        difficulty,
                        difficulty.max_steps(),
                        self.highest_difficulty(additional, |_| true),
                    )
                })?,
            };
            return Ok((
                m,
                RouteRecord {
                    account: Some(m.account.clone()),
                    model: Some(m.model.clone()),
                    source: Some(source.into()),
                    reason: Some(why.into()),
                    ..Default::default()
                },
            ));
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
            || self
                .policy
                .overrides
                .as_ref()
                .is_some_and(|m| m.contains_key(name) || role.is_some_and(|r| m.contains_key(r)))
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
            Some(WorkPreference::Economy) => {
                ("economy", "Economy: cost first among workers that succeed")
            }
            Some(WorkPreference::Auto) if self.auto_random => {
                ("auto", "Auto: random pick among eligible workers")
            }
            Some(WorkPreference::Auto) => {
                ("auto", "Auto: scored by measured success, cost and speed")
            }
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
        &self,
        additional: Option<&WorkersSection>,
        difficulty: Difficulty,
    ) -> (
        Vec<&WorkerModel>,
        BTreeMap<String, crate::provider::latency::Stats>,
    ) {
        let mut stats = BTreeMap::new();
        let mut candidates: Vec<_> = self
            .models
            .iter()
            .filter(|m| self.allows(m, additional) && m.max_difficulty >= difficulty)
            .collect();
        match self.preference {
            Some(WorkPreference::Economy) => {
                stats = self.latency();
                let latency = |m: &WorkerModel| {
                    stats
                        .get(&m.id)
                        .and_then(|s| s.mean_complete_ms())
                        .unwrap_or(f64::INFINITY)
                };
                candidates.sort_by(|a, b| {
                    latency(a)
                        .total_cmp(&latency(b))
                        .then_with(|| a.id.cmp(&b.id))
                });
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
    #[cfg(test)]
    pub(crate) fn score(
        &self,
        candidates: &[&WorkerModel],
        difficulty: Difficulty,
        latency: &BTreeMap<String, crate::provider::latency::Stats>,
        outcomes: &[crate::stats::outcome::OutcomeAgg],
        load: impl Fn(&WorkerModel) -> f64,
    ) -> Vec<Scored> {
        self.score_tagged(candidates, difficulty, latency, outcomes, None, load)
    }

    /// The preference tags the user set on `m` in `/account` (design §6.3).
    pub fn model_tags(&self, m: &WorkerModel) -> &[String] {
        self.store
            .accounts()
            .get(&m.account)
            .and_then(|a| a.model_settings(&m.model))
            .map_or(&[], |s| s.tags.as_slice())
    }

    /// [`Self::score`] with the task tag (design §6.4): `task` is the task's
    /// tag and the recent per-model outcomes on it. Candidates whose
    /// preference tags contain it rank first, unless they are clearly worse
    /// on that tag ([`tag_clearly_worse`]); the reason says which.
    pub(crate) fn score_tagged(
        &self,
        candidates: &[&WorkerModel],
        difficulty: Difficulty,
        latency: &BTreeMap<String, crate::provider::latency::Stats>,
        outcomes: &[crate::stats::outcome::OutcomeAgg],
        task: Option<(&str, &[crate::stats::outcome::TagOutcome])>,
        load: impl Fn(&WorkerModel) -> f64,
    ) -> Vec<Scored> {
        let balance = self.balance_pressures();
        let inputs: Vec<CandidateInput> = candidates
            .iter()
            .map(|m| {
                let row = outcomes.iter().find(|o| {
                    o.account == m.account
                        && o.model == m.model
                        && o.difficulty == difficulty.as_str()
                });
                let (w_succ, w_fail, n, layer) = outcome_layer(m, difficulty, outcomes);
                let measured = |v: f64| (v.is_finite() && v > 0.0).then_some(v);
                CandidateInput {
                    id: m.id.clone(),
                    model: m.model.clone(),
                    tier_prior: model_prior(m),
                    w_succ,
                    w_fail,
                    n: n.min(u32::MAX as u64) as u32,
                    cost_score: m.tags.cost.map_or(3.0, f64::from),
                    price: m
                        .tags
                        .price_in
                        .zip(m.tags.price_out)
                        .map(|(i, o)| (f64::from(i), f64::from(o))),
                    mean_tokens: row.and_then(|o| measured(o.avg_tokens)),
                    mean_ms: row
                        .and_then(|o| measured(o.avg_duration_ms))
                        .or_else(|| latency.get(&m.id).and_then(|s| s.mean_complete_ms())),
                    load: load(m).clamp(0.0, 1.0),
                    low_balance: balance.get(&m.account).copied().unwrap_or(0.0),
                    layer,
                    preferred: task.is_some_and(|(t, _)| self.model_tags(m).iter().any(|x| x == t)),
                }
            })
            .collect();
        let mut inputs = inputs;
        let mut notes: BTreeMap<String, String> = BTreeMap::new();
        if let Some((tag, tag_rows)) = task {
            let best_other = inputs
                .iter()
                .filter(|c| !c.preferred)
                .map(|c| {
                    let (s, f) = (c.w_succ.max(0.0), c.w_fail.max(0.0));
                    (s + PRIOR_STRENGTH * c.tier_prior) / (s + f + PRIOR_STRENGTH)
                })
                .fold(None, |a: Option<f64>, v| Some(a.map_or(v, |a| a.max(v))));
            for (c, m) in inputs.iter_mut().zip(candidates) {
                if !c.preferred {
                    continue;
                }
                let row = tag_rows
                    .iter()
                    .find(|o| o.account == m.account && o.model == m.model);
                match row.and_then(|o| tag_clearly_worse(o, c.tier_prior, best_other)) {
                    Some(rate) => {
                        c.preferred = false;
                        notes.insert(
                            c.id.clone(),
                            format!(
                                "tag {tag}: {} yields, success {rate:.2} (n={}) clearly worse",
                                short_id(&c.id),
                                row.map_or(0, |o| o.n)
                            ),
                        );
                    }
                    None => {
                        notes.insert(c.id.clone(), format!("preferred for tag {tag}"));
                    }
                }
            }
        }
        let pref = self.preference.unwrap_or(WorkPreference::Auto);
        let uniform = self.uniform;
        let mut scored = score_candidates(pref, &inputs, self.auto_explore, &mut || uniform());
        for s in &mut scored {
            s.tag_note = notes.remove(&s.id);
        }
        scored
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
        &self,
        additional: Option<&WorkersSection>,
        usable: impl Fn(&WorkerModel) -> bool,
    ) -> Option<Difficulty> {
        let fixed = self.preference.is_none();
        self.models
            .iter()
            .filter(|m| {
                self.allows(m, additional) && (!fixed || m.id == self.default_id) && usable(m)
            })
            .map(|m| m.max_difficulty)
            .max()
    }

    pub(crate) fn metadata(&self, account: &str, model: &str) -> Option<&WorkerModel> {
        self.models
            .iter()
            .find(|m| m.account == account && m.model == model)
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
        self.policy
            .fallback
            .iter()
            .flatten()
            .filter(|r| !r.is_wildcard())
            .filter_map(|r| self.metadata(r.account_or(&self.default_account), r.model()))
            .filter(|m| self.allows(m, additional) && self.may_fallback(primary, m))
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
        if parent.account_id == m.account && (m.model == parent.model || m.account.starts_with('@'))
        {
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
        if self
            .implicit_default
            .as_ref()
            .is_some_and(|(a, model)| *a == m.account && *model == m.model)
        {
            return true;
        }
        self.policy
            .allows_model(&m.account, &m.model, &self.default_account)
            && additional
                .is_none_or(|w| w.allows_model(&m.account, &m.model, &self.default_account))
    }
}

/// Profile classifications keyed by exact qualified id: `[workers.tiers]`
/// and `[workers.max_difficulty]`.
pub(crate) fn apply_profile_metadata(m: &mut WorkerModel, workers: Option<&WorkersSection>) {
    if let Some(tier) = workers
        .and_then(|w| w.tiers.as_ref())
        .and_then(|t| t.get(&m.id))
    {
        m.tags.tier = Some(*tier);
    }
    if let Some(max) = workers
        .and_then(|w| w.max_difficulty.as_ref())
        .and_then(|t| t.get(&m.id))
    {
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
    let tier = if crate::models::is_frontier(&m.model) {
        "frontier"
    } else {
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

/// The outcome layer a candidate's reliability comes from (design §7.4):
/// the first of `(account, model, difficulty)`, `(model, difficulty)`
/// across accounts, `(account, model)` with at least [`LAYER_MIN_SAMPLES`]
/// samples, else the tier prior alone. Phase 3 adds a tag layer in front.
pub(crate) fn outcome_layer(
    m: &WorkerModel,
    difficulty: Difficulty,
    outcomes: &[crate::stats::outcome::OutcomeAgg],
) -> (f64, f64, u64, &'static str) {
    let layers: [(
        &'static str,
        &dyn Fn(&crate::stats::outcome::OutcomeAgg) -> bool,
    ); 3] = [
        ("account/model/difficulty", &|o| {
            o.account == m.account && o.model == m.model && o.difficulty == difficulty.as_str()
        }),
        ("model/difficulty", &|o| {
            o.model == m.model && o.difficulty == difficulty.as_str()
        }),
        ("account/model", &|o| {
            o.account == m.account && o.model == m.model
        }),
    ];
    for (name, hit) in layers {
        let (s, f, n) = outcomes
            .iter()
            .filter(|o| hit(o))
            .fold((0.0, 0.0, 0u64), |(s, f, n), o| {
                (s + o.w_succ, f + o.w_fail, n + o.n)
            });
        if n >= LAYER_MIN_SAMPLES {
            return (s, f, n, name);
        }
    }
    (0.0, 0.0, 0, "prior")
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
    /// Catalogue list price `(input, output)`, USD per million tokens;
    /// `None` when the model has none (then `cost_score` stands in).
    pub price: Option<(f64, f64)>,
    pub mean_tokens: Option<f64>,
    pub mean_ms: Option<f64>,
    /// Running/queued workers on this model ÷ account concurrency, in [0,1].
    pub load: f64,
    /// Low-balance pressure in [0,1] (see [`crate::provider::balance::low_pressure`]).
    pub low_balance: f64,
    /// Which outcome layer (design §7.4) `w_succ`/`w_fail`/`n` come from.
    pub layer: &'static str,
    /// Preference-tag match (design §6.4): ranks ahead of the reliability
    /// groups. False when the model yields for being clearly worse.
    pub preferred: bool,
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
    /// Whether the candidate is in the leading reliability group.
    pub close: bool,
    /// The outcome layer the reliability came from (design §7.4).
    pub layer: &'static str,
    /// Ranked first by a preference-tag match (design §6.4).
    pub preferred: bool,
    /// Tag note for the route reason: why it was preferred, or why a
    /// tag-matched model yielded.
    pub tag_note: Option<String>,
}

/// Candidates whose reliability is within this of the best form the
/// leading group (design §7.2; threshold still open, §13).
pub const RELIABILITY_GROUP_MARGIN: f64 = 0.05;

/// A tag-preferred model yields (design §6.4) when its smoothed success on
/// the task's tag, over at least [`TAG_WORSE_MIN_SAMPLES`] samples, is this
/// much below the best non-matching candidate's reliability.
pub const TAG_WORSE_MARGIN: f64 = 0.15;

/// Samples on the task's tag before a preferred model may yield.
pub const TAG_WORSE_MIN_SAMPLES: u64 = 3;

/// `Some(tag success)` when the preferred model is clearly worse on the
/// tag than `best_other` (the most reliable non-matching candidate).
pub fn tag_clearly_worse(
    row: &crate::stats::outcome::TagOutcome,
    prior: f64,
    best_other: Option<f64>,
) -> Option<f64> {
    if row.n < TAG_WORSE_MIN_SAMPLES {
        return None;
    }
    let rate = crate::stats::outcome::smoothed_success(row.w_succ, row.w_fail, prior);
    best_other
        .is_some_and(|b| rate < b - TAG_WORSE_MARGIN)
        .then_some(rate)
}

/// Samples a fallback layer needs before it is used (design §7.4).
pub const LAYER_MIN_SAMPLES: u64 = 5;

/// Default Auto exploration rate (`[orchestrator] auto_explore`).
pub const DEFAULT_AUTO_EXPLORE: f64 = 0.05;

/// Prior strength of the Beta posterior (matches `smoothed_success`).
const PRIOR_STRENGTH: f64 = 4.0;

/// `(λc, λt)` inside a reliability group: cost and time weigh the same,
/// Economy weighs cost double. High Quality ranks by reliability first and
/// uses these only to break ties.
fn weights(pref: WorkPreference) -> (f64, f64) {
    match pref {
        WorkPreference::HighQuality | WorkPreference::Auto => (1.0, 1.0),
        WorkPreference::Economy => (2.0, 1.0),
    }
}

/// Share of a task's tokens estimated to be output; the rest is input.
pub const OUTPUT_TOKEN_SHARE: f64 = 0.15;

/// Blended USD per million tokens a catalogue `cost` score 1–5 stands for
/// when it has to be compared with real prices (only used when some
/// candidates are priced and others are not).
const COST_SCORE_USD_PER_MTOK: [f64; 5] = [0.3, 1.0, 3.0, 8.0, 20.0];

/// [`COST_SCORE_USD_PER_MTOK`] for a (possibly fractional) score.
fn cost_score_usd(score: f64) -> f64 {
    let x = (score.clamp(1.0, 5.0) - 1.0).min(3.999_999);
    let (i, frac) = (x.floor() as usize, x.fract());
    COST_SCORE_USD_PER_MTOK[i] * (1.0 - frac) + COST_SCORE_USD_PER_MTOK[i + 1] * frac
}

/// Estimated USD cost of the task on `c`: `price_in × input tokens +
/// price_out × output tokens` over `tokens` total (split by
/// [`OUTPUT_TOKEN_SHARE`]).
fn priced_cost(price: (f64, f64), tokens: f64) -> f64 {
    let (pin, pout) = price;
    (pin * tokens * (1.0 - OUTPUT_TOKEN_SHARE) + pout * tokens * OUTPUT_TOKEN_SHARE) / 1e6
}

/// Min-max normalise the known values to [0,1]; unknowns get `unknown`.
/// With a single known value (or all equal) the known ones are 0.
fn normalise(values: &[Option<f64>], unknown: f64) -> Vec<f64> {
    let known = values.iter().flatten().copied();
    let (lo, hi) = known.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
        (lo.min(v), hi.max(v))
    });
    values
        .iter()
        .map(|v| match v {
            Some(v) if hi > lo => (v - lo) / (hi - lo),
            Some(_) => 0.0,
            None => unknown,
        })
        .collect()
}

/// Score and order `inputs` (best first; ties by id), design §7.2:
/// candidates within [`RELIABILITY_GROUP_MARGIN`] of the most reliable
/// form the leading group, the rest follow by reliability. Inside the
/// group, time, cost, load and low balance decide (`utility`); High
/// Quality uses them only to break reliability ties. High Quality and
/// Economy use the posterior mean and never call `rng`; Auto draws a
/// Thompson sample from `Beta(w_succ + 4·prior, w_fail + 4·(1 − prior))`
/// and, with probability `explore`, replaces it with a uniform draw.
/// `rng` yields uniforms in [0,1).
pub fn score_candidates(
    pref: WorkPreference,
    inputs: &[CandidateInput],
    explore: f64,
    rng: &mut dyn FnMut() -> f64,
) -> Vec<Scored> {
    let (lc, lt) = weights(pref);
    let known_tokens: Vec<f64> = inputs.iter().filter_map(|c| c.mean_tokens).collect();
    let avg_tokens = if known_tokens.is_empty() {
        1.0
    } else {
        known_tokens.iter().sum::<f64>() / known_tokens.len() as f64
    };
    // Priced candidates cost `price × estimated tokens` in USD. Without any
    // price this is the old `cost_score × tokens`; when only some are priced,
    // the others' score is mapped to a USD-equivalent so both compare.
    let any_priced = inputs.iter().any(|c| c.price.is_some());
    let raw_cost: Vec<Option<f64>> = inputs
        .iter()
        .map(|c| {
            let tokens = c.mean_tokens.unwrap_or(avg_tokens);
            Some(match c.price {
                Some(price) => priced_cost(price, tokens),
                None if any_priced => {
                    priced_cost((cost_score_usd(c.cost_score), 0.0), tokens)
                        / (1.0 - OUTPUT_TOKEN_SHARE)
                }
                None => c.cost_score * tokens,
            })
        })
        .collect();
    let cost = normalise(&raw_cost, 0.0);
    let time = normalise(&inputs.iter().map(|c| c.mean_ms).collect::<Vec<_>>(), 0.5);
    let mut scored: Vec<Scored> = inputs
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let prior = c.tier_prior.clamp(0.0, 1.0);
            let (s, f) = (c.w_succ.max(0.0), c.w_fail.max(0.0));
            let mean = (s + PRIOR_STRENGTH * prior) / (s + f + PRIOR_STRENGTH);
            let (mut p, mut explored) = (mean, false);
            if pref == WorkPreference::Auto && inputs.len() > 1 {
                if explore > 0.0 && rng() < explore {
                    (p, explored) = (rng(), true);
                } else {
                    p = sample_beta(
                        s + PRIOR_STRENGTH * prior,
                        f + PRIOR_STRENGTH * (1.0 - prior),
                        rng,
                    );
                }
            }
            let balance_penalty = c.low_balance.clamp(0.0, 1.0);
            let penalty = 0.5 * c.load.clamp(0.0, 1.0) + balance_penalty;
            let utility = -(lc * cost[i] + lt * time[i]) - penalty;
            Scored {
                id: c.id.clone(),
                p,
                cost: cost[i],
                time: time[i],
                penalty,
                balance_penalty,
                utility,
                explored,
                n: c.n,
                mean,
                close: true,
                layer: c.layer,
                preferred: c.preferred,
                tag_note: None,
            }
        })
        .collect();
    let best = scored.iter().map(|s| s.p).fold(f64::NEG_INFINITY, f64::max);
    for s in &mut scored {
        // A small epsilon keeps a gap of exactly the margin inside.
        s.close = s.p >= best - RELIABILITY_GROUP_MARGIN - 1e-9;
    }
    scored.sort_by(|a, b| {
        b.preferred
            .cmp(&a.preferred)
            .then_with(|| b.close.cmp(&a.close))
            .then_with(|| {
                if !a.close || pref == WorkPreference::HighQuality {
                    b.p.total_cmp(&a.p)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| b.utility.total_cmp(&a.utility))
            .then_with(|| b.p.total_cmp(&a.p))
            .then_with(|| a.id.cmp(&b.id))
    });
    scored
}

/// A model's smoothed success over all difficulties and its raw sample
/// count, or `None` without samples.
pub(crate) fn model_success(
    m: &WorkerModel,
    outcomes: &[crate::stats::outcome::OutcomeAgg],
) -> Option<(f64, u64)> {
    let rows = outcomes
        .iter()
        .filter(|o| o.account == m.account && o.model == m.model);
    let (s, f, n) = rows.fold((0.0, 0.0, 0u64), |(s, f, n), o| {
        (s + o.w_succ, f + o.w_fail, n + o.n)
    });
    (n > 0).then(|| {
        (
            crate::stats::outcome::smoothed_success(s, f, model_prior(m)),
            n,
        )
    })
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
        (n, true) => format!("success {:.2} (n={n}, {})", s.mean, s.layer),
        (n, false) => format!("{:.2} (n={n})", s.mean),
    }
}

/// One line explaining why `chosen` won under `pref`: its success (or
/// prior) and the data layer it came from, whether Auto explored, how up
/// to two other candidates compared, and which candidates the hard gates
/// excluded (`excluded`: one short reason each). `chosen` need not be
/// `scored[0]`: better-ranked candidates skipped by guards are shown as
/// unavailable. At most [`ROUTE_REASON_MAX`] characters.
pub fn route_reason(
    pref: WorkPreference,
    scored: &[Scored],
    chosen: &str,
    excluded: &[String],
) -> String {
    let mut line = match scored.iter().position(|s| s.id == chosen) {
        None => format!("{}: {}", pref.label(), short_id(chosen)),
        Some(ci) => reason_line(pref, scored, ci),
    };
    let chosen_note = scored
        .iter()
        .find(|s| s.id == chosen)
        .and_then(|s| s.tag_note.as_ref().filter(|_| s.preferred));
    if let Some(n) = chosen_note {
        line.push_str(&format!(" · {n}"));
    }
    for s in scored.iter().filter(|s| !s.preferred) {
        if let Some(n) = &s.tag_note {
            line.push_str(&format!(" · {n}"));
        }
    }
    if !excluded.is_empty() {
        line.push_str(&format!(" · excluded: {}", excluded.join(", ")));
    }
    if line.chars().count() > ROUTE_REASON_MAX {
        line = line.chars().take(ROUTE_REASON_MAX - 1).collect::<String>() + "…";
    }
    line
}

fn reason_line(pref: WorkPreference, scored: &[Scored], ci: usize) -> String {
    let c = &scored[ci];
    let head = if c.explored {
        format!("{} (explore)", pref.label())
    } else {
        pref.label().to_string()
    };
    let mut line = format!("{head}: {} — {}", short_id(&c.id), success_text(c, true));
    if c.balance_penalty > 1e-9 {
        line.push_str(" (low balance)");
    }
    if scored.len() == 1 {
        line.push_str(" · only candidate");
        return line;
    }
    let others: Vec<String> = scored
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != ci)
        .take(2)
        .map(|(i, o)| {
            let why = if i < ci {
                Some("unavailable")
            } else if !o.close && c.close {
                Some("less reliable")
            } else {
                let busy = |s: &Scored| s.penalty - s.balance_penalty;
                [
                    (o.cost - c.cost, "costlier"),
                    (o.time - c.time, "slower"),
                    (busy(o) - busy(c), "busier"),
                    (o.balance_penalty - c.balance_penalty, "low balance"),
                ]
                .into_iter()
                .filter(|(d, _)| *d > 1e-9)
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, w)| w)
                .or((pref == WorkPreference::Auto && o.mean > c.mean + 0.005)
                    .then_some("sampled lower"))
            };
            let base = format!("{} {}", short_id(&o.id), success_text(o, false));
            why.map_or(base.clone(), |w| format!("{base} ({w})"))
        })
        .collect();
    if !others.is_empty() {
        line.push_str(&format!(" · beats {}", others.join(", ")));
    }
    line
}

/// The top `max` scored candidates for dispatch metadata.
pub fn route_candidates_json(scored: &[Scored], max: usize) -> serde_json::Value {
    let r = |v: f64| (v * 1000.0).round() / 1000.0;
    serde_json::Value::Array(scored.iter().take(max).map(|s| serde_json::json!({
        "id": s.id, "p": r(s.p), "utility": r(s.utility), "n": s.n, "explored": s.explored,
        "close": s.close, "layer": s.layer,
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
    if x + y > 0.0 {
        x / (x + y)
    } else {
        0.5
    }
}

/// A uniform draw in [0,1), seeded like [`random_index`]. Not cryptographic.
pub(crate) fn random_uniform() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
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
    type Cached = (
        std::path::PathBuf,
        Instant,
        Vec<crate::stats::outcome::OutcomeAgg>,
    );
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
    let rows =
        crate::stats::tool_durations::Store::open_with_timeout(&path, Duration::from_millis(200))
            .and_then(|s| s.outcome_stats(now_ms, crate::stats::outcome::OUTCOME_HALF_LIFE_DAYS))
            .unwrap_or_default();
    *cache = Some((path, Instant::now(), rows.clone()));
    rows
}

/// Recent per-model outcomes on task `tag` (design §6.4), read from the
/// stats store; empty when unavailable.
pub(crate) fn load_tag_outcomes(tag: &str, now_ms: i64) -> Vec<crate::stats::outcome::TagOutcome> {
    if cfg!(test) && crate::paths::base_override().is_none() {
        return Vec::new();
    }
    let Some(path) = crate::stats::db_path().filter(|p| p.exists()) else {
        return Vec::new();
    };
    crate::stats::tool_durations::Store::open_with_timeout(
        &path,
        std::time::Duration::from_millis(200),
    )
    .and_then(|s| s.tag_outcomes(tag, now_ms, crate::stats::outcome::OUTCOME_HALF_LIFE_DAYS))
    .unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests;
