//! Idle-model rotation at the accepted-dispatch boundary.
//!
//! [`select_profile_worker`] only ranks: it leaves a [`RotationPool`] behind,
//! and [`RotationPool::commit`] takes the one rotation decision of a dispatch
//! once it has passed every validation. Pinned, internal, superseding and
//! retried dispatches never get here.

use super::*;
use crate::stats::rotation::{commit_dispatch, PickKind, RotationCandidate, RotationRequest};
use crate::worker_routing::Scored;

/// Economy rotates only to a model whose estimated cost is known and at most
/// this many times the cheapest known estimate among the healthy, usable
/// candidates.
const ECONOMY_COST_CEILING: f64 = 2.0;

/// The ranking a dispatch was decided on.
pub(crate) struct RotationPool {
    /// The ordinary pick, then every model ranked behind it.
    pub(super) ranked: Vec<WorkerModel>,
    pub(super) scored: Vec<Scored>,
    pub(super) latency: BTreeMap<String, crate::provider::latency::Stats>,
    pub(super) excluded: Vec<String>,
    /// Blocked or unreachable before ranking, as `id: reason`.
    pub(super) blocked: Vec<String>,
}

impl RotationPool {
    /// Count this dispatch and, when a rotation is due, move `endpoint`,
    /// `route`, `fallbacks` and `diagnostics` to the rotated model.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn commit(
        self,
        l: &Launcher,
        dispatch_id: &str,
        difficulty: Difficulty,
        endpoint: &mut ResolvedEndpoint,
        route: &mut RouteRecord,
        fallbacks: &mut Vec<WorkerModel>,
        diagnostics: &mut crate::agent::brief::RouteDiagnostics,
    ) {
        let (Some(routing), Some(parent)) = (&l.spec.routing, &l.spec.parent) else {
            return;
        };
        let Some(leader) = self.ranked.first() else {
            return;
        };
        let preference = routing.scoring_preference();
        let policy = &routing.scoring;
        let mode = policy.mode(preference);
        let resolve = |m: &WorkerModel| {
            if let Some(block) = worker_block(&l.registry, &l.spec, &m.account, &m.model) {
                return Err(block);
            }
            routing
                .endpoint(parent, m, |k| std::env::var(k).ok())
                .map_err(|_| "endpoint unavailable".to_string())
        };
        // Capability and availability refusals read `id: reason`.
        let mut excluded: Vec<Value> = self
            .excluded
            .iter()
            .chain(&self.blocked)
            .map(|e| match e.split_once(": ") {
                Some((id, reason)) => json!({"id": id, "reason": reason}),
                None => json!({"reason": e}),
            })
            .collect();
        // (model, its score row, its snapshot); the ordinary pick first.
        let mut usable = Vec::new();
        for (i, m) in self.ranked.iter().enumerate() {
            let Some(s) = self.scored.iter().find(|s| s.id == m.id) else {
                continue;
            };
            if i > 0 {
                if let Err(why) = resolve(m) {
                    excluded.push(json!({"id": m.id, "reason": why}));
                    continue;
                }
            }
            usable.push((
                m,
                s,
                RotationCandidate::from_scored(&m.account, &m.model, s),
            ));
        }
        let economy = preference == crate::config::WorkPreference::Economy;
        let ceiling = economy
            .then(|| {
                usable
                    .iter()
                    .filter(|(_, _, c)| c.healthy)
                    .filter_map(|(_, s, _)| s.est_cost)
                    .min_by(f64::total_cmp)
                    .map(|cheapest| cheapest * ECONOMY_COST_CEILING)
            })
            .flatten();
        let mut models = Vec::new();
        let mut candidates = Vec::new();
        for (m, s, mut c) in usable {
            let over_cost = economy
                && !s
                    .est_cost
                    .zip(ceiling)
                    .is_some_and(|(cost, max)| cost <= max);
            let why = if !c.healthy {
                Some("unhealthy")
            } else if c.load > 0.0 {
                Some("busy")
            } else if over_cost && s.est_cost.is_none() {
                Some("cost unknown")
            } else if over_cost {
                Some("above economy cost ceiling")
            } else {
                None
            };
            if let Some(why) = why {
                excluded.push(json!({"id": m.id, "reason": why}));
            }
            // The ordinary pick stays at index 0 whatever it costs, but must
            // not use up the rotation of a model within the ceiling.
            if !over_cost || models.is_empty() {
                c.healthy &= !over_cost;
                models.push(m);
                candidates.push(c);
            }
        }
        let path = crate::worker_routing::routing_stats_path().unwrap_or_else(|e| {
            crate::note!("nanopi: debug: rotation store unavailable: {e}");
            None
        });
        let Some(pick) = commit_dispatch(
            path.as_deref(),
            policy,
            &RotationRequest {
                dispatch_id,
                preference,
                difficulty,
                candidates: &candidates,
                now_ms: chrono::Utc::now().timestamp_millis(),
            },
        ) else {
            return;
        };
        let counter = pick.counter;
        let (mut outcome, detail) = match &pick.kind {
            PickKind::Ordinary if !policy.idle_rotation => ("disabled", None),
            PickKind::Ordinary if counter.is_none() => ("not_counted", None),
            PickKind::Ordinary if counter.is_some_and(|c| c.count >= c.interval) => {
                ("ordinary", Some("no new or idle candidate".to_string()))
            }
            PickKind::Ordinary => ("ordinary", None),
            PickKind::New => ("new", None),
            PickKind::Overdue => ("overdue", None),
            PickKind::Replayed => ("replayed", None),
            PickKind::Unavailable(e) => ("unavailable", Some(e.clone())),
        };
        let rank = |id: &str| self.scored.iter().position(|s| s.id == id).map(|i| i + 1);
        let mut chosen = leader;
        if pick.index > 0 {
            let m = models[pick.index];
            // Pre-filtered above; should it stop resolving now, the ordinary
            // pick stands.
            match resolve(m) {
                Ok(ep) => {
                    *endpoint = ep;
                    chosen = m;
                }
                Err(why) => {
                    outcome = "ordinary";
                    excluded.push(json!({"id": m.id, "reason": why}));
                }
            }
        }
        let rotation = json!({
            "outcome": outcome,
            "detail": detail,
            "count": counter.map(|c| c.count),
            "limit": mode.rotation_interval,
            "idle_hours": mode.idle_hours,
            "chosen_idle_ms": counter.and_then(|c| c.idle_ms),
            "cost_ceiling": ceiling,
            "excluded": excluded,
        });
        if let Some(meta) = diagnostics.route_meta.as_mut() {
            meta["chosen"] = json!(chosen.id);
            meta["score_leader"] = json!(leader.id);
            meta["chosen_rank"] = json!(rank(&chosen.id));
            meta["rotation"] = rotation;
        }
        // The ordinary pick's route already says why. Any other choice,
        // replayed ones included, moved the endpoint: the route must follow.
        if chosen.id == leader.id {
            return;
        }
        let idle = match (&pick.kind, counter.and_then(|c| c.idle_ms)) {
            (PickKind::Replayed, _) => "repeated".into(),
            (_, Some(ms)) => format!("idle {}h", ms / 3_600_000),
            (_, None) => "new".into(),
        };
        let reason = crate::worker_routing::truncate_route_reason(format!(
            "{} rotation ({idle}): {} over score leader {} · {}",
            preference.label(),
            chosen.id,
            leader.id,
            crate::worker_routing::route_reason(
                preference,
                routing.weights(),
                &self.scored,
                &leader.id,
                &self.excluded,
            )
        ));
        route.account = Some(chosen.account.clone());
        route.model = Some(chosen.model.clone());
        route.reason = Some(reason.clone());
        *fallbacks = self
            .ranked
            .iter()
            .filter(|next| next.id != chosen.id && routing.may_fallback(chosen, next))
            .cloned()
            .collect();
        let stats = self.latency.get(&chosen.id);
        diagnostics.completion_ms =
            stats.and_then(|s| s.mean_complete_ms().map(|ms| ms.round() as u64));
        diagnostics.completion_samples = stats
            .filter(|_| diagnostics.completion_ms.is_some())
            .map(|s| s.complete_count());
        let score = self.scored.iter().find(|s| s.id == chosen.id);
        diagnostics.success = score.map(|s| s.components.success);
        diagnostics.samples = score.map(|s| s.n);
        diagnostics.runner_up = self
            .scored
            .iter()
            .find(|s| s.id != chosen.id)
            .map(|s| s.id.clone());
        if let Some(meta) = diagnostics.route_meta.as_mut() {
            meta["reason"] = json!(reason);
            meta["candidates"] = crate::worker_routing::route_candidates_json(
                &self.scored,
                &chosen.id,
                routing.weights(),
            );
        }
    }
}
