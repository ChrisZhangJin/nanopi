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
    /// The hardest task this model takes (a ceiling: `hard` also takes
    /// easy and medium). The effective value: the `/account` per-model
    /// setting (default `hard`), narrowed by `[workers.max_difficulty]`
    /// for its exact qualified id. See [`effective_ceiling`].
    pub max_difficulty: Difficulty,
}

/// Where a model's shown price came from (design §12.8): the `/account`
/// manual override, the installed catalogue (a `models.json` entry that
/// adds or changes a price over the built-in), or the compiled-in table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceSource {
    Manual,
    ModelsJson,
    Builtin,
}

/// [`model_price_of`]'s answer: where the price came from, `(input, output)`
/// USD per million tokens, and the cached-input price when known.
pub type ModelPrice = (PriceSource, (f64, f64), Option<f64>);

impl PriceSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::ModelsJson => "models.json",
            Self::Builtin => "builtin",
        }
    }
}

impl std::fmt::Display for PriceSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Default ceiling of a model: the `/account` setting is unset.
pub const DEFAULT_MAX_DIFFICULTY: Difficulty = Difficulty::Hard;

/// The one rule for a model's ceiling: the `/account` setting, narrowed
/// (never loosened) by a profile's `[workers.max_difficulty]` cap.
pub fn effective_ceiling(account: Difficulty, profile_cap: Option<Difficulty>) -> Difficulty {
    profile_cap.map_or(account, |cap| account.min(cap))
}

/// The `/account` ceiling of `account`/`model` (default `hard`).
pub fn account_ceiling(store: &AccountStore, account: &str, model: &str) -> Difficulty {
    store
        .accounts()
        .get(account)
        .and_then(|a| a.model_settings(model))
        .map_or(DEFAULT_MAX_DIFFICULTY, |s| s.max_difficulty())
}

/// [`account_ceiling`] read from `accounts.toml` under `home`; an
/// unreadable store means the default.
pub fn account_ceiling_in(home: &Path, account: &str, model: &str) -> Difficulty {
    AccountStore::load_in(home).map_or(DEFAULT_MAX_DIFFICULTY, |s| {
        account_ceiling(&s, account, model)
    })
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
         chain (one after another) or in parallel, or pin a model that takes {} tasks (a model's \
         ceiling is set in /account Models → Difficulty, and `[workers.max_difficulty]` can only lower it).",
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
    /// `[orchestrator] economy_explore`: Economy's exploration rate.
    pub economy_explore: f64,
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
                        max_difficulty: account_ceiling(store, &list.account, &m.id),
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
                m.max_difficulty = account_ceiling(&store, &m.account, &m.model);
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
            economy_explore: cfg.economy_explore(),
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
    pub(crate) fn preference_route(&self) -> (&'static str, &'static str) {
        match self.preference {
            Some(WorkPreference::HighQuality) => ("high_quality", "High Quality: capability first"),
            Some(WorkPreference::Economy) => (
                "economy",
                "Economy: cheapest qualified worker (success ≥ 0.6)",
            ),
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
        self.score_tagged(
            candidates,
            difficulty,
            latency,
            outcomes,
            None,
            &BTreeMap::new(),
            load,
        )
    }

    /// The preference tags the user set on `m` in `/account` (design §6.3).
    pub fn model_tags(&self, m: &WorkerModel) -> &[String] {
        self.store
            .accounts()
            .get(&m.account)
            .and_then(|a| a.model_settings(&m.model))
            .map_or(&[], |s| s.tags.as_slice())
    }

    /// The effective price of `m` and where it came from (design §12.8).
    /// See [`model_price_of`], which this delegates to.
    pub fn model_price(&self, m: &WorkerModel) -> Option<ModelPrice> {
        model_price_of(&self.store, m)
    }

    /// [`Self::score`] with the task tag (design §6.4/§12.3): `task` is
    /// the task's tag; candidates whose preference tags contain it earn
    /// the +1 tag bonus under Economy and Auto (High Quality only lets
    /// them win inside the leading group). `network` carries each
    /// model's network penalty and hour/7-day medians (design §12.6).
    #[cfg(test)]
    pub(crate) fn score_tagged(
        &self,
        candidates: &[&WorkerModel],
        difficulty: Difficulty,
        latency: &BTreeMap<String, crate::provider::latency::Stats>,
        outcomes: &[crate::stats::outcome::OutcomeAgg],
        task: Option<&str>,
        network: &BTreeMap<String, NetworkStats>,
        load: impl Fn(&WorkerModel) -> f64,
    ) -> Vec<Scored> {
        self.score_tagged_with_idle(
            candidates, difficulty, latency, outcomes, task, network, None, 0, load,
        )
    }

    pub(crate) fn score_tagged_with_idle(
        &self,
        candidates: &[&WorkerModel],
        difficulty: Difficulty,
        latency: &BTreeMap<String, crate::provider::latency::Stats>,
        outcomes: &[crate::stats::outcome::OutcomeAgg],
        task: Option<&str>,
        network: &BTreeMap<String, NetworkStats>,
        last_used: Option<&BTreeMap<(String, String), i64>>,
        now_ms: i64,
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
                // The `/account` price override (design §12.8) wins over
                // the catalogue price the tags carry. Resolved per call —
                // routing keeps no price cache — so a panel save is live
                // for the next dispatch.
                let resolved = self.model_price(m);
                let price = resolved.map(|(_, price, _)| price).or_else(|| {
                    m.tags
                        .price_in
                        .zip(m.tags.price_out)
                        .map(|(i, o)| (f64::from(i), f64::from(o)))
                });
                let price_cache_in = resolved
                    .and_then(|(_, _, cache)| cache)
                    .or_else(|| m.tags.price_cache_in.map(f64::from))
                    .filter(|v| v.is_finite() && *v >= 0.0);
                let live_load = load(m).clamp(0.0, 1.0);
                let last = last_used
                    .and_then(|history| history.get(&(m.account.clone(), m.model.clone())));
                let idle_ms = if live_load > 0.0 {
                    Some(0)
                } else {
                    last.map(|at| now_ms.saturating_sub(*at).max(0) as u64)
                };
                let idle_bonus = if live_load == 0.0 && last.is_none() && last_used.is_some() {
                    IDLE_BONUS_MAX
                } else {
                    idle_bonus(idle_ms)
                };
                CandidateInput {
                    id: m.id.clone(),
                    model: m.model.clone(),
                    tier_prior: model_prior(m),
                    w_succ,
                    w_fail,
                    n: n.min(u32::MAX as u64) as u32,
                    cost_score: m.tags.cost.map(f64::from),
                    price,
                    price_cache_in,
                    cache_share: row.map(|o| cache_share_of(o.avg_cache_input, o.avg_tokens)),
                    mean_tokens: row.and_then(|o| measured(o.avg_tokens)),
                    mean_ms: row
                        .and_then(|o| measured(o.avg_duration_ms))
                        .or_else(|| latency.get(&m.id).and_then(|s| s.mean_complete_ms())),
                    load: live_load,
                    idle_ms,
                    idle_bonus,
                    low_balance: balance.get(&m.account).copied().unwrap_or(0.0),
                    layer,
                    network: network.get(&m.id).cloned().unwrap_or_default(),
                    preferred: task.is_some_and(|t| self.model_tags(m).iter().any(|x| x == t)),
                }
            })
            .collect();
        let pref = self.preference.unwrap_or(WorkPreference::Auto);
        let uniform = self.uniform;
        let mut scored = score_candidates_with(
            pref,
            &inputs,
            self.auto_explore,
            self.economy_explore,
            &mut || uniform(),
        );
        if let Some(tag) = task {
            for s in &mut scored {
                s.task_tag = Some(tag.to_string());
                if s.preferred {
                    s.tag_note = Some(format!("preferred for tag {tag}"));
                }
            }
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

    /// Allowed models a `difficulty` task is refused on because their
    /// ceiling is lower (recorded in the route archive; they never reach
    /// scoring).
    pub(crate) fn difficulty_excluded(
        &self,
        additional: Option<&WorkersSection>,
        difficulty: Difficulty,
    ) -> Vec<&WorkerModel> {
        self.models
            .iter()
            .filter(|m| self.allows(m, additional) && m.max_difficulty < difficulty)
            .collect()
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
/// and `[workers.max_difficulty]` (a cap that only narrows `m`'s ceiling).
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
        m.max_difficulty = effective_ceiling(m.max_difficulty, Some(*max));
    }
}

pub(crate) fn catalogue_model(account: &str, model: &str) -> WorkerModel {
    WorkerModel {
        id: model_label(account, model),
        account: account.into(),
        model: model.into(),
        tags: crate::models::lookup(model).map_or(Tags::EMPTY, |m| m.metadata),
        context: crate::models::context_window(model),
        max_difficulty: DEFAULT_MAX_DIFFICULTY,
    }
}

/// The effective price of `m` and where it came from (design §12.8):
/// the `/account` manual override first (`manual`), then the catalogue
/// the process runs on — the installed table, i.e. `models.json`
/// merged over the built-ins (`models.json` when the entry carries a
/// price and the built-in one does not) — else the compiled-in table
/// (`builtin`). `None` when no source knows a price for the model.
/// Free of `WorkerRouting` so the `/account` panel can call it with just
/// the account store; prices need no policy and read no files beyond it.
///
/// The third element is the cached-input price (USD/Mtok), resolved with
/// the same precedence as in/out: the manual `price_cache_in`, or the
/// `price_cache_in` of the catalogue entry that supplied in/out; when that
/// source carries none, the built-in catalogue's cache price for the same
/// model; `None` when nobody knows one (cached input then costs `price_in`).
pub fn model_price_of(store: &AccountStore, m: &WorkerModel) -> Option<ModelPrice> {
    let entry = crate::models::lookup(&m.model);
    let builtin_cache = entry
        .and_then(|e| crate::models::builtin().iter().find(|c| c.id == e.id))
        .and_then(|c| c.metadata.price_cache_in);
    let valid = |v: f32| v.is_finite() && v >= 0.0;
    let settings = store
        .accounts()
        .get(&m.account)
        .and_then(|a| a.model_settings(&m.model));
    let manual = settings
        .and_then(|s| s.price_in.zip(s.price_out))
        .filter(|(i, o)| valid(*i) && valid(*o));
    if let Some(price) = manual {
        let cache = settings
            .and_then(|s| s.price_cache_in)
            .filter(|v| valid(*v))
            .or(builtin_cache);
        return Some((
            PriceSource::Manual,
            (f64::from(price.0), f64::from(price.1)),
            cache.map(f64::from),
        ));
    }
    // `lookup` (not exact `eq_ignore_ascii_case`) resolves the entry, so
    // gateway-surfaced vendor prefixes (`anthropic/claude-opus-5-5`,
    // Bedrock `us.anthropic.…`) and case drift price like the bare id.
    // The full id is still tried first, so a catalogue entry that itself
    // contains `/` keeps winning.
    let resolved = |models: &'static [crate::models::ModelInfo]| {
        entry
            .and_then(|entry| models.iter().find(|c| c.id == entry.id))
            .and_then(|c| {
                c.metadata
                    .price_in
                    .zip(c.metadata.price_out)
                    .map(|p| (p, c.metadata.price_cache_in))
            })
            .map(|((i, o), c)| {
                (
                    (f64::from(i), f64::from(o)),
                    c.filter(|v| valid(*v)).map(f64::from),
                )
            })
            .filter(|((i, o), _)| i.is_finite() && o.is_finite() && *i >= 0.0 && *o >= 0.0)
    };
    let (installed, builtin) = (
        resolved(crate::models::catalogue()),
        resolved(crate::models::builtin()),
    );
    let builtin_cache = builtin_cache.filter(|v| valid(*v)).map(f64::from);
    match (installed, builtin) {
        (Some((p, c)), Some((b, _))) if p == b => {
            Some((PriceSource::Builtin, p, c.or(builtin_cache)))
        }
        (Some((p, c)), _) => Some((PriceSource::ModelsJson, p, c.or(builtin_cache))),
        (None, Some((p, c))) => Some((PriceSource::Builtin, p, c)),
        (None, None) => None,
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
    /// Catalogue cost score 1–5; `None` when the model has none — with
    /// no price either, the candidate's cost is unknown.
    pub cost_score: Option<f64>,
    /// Catalogue list price `(input, output)`, USD per million tokens;
    /// `None` when the model has none (then `cost_score` stands in,
    /// when it exists).
    pub price: Option<(f64, f64)>,
    /// Cached-input price, USD per million tokens; `None` = unknown, the
    /// cached part of the input is then charged at `price`'s input side.
    pub price_cache_in: Option<f64>,
    /// Share of the task's tokens that were cache hits (`avg cache_input /
    /// avg tokens` of the account/model/difficulty row, in 0..=0.95);
    /// `None` when there is no such row.
    pub cache_share: Option<f64>,
    pub mean_tokens: Option<f64>,
    pub mean_ms: Option<f64>,
    /// Running/queued workers on this model ÷ account concurrency, in [0,1].
    pub load: f64,
    /// Milliseconds since last completion, or None when history is unavailable.
    pub idle_ms: Option<u64>,
    pub idle_bonus: f64,
    /// Low-balance pressure in [0,1] (see [`crate::provider::balance::low_pressure`]).
    pub low_balance: f64,
    /// Which outcome layer (design §7.4) `w_succ`/`w_fail`/`n` come from.
    pub layer: &'static str,
    /// What routing knows about this model's network in the last hour
    /// against its own 7-day baseline (design §12.6).
    pub network: NetworkStats,
    /// Preference-tag match (design §6.4): worth +1 on the total score
    /// under Economy and Auto (design §12.3).
    pub preferred: bool,
}

/// A candidate's utility breakdown (design §12.4): `utility = −cost −
/// time − net − load/balance + tag`, where `cost`/`time` are capped
/// multiple penalties and `net` is the network penalty.
#[derive(Debug, Clone, PartialEq)]
pub struct Scored {
    pub id: String,
    pub p: f64,
    /// Cost penalty: multiples over the cheapest candidate, one point
    /// each, capped at [`COST_PENALTY_CAP`] (design §12.2).
    pub cost: f64,
    /// Speed penalty: 0.5 per multiple over the fastest candidate,
    /// capped by [`SPEED_MULTIPLE_CAP`] (design §12.2).
    pub time: f64,
    /// The network penalty (design §12.6), 0–1.5.
    pub net_penalty: f64,
    /// Load plus low-balance pressure; the low-balance part is
    /// `balance_penalty`.
    pub penalty: f64,
    /// The low-balance part of `penalty`.
    pub balance_penalty: f64,
    pub idle_ms: Option<u64>,
    pub idle_bonus: f64,
    /// Total score: `−cost − time − net_penalty − penalty + tag bonus`.
    pub utility: f64,
    /// Estimated USD cost of the task on this candidate; `None` when no
    /// candidate has a price (then nothing is shown, design §12.8) or
    /// when this candidate's cost is unknown.
    pub est_cost: Option<f64>,
    /// Whether the model's cost is known: a price or a catalogue cost
    /// score. An unknown cost gets no penalty and no `est_cost`;
    /// route.json records `cost_known: false` and the panel shows
    /// "unknown" (design §12.8).
    pub cost_known: bool,
    /// Median network first-byte over the last hour / 7 days (design
    /// §12.8); `None` when the store has no samples.
    pub latency_1h: Option<u64>,
    pub latency_7d: Option<u64>,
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
    /// Tag note for the route reason: why it was preferred.
    pub tag_note: Option<String>,
    pub task_tag: Option<String>,
}

/// Candidates whose reliability is within this of the best form the
/// leading group (design §7.2; threshold still open, §13).
pub const RELIABILITY_GROUP_MARGIN: f64 = 0.05;

/// Samples a fallback layer needs before it is used (design §7.4).
pub const LAYER_MIN_SAMPLES: u64 = 5;

/// Default Auto exploration rate (`[orchestrator] auto_explore`).
pub const DEFAULT_AUTO_EXPLORE: f64 = 0.05;

/// Default Economy exploration rate (`[orchestrator] economy_explore`).
pub const DEFAULT_ECONOMY_EXPLORE: f64 = 0.15;

/// Economy exploration only considers candidates whose utility is within
/// this many points of the best qualified one, so it never jumps to a far
/// costlier model.
pub const ECONOMY_EXPLORE_MARGIN: f64 = 1.5;

/// Draw weight of a candidate with fewer than [`LAYER_MIN_SAMPLES`] samples
/// in Economy exploration (others weigh 1.0), so cold-start models get data.
const ECONOMY_EXPLORE_COLD_WEIGHT: f64 = 2.0;

/// Prior strength of the Beta posterior (matches `smoothed_success`).
const PRIOR_STRENGTH: f64 = 4.0;

/// Economy qualifies a candidate at this posterior success (design §12.4);
/// qualified candidates rank by total score, and when none qualifies the
/// highest success wins.
pub const QUALIFIED_MIN_SUCCESS: f64 = 0.6;

const IDLE_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;
const IDLE_BONUS_MAX: f64 = 0.25;

fn idle_bonus(idle_ms: Option<u64>) -> f64 {
    idle_ms.map_or(0.0, |age| {
        IDLE_BONUS_MAX * age.min(IDLE_WINDOW_MS) as f64 / IDLE_WINDOW_MS as f64
    })
}

/// Cost penalty cap in points (design §12.2): one point per multiple over
/// the cheapest candidate, so the cap lands at four times the cheapest.
pub const COST_PENALTY_CAP: f64 = 3.0;

/// The speed multiple itself is capped here (design §12.2 leaves the
/// value open): 0.5 points per multiple over the fastest candidate, so a
/// candidate at the cap loses `0.5 × (SPEED_MULTIPLE_CAP − 1) = 1.5`
/// points — the same shape as the cost cap, and one outlier latency can
/// never outweigh the rest of the total.
pub const SPEED_MULTIPLE_CAP: f64 = 4.0;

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

/// Upper bound of the cached share of input tokens routing believes.
pub const CACHE_SHARE_MAX: f64 = 0.95;

/// Cached share of a task's input: `avg_cache_input / avg_tokens`, clamped
/// to `0..=`[`CACHE_SHARE_MAX`]; 0 when either average is missing or
/// not finite.
pub(crate) fn cache_share_of(avg_cache_input: f64, avg_tokens: f64) -> f64 {
    if avg_tokens.is_finite() && avg_tokens > 0.0 && avg_cache_input.is_finite() {
        (avg_cache_input / avg_tokens).clamp(0.0, CACHE_SHARE_MAX)
    } else {
        0.0
    }
}

/// Estimated USD cost of the task on `c`: over `tokens` total (split by
/// [`OUTPUT_TOKEN_SHARE`]), input tokens cost `price_in`, except the
/// `cache_share` of them, which cost `price_cache` when it is known
/// (otherwise `price_in`, as does a missing share); output tokens cost
/// `price_out`.
fn priced_cost(
    price: (f64, f64),
    price_cache: Option<f64>,
    cache_share: Option<f64>,
    tokens: f64,
) -> f64 {
    let (pin, pout) = price;
    let input = tokens * (1.0 - OUTPUT_TOKEN_SHARE);
    let share = cache_share.map_or(0.0, |s| s.clamp(0.0, CACHE_SHARE_MAX));
    let input_cost = match price_cache {
        Some(pc) if share > 0.0 => input * share * pc + input * (1.0 - share) * pin,
        _ => pin * input,
    };
    (input_cost + pout * tokens * OUTPUT_TOKEN_SHARE) / 1e6
}

/// Score and order `inputs` (best first; ties by id), design §12:
/// cost is one point per multiple over the cheapest estimated cost,
/// capped at [`COST_PENALTY_CAP`]; speed is 0.5 per multiple over the
/// fastest measured latency, capped at [`SPEED_MULTIPLE_CAP`], and a
/// candidate without latency samples is charged no speed score; the
/// network penalty (0–1.5, design §12.6) and load/low-balance pressure
/// subtract; a preference-tag match adds 1 under Economy and Auto.
/// A candidate with neither a price nor a cost score has an unknown
/// cost: no raw cost, no cost penalty, no `est_cost`, and it never
/// sets the cheapest-cost base.
/// Economy ranks candidates with posterior ≥ [`QUALIFIED_MIN_SUCCESS`]
/// by total score; without any qualified candidate the highest success
/// wins (ties by id). High Quality orders by reliability — the leading
/// group via [`RELIABILITY_GROUP_MARGIN`] — and inside that group a
/// preference-tag match wins first, then the total score. Auto draws a
/// Thompson sample from `Beta(w_succ + 4·prior, w_fail + 4·(1 − prior))`
/// and, with probability `explore`, replaces it with a uniform draw;
/// inside its leading group the total score (tag bonus included)
/// decides, outside it the draw does. Economy and High Quality use the
/// posterior mean and never call `rng`. `rng` yields uniforms in [0,1).
///
/// This entry point never explores under Economy (rate 0); production
/// routing calls [`score_candidates_with`] with `economy_explore`.
pub fn score_candidates(
    pref: WorkPreference,
    inputs: &[CandidateInput],
    explore: f64,
    rng: &mut dyn FnMut() -> f64,
) -> Vec<Scored> {
    score_candidates_with(pref, inputs, explore, 0.0, rng)
}

/// [`score_candidates`] with Economy exploration: under Economy and
/// `economy_explore > 0`, one draw `u` is taken after ranking; when
/// `u < economy_explore` and at least two candidates are eligible (qualified,
/// not the top, and with utility within [`ECONOMY_EXPLORE_MARGIN`] of the
/// top), a second draw picks one of them — weight 2.0 when `n` is under
/// [`LAYER_MIN_SAMPLES`], else 1.0 — and moves it to the front, `explored`.
/// With `economy_explore = 0` the rng is not called.
pub fn score_candidates_with(
    pref: WorkPreference,
    inputs: &[CandidateInput],
    explore: f64,
    economy_explore: f64,
    rng: &mut dyn FnMut() -> f64,
) -> Vec<Scored> {
    let known_tokens: Vec<f64> = inputs.iter().filter_map(|c| c.mean_tokens).collect();
    let avg_tokens = if known_tokens.is_empty() {
        1.0
    } else {
        known_tokens.iter().sum::<f64>() / known_tokens.len() as f64
    };
    // Priced candidates cost `price × estimated tokens` in USD. Without any
    // price this is the old `cost_score × tokens`; when only some are priced,
    // the others' score is mapped to a USD-equivalent so both compare.
    // A candidate with neither a price nor a cost score has an unknown
    // cost: `None`, so it neither earns a penalty nor sets the base.
    let any_priced = inputs.iter().any(|c| c.price.is_some());
    let raw_cost: Vec<Option<f64>> = inputs
        .iter()
        .map(|c| {
            let tokens = c.mean_tokens.unwrap_or(avg_tokens);
            match (c.price, c.cost_score) {
                (Some(price), _) => {
                    Some(priced_cost(price, c.price_cache_in, c.cache_share, tokens))
                }
                (None, Some(score)) if any_priced => Some(
                    priced_cost((cost_score_usd(score), 0.0), None, None, tokens)
                        / (1.0 - OUTPUT_TOKEN_SHARE),
                ),
                (None, Some(score)) => Some(score * tokens),
                (None, None) => None,
            }
        })
        .collect();
    // Cost penalty: one point per multiple over the cheapest candidate,
    // capped (design §12.2). A free cheapest candidate caps any cost.
    // An unknown cost (`None`) earns no penalty and never sets `base_cost`.
    let base_cost = raw_cost
        .iter()
        .flatten()
        .copied()
        .fold(f64::INFINITY, f64::min);
    let cost: Vec<f64> = raw_cost
        .iter()
        .map(|raw| match raw {
            Some(raw) if base_cost > 0.0 => (*raw / base_cost - 1.0).clamp(0.0, COST_PENALTY_CAP),
            Some(raw) if *raw > 0.0 => COST_PENALTY_CAP,
            _ => 0.0,
        })
        .collect();
    // Speed penalty: 0.5 per multiple over the fastest measured latency,
    // the multiple capped (design §12.2). A candidate without latency
    // samples is not charged a speed score at all.
    let known_ms: Vec<f64> = inputs
        .iter()
        .filter_map(|c| c.mean_ms)
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    let base_ms = known_ms.iter().copied().fold(f64::INFINITY, f64::min);
    let speed_of = |ms: f64| 0.5 * ((ms / base_ms - 1.0).clamp(0.0, SPEED_MULTIPLE_CAP - 1.0));
    let time: Vec<f64> = inputs
        .iter()
        .map(|c| {
            c.mean_ms
                .filter(|v| v.is_finite() && *v > 0.0)
                .map_or(0.0, speed_of)
        })
        .collect();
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
            let net_penalty = c.network.penalty.clamp(0.0, 1.5);
            // Tag +1 under Economy and Auto only (design §12.3).
            let tag_bonus = if c.preferred && pref != WorkPreference::HighQuality {
                1.0
            } else {
                0.0
            };
            let idle_bonus = c.idle_bonus.clamp(0.0, IDLE_BONUS_MAX);
            let utility = -(cost[i] + time[i] + net_penalty + penalty) + tag_bonus + idle_bonus;
            Scored {
                id: c.id.clone(),
                p,
                cost: cost[i],
                time: time[i],
                net_penalty,
                penalty,
                balance_penalty,
                idle_ms: c.idle_ms,
                idle_bonus,
                utility,
                est_cost: any_priced.then(|| raw_cost[i]).flatten(),
                cost_known: raw_cost[i].is_some(),
                latency_1h: c.network.median_1h_ms,
                latency_7d: c.network.median_7d_ms,
                explored,
                n: c.n,
                mean,
                close: true,
                layer: c.layer,
                preferred: c.preferred,
                tag_note: None,
                task_tag: None,
            }
        })
        .collect();
    let best = scored.iter().map(|s| s.p).fold(f64::NEG_INFINITY, f64::max);
    for s in &mut scored {
        // A small epsilon keeps a gap of exactly the margin inside.
        s.close = s.p >= best - RELIABILITY_GROUP_MARGIN - 1e-9;
    }
    match pref {
        WorkPreference::Economy => {
            let any_qualified = scored.iter().any(|s| s.p >= QUALIFIED_MIN_SUCCESS);
            scored.sort_by(|a, b| {
                let (qa, qb) = (
                    any_qualified && a.p >= QUALIFIED_MIN_SUCCESS,
                    any_qualified && b.p >= QUALIFIED_MIN_SUCCESS,
                );
                qb.cmp(&qa)
                    .then_with(|| {
                        if qa && qb {
                            b.utility
                                .total_cmp(&a.utility)
                                .then_with(|| b.p.total_cmp(&a.p))
                        } else {
                            // No qualified candidate: the highest success
                            // wins, ties broken by id (design §12.4).
                            b.p.total_cmp(&a.p)
                        }
                    })
                    .then_with(|| a.id.cmp(&b.id))
            });
            if economy_explore > 0.0 && any_qualified && scored.len() > 1 && rng() < economy_explore
            {
                let best_utility = scored[0].utility;
                // Index 0 is the current top; the rest are already ordered.
                let eligible: Vec<(usize, f64)> = scored
                    .iter()
                    .enumerate()
                    .skip(1)
                    .filter(|(_, s)| {
                        s.p >= QUALIFIED_MIN_SUCCESS
                            && s.utility >= best_utility - ECONOMY_EXPLORE_MARGIN - 1e-9
                    })
                    .map(|(i, s)| {
                        let w = if u64::from(s.n) < LAYER_MIN_SAMPLES {
                            ECONOMY_EXPLORE_COLD_WEIGHT
                        } else {
                            1.0
                        };
                        (i, w)
                    })
                    .collect();
                // A single eligible candidate means no exploration.
                if eligible.len() >= 2 {
                    let total: f64 = eligible.iter().map(|(_, w)| w).sum();
                    let mut x = rng().clamp(0.0, 1.0) * total;
                    let mut pick = eligible[eligible.len() - 1].0;
                    for (i, w) in &eligible {
                        if x < *w {
                            pick = *i;
                            break;
                        }
                        x -= w;
                    }
                    let mut chosen = scored.remove(pick);
                    chosen.explored = true;
                    scored.insert(0, chosen);
                }
            }
        }
        // Auto draws Thompson samples; inside the leading group (the
        // draws within [`RELIABILITY_GROUP_MARGIN`] of the best) the
        // total score — tag bonus included — decides, outside it the
        // draw does (design §12.5).
        WorkPreference::Auto => scored.sort_by(|a, b| {
            b.close
                .cmp(&a.close)
                .then_with(|| {
                    if a.close && b.close {
                        b.utility
                            .total_cmp(&a.utility)
                            .then_with(|| b.p.total_cmp(&a.p))
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| b.p.total_cmp(&a.p))
                .then_with(|| a.id.cmp(&b.id))
        }),
        // Reliability first: the leading group via
        // [`RELIABILITY_GROUP_MARGIN`]; inside it a preference-tag match
        // wins first, then the total score; across groups the success
        // estimate decides (design §12.3).
        WorkPreference::HighQuality => scored.sort_by(|a, b| {
            b.close
                .cmp(&a.close)
                .then_with(|| {
                    if a.close && b.close {
                        b.preferred
                            .cmp(&a.preferred)
                            .then_with(|| b.utility.total_cmp(&a.utility))
                            .then_with(|| b.p.total_cmp(&a.p))
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| b.p.total_cmp(&a.p))
                .then_with(|| a.id.cmp(&b.id))
        }),
    }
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
    if !excluded.is_empty() {
        line.push_str(&format!(" · excluded: {}", excluded.join(", ")));
    }
    truncate_route_reason(line)
}

/// Cap a rendered route reason at [`ROUTE_REASON_MAX`] characters.
pub fn truncate_route_reason(mut line: String) -> String {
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
                    // Never "costlier" when either side's cost is
                    // unknown: there is nothing to compare.
                    (
                        if o.cost_known && c.cost_known {
                            o.cost - c.cost
                        } else {
                            f64::NEG_INFINITY
                        },
                        "costlier",
                    ),
                    (o.time - c.time, "slower"),
                    (o.net_penalty - c.net_penalty, "network"),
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

/// Archive every candidate in scored order: id/selection, success estimate,
/// total score, the cost
/// and speed penalties, the network penalty with the hour/7-day
/// first-byte medians behind it, and the tag match (design §12.8).
pub fn route_candidates_json(
    scored: &[Scored],
    chosen: &str,
    pref: WorkPreference,
) -> serde_json::Value {
    use serde_json::json;
    let r = |v: f64| (v * 1000.0).round() / 1000.0;
    let rows = scored
        .iter()
        .map(|s| {
            json!({
                "id": s.id, "selected": s.id == chosen, "mean": s.mean,
                "p": r(s.p), "utility": r(s.utility), "n": s.n, "explored": s.explored,
                "sample_kind": if s.explored { Some("exploration") }
                    else if pref == WorkPreference::Auto && scored.len() > 1 { Some("Thompson") }
                    else { None },
                "close": s.close, "layer": s.layer, "preferred": s.preferred,
                "est_cost": s.est_cost.map(r),
                "cost_known": s.cost_known,
                "latency_1h": s.latency_1h, "latency_7d": s.latency_7d,
                "net_penalty": r(s.net_penalty),
                "cost_penalty": r(s.cost), "time_penalty": r(s.time),
                "pressure": r(s.penalty),
                "idle_ms": s.idle_ms, "idle_bonus": r(s.idle_bonus),
            })
        })
        .collect();
    serde_json::Value::Array(rows)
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

/// One initial attempt, then at most three retries for SQLite contention.
fn retry_stats<T>(
    mut query: impl FnMut() -> rusqlite::Result<T>,
    mut backoff: impl FnMut(std::time::Duration),
) -> rusqlite::Result<T> {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    for delay_ms in [10, 20, 40] {
        match query() {
            Err(ref e) if matches!(e.sqlite_error_code(), Some(DatabaseBusy | DatabaseLocked)) => {
                backoff(std::time::Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    query()
}

/// Shared read contract for routing datasets: `None` means not initialized,
/// and `Err` means unavailable. The closure must be safe to retry.
pub(crate) fn read_routing_stats<T>(
    path: &std::path::Path,
    mut query: impl FnMut(&crate::stats::tool_durations::Store) -> rusqlite::Result<T>,
) -> Result<Option<T>, String> {
    use crate::stats::tool_durations::Store;
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("stats store: {e}")),
        Ok(_) => {}
    }
    retry_stats(
        || {
            let store = Store::open_read_only(path, std::time::Duration::from_millis(25))?;
            query(&store).map(Some)
        },
        std::thread::sleep,
    )
    .map_err(crate::stats::sql_err)
}

pub(crate) fn routing_stats_path() -> Result<Option<std::path::PathBuf>, String> {
    if cfg!(test) && crate::paths::base_override().is_none() {
        return Ok(None);
    }
    crate::stats::db_path()
        .map(Some)
        .ok_or_else(|| "cannot resolve NANOPI_HOME".into())
}

/// Fresh completion timestamps, keyed by the exact worker account/model.
/// None means the history store is missing or unavailable.
pub(crate) fn load_worker_last_used() -> Result<Option<BTreeMap<(String, String), i64>>, String> {
    let Some(path) = routing_stats_path()? else {
        return Ok(None);
    };
    read_routing_stats(&path, |s| s.query_worker_last_used())
}

/// Decay-weighted outcomes; successful queries are cached for 60 s per path.
pub(crate) fn load_outcomes(now_ms: i64) -> Result<Vec<crate::stats::outcome::OutcomeAgg>, String> {
    routing_stats_path()?.map_or_else(|| Ok(Vec::new()), |path| load_outcomes_in(&path, now_ms))
}

fn load_outcomes_in(
    path: &std::path::Path,
    now_ms: i64,
) -> Result<Vec<crate::stats::outcome::OutcomeAgg>, String> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    type Cached = std::collections::HashMap<
        std::path::PathBuf,
        (Instant, Vec<crate::stats::outcome::OutcomeAgg>),
    >;
    static CACHE: Mutex<Option<Cached>> = Mutex::new(None);
    {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, rows)) = cache.as_ref().and_then(|c| c.get(path)) {
            if at.elapsed() < Duration::from_secs(60) {
                return Ok(rows.clone());
            }
        }
    }
    let Some(rows) = read_routing_stats(path, |s| {
        s.query_outcome_stats(now_ms, crate::stats::outcome::OUTCOME_HALF_LIFE_DAYS)
    })?
    else {
        return Ok(Vec::new());
    };
    let rows = routable_outcomes(rows);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(Default::default);
    cache.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
    cache.insert(path.to_path_buf(), (Instant::now(), rows.clone()));
    Ok(rows)
}

/// Recent per-model outcomes on task `tag` (design §6.4).
/// What routing knows about one model's network (design §12.6): the
/// median network first-byte (headers) over the last hour and over the
/// last 7 days, plus the penalty those ratios earn. Keyed by the
/// `model_responses` id (`account/model`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetworkStats {
    pub median_1h_ms: Option<u64>,
    pub median_7d_ms: Option<u64>,
    /// 0–1.5 (design §12.6).
    pub penalty: f64,
}

/// Network penalty windows: last hour vs the 7-day baseline (design §12.6).
const NETWORK_WINDOW_1H_MS: i64 = 3_600_000;
const NETWORK_WINDOW_7D_MS: i64 = 7 * 24 * 3_600_000;

/// Samples the last hour needs before any network penalty applies
/// (design §12.6: fewer than 10 is no judgement at all).
const NETWORK_MIN_SAMPLES_1H: usize = 10;

/// Median of the values (order irrelevant); `None` for none.
fn median(values: &[u64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    Some(if sorted.len() % 2 == 1 {
        sorted[mid] as f64
    } else {
        (sorted[mid - 1] as f64 + sorted[mid] as f64) / 2.0
    })
}

/// The design §12.6 penalty: the last hour's first-byte median at
/// ≥1.5× its own 7-day median costs 0.5 (≥2.5× costs 1), retries or
/// failures over 20% of the hour's requests cost another 0.5, the
/// total is capped at 1.5, and under [`NETWORK_MIN_SAMPLES_1H`]
/// samples the hour is not judged at all. Only network first-byte
/// (`headers_ms`) counts — never the model's thinking/body time.
pub(crate) fn network_penalty(
    headers_1h: &[u64],
    n_1h: usize,
    bad_1h: usize,
    median_7d: Option<u64>,
) -> f64 {
    if n_1h < NETWORK_MIN_SAMPLES_1H {
        return 0.0;
    }
    let mut penalty: f64 = 0.0;
    if let (Some(m1), Some(m7)) = (median(headers_1h), median_7d) {
        if m7 > 0 {
            let ratio = m1 / m7 as f64;
            if ratio >= 2.5 {
                penalty += 1.0;
            } else if ratio >= 1.5 {
                penalty += 0.5;
            }
        }
    }
    if n_1h > 0 && bad_1h as f64 / n_1h as f64 > 0.2 {
        penalty += 0.5;
    }
    penalty.min(1.5)
}

/// [`NetworkStats`] per model from the last 7 days of `rows` as of
/// `now_ms`. Time medians only count successful requests with headers
/// (the store's own rule: failures are never a time statistic); the
/// hour's sample and bad counts take every request.
pub(crate) fn compute_network_stats(
    rows: &[crate::stats::model_response::NetRow],
    now_ms: i64,
) -> BTreeMap<String, NetworkStats> {
    // model → (headers 7d, headers 1h, requests 1h, retries-or-failed 1h)
    let mut by_model: BTreeMap<String, (Vec<u64>, Vec<u64>, usize, usize)> = BTreeMap::new();
    for row in rows {
        let in_1h = row.at >= now_ms - NETWORK_WINDOW_1H_MS;
        let slot = by_model.entry(row.model.clone()).or_default();
        if row.ok {
            if let Some(ms) = row.headers_ms {
                slot.0.push(ms);
                if in_1h {
                    slot.1.push(ms);
                }
            }
        }
        if in_1h {
            slot.2 += 1;
            if !row.ok || row.retries > 0 {
                slot.3 += 1;
            }
        }
    }
    by_model
        .into_iter()
        .map(|(id, (h7, h1, n_1h, bad_1h))| {
            let round = |v: Option<f64>| v.map(|v| v.round() as u64);
            let median_7d = round(median(&h7));
            let penalty = network_penalty(&h1, n_1h, bad_1h, median_7d);
            (
                id,
                NetworkStats {
                    median_1h_ms: round(median(&h1)),
                    median_7d_ms: median_7d,
                    penalty,
                },
            )
        })
        .collect()
}

/// Network stats for every model seen in the last 7 days, read through
/// [`read_routing_stats`] (read-only open, contention retried). No
/// store means no rows — an empty map, not an error.
pub(crate) fn network_stats(now_ms: i64) -> Result<BTreeMap<String, NetworkStats>, String> {
    let Some(path) = routing_stats_path()? else {
        return Ok(BTreeMap::new());
    };
    let rows = read_routing_stats(&path, |s| s.network_rows(now_ms - NETWORK_WINDOW_7D_MS))?
        .unwrap_or_default();
    Ok(compute_network_stats(&rows, now_ms))
}

/// Drop test-fixture and unknown-identity rows (todo 0.19.1 #6): routing
/// never learns from them; `/stats outcomes` still shows them, labelled.
pub(crate) fn routable_outcomes(
    rows: Vec<crate::stats::outcome::OutcomeAgg>,
) -> Vec<crate::stats::outcome::OutcomeAgg> {
    rows.into_iter()
        .filter(|o| crate::stats::outcome::routable_identity(&o.account, &o.model))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests;
