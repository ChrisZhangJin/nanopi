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
        (
            "verifier",
            None,
            Some("beta/org/custom"),
            "claude-sonnet-4-5",
            "override",
        ),
        (
            "agent",
            Some("verifier"),
            None,
            "claude-sonnet-4-5",
            "override",
        ),
        (
            "agent",
            None,
            Some("beta/org/custom"),
            "org/custom",
            "agent_file",
        ),
        ("agent", None, None, "gpt-5.4", "default"),
    ] {
        let (selected, route) = r
            .resolve(&ep, Difficulty::Easy, name, role, file, None, key)
            .unwrap();
        assert_eq!(selected.model, expected);
        assert_eq!(route.source.as_deref(), Some(source));
        assert_eq!(
            selected.api_key,
            if selected.account_id == "beta" {
                "fixture-beta"
            } else {
                "fixture-alpha"
            }
        );
    }
    let err = r
        .resolve(
            &ep,
            Difficulty::Easy,
            "agent",
            None,
            Some("beta/outside"),
            None,
            key,
        )
        .unwrap_err();
    assert!(err.contains("alpha/gpt-5.4, beta/claude-sonnet-4-5, beta/org/custom"));
    assert!(!err.contains("outside"));
}

#[test]
fn auto_without_pin_repeats_its_pick_and_pins_win() {
    let (home, store, mut cfg, ep) = fixture();
    cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Auto);
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    // Only the roster is a worker: no external service can be picked.
    assert_eq!(
        r.ids(),
        ["alpha/gpt-5.4", "beta/claude-sonnet-4-5", "beta/org/custom"]
    );
    let pick = || {
        let (_, route) = r
            .resolve(&ep, Difficulty::Easy, "agent", None, None, None, key)
            .unwrap();
        assert_eq!(route.source.as_deref(), Some("auto"));
        route.model.unwrap()
    };
    let first = pick();
    assert!((0..50).all(|_| pick() == first));
    // Pins still win under Auto.
    let (e, route) = r
        .resolve(&ep, Difficulty::Easy, "verifier", None, None, None, key)
        .unwrap();
    assert_eq!(
        (e.model.as_str(), route.source.as_deref()),
        ("claude-sonnet-4-5", Some("override"))
    );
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
    let (e, route) = r
        .resolve(&ep, Difficulty::Easy, "agent", None, None, None, key)
        .unwrap();
    assert_eq!(
        (
            e.account_id.as_str(),
            e.model.as_str(),
            route.source.as_deref()
        ),
        ("alpha", "gpt-5.4", Some("default"))
    );
    // An agent file may still pin a pool model, or the orchestrator's own.
    let (e, _) = r
        .resolve(
            &ep,
            Difficulty::Easy,
            "agent",
            None,
            Some("beta/claude-sonnet-4-5"),
            None,
            key,
        )
        .unwrap();
    assert_eq!(e.api_key, "fixture-beta");
    assert!(r
        .resolve(
            &ep,
            Difficulty::Easy,
            "agent",
            None,
            Some("alpha/gpt-5.4"),
            None,
            key
        )
        .is_ok());
    // A project pool narrows the alternatives, not the implicit default.
    let project: Config = toml::from_str("[workers]\npool=['beta/org/custom']").unwrap();
    assert!(r
        .resolve(
            &ep,
            Difficulty::Easy,
            "agent",
            None,
            None,
            project.workers.as_ref(),
            key
        )
        .is_ok());
    assert!(r
        .resolve(
            &ep,
            Difficulty::Easy,
            "agent",
            None,
            Some("beta/claude-sonnet-4-5"),
            project.workers.as_ref(),
            key
        )
        .is_err());
    // Empty pool: only the orchestrator model; nothing to choose.
    cfg.workers.as_mut().unwrap().pool = Some(vec![]);
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    assert_eq!(r.ids(), ["alpha/gpt-5.4"]);
    assert!(!r.has_choice());
    assert!(r
        .resolve(&ep, Difficulty::Easy, "agent", None, None, None, key)
        .is_ok());
}

#[test]
fn implicit_default_follows_model_switch_but_explicit_default_wins() {
    let (home, store, mut cfg, ep) = fixture();
    cfg.workers.as_mut().unwrap().default = None;
    cfg.workers.as_mut().unwrap().pool = Some(vec![]);
    // `/model beta/claude-sonnet-4-5` rebuilds routing with the new parent.
    let switched = store
        .resolve_model(&"beta/claude-sonnet-4-5".parse().unwrap(), "alpha", key)
        .unwrap();
    let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &switched).unwrap();
    assert_eq!(r.default_id, "beta/claude-sonnet-4-5");
    assert_eq!(r.ids(), ["beta/claude-sonnet-4-5"]);
    let (e, _) = r
        .resolve(&switched, Difficulty::Easy, "agent", None, None, None, key)
        .unwrap();
    assert_eq!(
        (e.account_id.as_str(), e.model.as_str(), e.api_key.as_str()),
        ("beta", "claude-sonnet-4-5", "fixture-beta")
    );
    // A raw provider id on the current account (no store entry needed).
    let raw = ResolvedEndpoint {
        model: "org/opaque".into(),
        ..ep.clone()
    };
    let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &raw).unwrap();
    let (e, _) = r
        .resolve(&raw, Difficulty::Easy, "agent", None, None, None, key)
        .unwrap();
    assert_eq!(
        (e.model.as_str(), e.api_key.as_str()),
        ("org/opaque", "fixture-alpha")
    );
    // Back-compat: a hand-written default still decides, whatever the parent.
    let w = cfg.workers.as_mut().unwrap();
    w.default = Some("beta/org/custom".parse().unwrap());
    w.pool = None;
    let r = WorkerRouting::new(home.path(), store, &cfg, &switched).unwrap();
    assert!(!r.default_is_own());
    assert_eq!(r.default_id, "beta/org/custom");
    let (e, route) = r
        .resolve(&switched, Difficulty::Easy, "agent", None, None, None, key)
        .unwrap();
    assert_eq!(
        (e.model.as_str(), route.source.as_deref()),
        ("org/custom", Some("default"))
    );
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

#[test]
fn ceiling_caps_cannot_loosen_account_setting() {
    let (home, _store, mut cfg, ep) = fixture();
    AccountStore::set_model_max_difficulty(home.path(), "alpha", "gpt-5.4", Difficulty::Easy)
        .unwrap();
    let store = AccountStore::load_in(home.path()).unwrap();
    cfg.workers.as_mut().unwrap().max_difficulty =
        Some([("alpha/gpt-5.4".into(), Difficulty::Hard)].into());
    let routing = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let model = routing
        .models
        .iter()
        .find(|m| m.id == "alpha/gpt-5.4")
        .unwrap();
    assert_eq!(model.max_difficulty, Difficulty::Easy);
    assert!(!routing
        .eligible(None, Difficulty::Medium)
        .iter()
        .any(|m| m.id == model.id));
    assert!(routing
        .select(Difficulty::Hard, "agent", None, None, None)
        .is_err());
}

/// Excluded models never reach scoring: the cheapest model is above the
/// task's ceiling, so cost normalization uses the eligible set only.
#[test]
fn difficulty_filter_precedes_scoring_normalization() {
    let (home, _s, mut cfg, ep) = fixture();
    cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Auto);
    let acct = crate::account::AccountStore::set_model_price;
    acct(home.path(), "alpha", "gpt-5.4", Some((0.01, 0.01))).unwrap();
    acct(home.path(), "beta", "claude-sonnet-4-5", Some((1.0, 1.0))).unwrap();
    acct(home.path(), "beta", "org/custom", Some((2.0, 2.0))).unwrap();
    AccountStore::set_model_max_difficulty(home.path(), "alpha", "gpt-5.4", Difficulty::Easy)
        .unwrap();
    let store = AccountStore::load_in(home.path()).unwrap();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let (ranked, latency) = (r.eligible(None, Difficulty::Medium), r.latency());
    assert!(!ranked.iter().any(|m| m.id == "alpha/gpt-5.4"));
    assert_eq!(r.difficulty_excluded(None, Difficulty::Medium).len(), 1);
    let scored = r.score(&ranked, Difficulty::Medium, &latency, &[], |_| 0.0);
    let cost = |id: &str| find(&scored, id).components.cost;
    assert_eq!(
        cost("beta/claude-sonnet-4-5"),
        1.0,
        "cheapest eligible is the base"
    );
    assert!((cost("beta/org/custom") - 0.5).abs() < 1e-9);
}

/// Default and pinned (override) paths use the same effective ceiling.
#[test]
fn account_ceiling_applies_to_default_and_override_paths() {
    let (home, _s, cfg, ep) = fixture();
    AccountStore::set_model_max_difficulty(home.path(), "alpha", "gpt-5.4", Difficulty::Easy)
        .unwrap();
    AccountStore::set_model_max_difficulty(
        home.path(),
        "beta",
        "claude-sonnet-4-5",
        Difficulty::Medium,
    )
    .unwrap();
    let store = AccountStore::load_in(home.path()).unwrap();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let default_err = r
        .select(Difficulty::Medium, "agent", None, None, None)
        .unwrap_err();
    assert!(default_err.contains("easy"), "{default_err}");
    assert!(r
        .select(Difficulty::Easy, "agent", None, None, None)
        .is_ok());
    let pinned_err = r
        .select(Difficulty::Hard, "verifier", None, None, None)
        .unwrap_err();
    assert!(pinned_err.contains("takes at most medium"), "{pinned_err}");
    // A one-step task declared hard: the cause is the declaration, not steps.
    let declared = crate::agent::difficulty::TaskRating {
        steps: 1,
        declared: Some(Difficulty::Hard),
        ..Default::default()
    };
    for name in ["agent", "verifier"] {
        let err = r
            .select(declared.clone(), name, None, None, None)
            .unwrap_err();
        assert!(err.contains("declared hard"), "{err}");
        assert!(
            !err.contains("plan steps") && !err.contains("tasks takes at most"),
            "{err}"
        );
    }
    assert!(r
        .select(Difficulty::Medium, "verifier", None, None, None)
        .is_ok());
}

/// A refusal names the answers that added most points; when only the step
/// count is to blame it keeps the split-by-steps advice. Neither hints at
/// answering differently.
#[test]
fn refusals_name_the_top_answers_or_the_step_count() {
    use crate::agent::difficulty::{Answers, Assessment, TaskRating};
    let task = |yes: &[&str], files_changed, steps| TaskRating {
        steps,
        declared: None,
        assessment: Some(Assessment::new(
            &active_rubric(),
            Answers {
                answers: yes.iter().map(|id| (id.to_string(), true)).collect(),
                files_changed,
            },
            "r".into(),
            steps,
        )),
    };
    let both = |t: TaskRating, max| {
        [
            difficulty_error(&active_rubric(), t.clone(), Some(max)),
            pinned_difficulty_error(&active_rubric(), "a/m", max, t),
        ]
    };
    let hard = task(
        &[
            "new_tests",
            "no_single_check",
            "open_design",
            "cross_module",
        ],
        0,
        2,
    );
    for err in both(hard, Difficulty::Medium) {
        assert!(
            err.contains(
                "score 10, mostly from open_design +4, no_single_check +3, cross_module +2)"
            ),
            "{err}"
        );
        assert!(
            err.contains("settle the design or find the cause first"),
            "{err}"
        );
        assert!(err.contains("stronger"), "{err}");
        assert!(
            !err.contains("answer")
                && !err.contains("plan steps")
                && !err.contains("tasks takes at most"),
            "{err}"
        );
    }
    for err in both(task(&["no_pattern"], 10, 4), Difficulty::Easy) {
        assert!(err.contains("files_changed +2, no_pattern +1"), "{err}");
    }
    for err in both(task(&["new_tests"], 0, 9), Difficulty::Medium) {
        assert!(err.contains("at most 8 steps"), "{err}");
        assert!(!err.contains("new_tests"), "{err}");
    }
}

/// The idle age comes from an injected clock and is recorded, not scored:
/// running = 0, future timestamp = 0, never used = known without an age,
/// unreadable history = unknown.
#[test]
fn idle_age_is_recorded_but_never_scored() {
    let (home, store, cfg, ep) = fixture();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let candidates = r.eligible(None, Difficulty::Easy);
    let now = 1_800_000_000_000i64;
    let key = |a: &str, m: &str| (a.to_string(), m.to_string());
    let hist: BTreeMap<_, _> = [
        (key("alpha", "gpt-5.4"), now + 5_000),
        (key("beta", "org/custom"), now - 12 * 3_600_000),
    ]
    .into();
    let score = |last: Option<&BTreeMap<(String, String), i64>>, busy: &str| {
        r.score_tagged_with_idle(
            &candidates,
            Difficulty::Easy,
            &BTreeMap::new(),
            &[],
            None,
            &BTreeMap::new(),
            last,
            now,
            |m| if m.id == busy { 0.5 } else { 0.0 },
        )
    };
    let idle = |s: &[Scored], id: &str| (find(s, id).idle_ms, find(s, id).idle_known);
    let with = score(Some(&hist), "beta/claude-sonnet-4-5");
    assert_eq!(idle(&with, "alpha/gpt-5.4"), (Some(0), true), "future");
    assert_eq!(idle(&with, "beta/org/custom"), (Some(12 * 3_600_000), true));
    assert_eq!(idle(&with, "beta/claude-sonnet-4-5"), (Some(0), true));
    let never = score(Some(&BTreeMap::new()), "");
    assert_eq!(idle(&never, "beta/org/custom"), (None, true));
    let unknown = score(None, "");
    assert_eq!(idle(&unknown, "beta/org/custom"), (None, false));
    let totals = |s: &[Scored]| {
        s.iter()
            .map(|s| (s.id.clone(), s.total))
            .collect::<Vec<_>>()
    };
    assert_eq!(totals(&never), totals(&unknown));
    assert_eq!(totals(&score(Some(&hist), "")), totals(&unknown));
}

/// The model ceiling: frontier `hard`, others `medium`, profile
/// `[workers.max_difficulty]` overrides by exact id.
#[test]
fn max_difficulty_defaults_to_frontier_rule_and_profile_overrides() {
    let (home, store, mut cfg, ep) = fixture();
    let w = cfg.workers.as_mut().unwrap();
    w.pool
        .as_mut()
        .unwrap()
        .push("beta/claude-opus-5-5".parse().unwrap());
    w.max_difficulty = Some([("beta/org/custom".to_string(), Difficulty::Easy)].into());
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let max = |id: &str| r.models.iter().find(|m| m.id == id).unwrap().max_difficulty;
    assert_eq!(max("beta/claude-opus-5-5"), Difficulty::Hard);
    assert_eq!(max("alpha/gpt-5.4"), Difficulty::Hard);
    assert_eq!(max("beta/org/custom"), Difficulty::Easy);
}

/// Routing filters by task difficulty before the preference order:
/// hard → frontier only; medium → every model that takes medium;
/// nothing eligible → the error names the highest available.
#[test]
fn routing_filters_by_difficulty_hard_medium_and_none() {
    let (home, store, mut cfg, ep) = fixture();
    cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Auto);
    let workers = cfg.workers.as_mut().unwrap();
    workers.max_difficulty = Some(
        [
            ("alpha/gpt-5.4".to_string(), Difficulty::Medium),
            ("beta/claude-sonnet-4-5".to_string(), Difficulty::Medium),
            ("beta/org/custom".to_string(), Difficulty::Medium),
        ]
        .into(),
    );
    workers
        .pool
        .as_mut()
        .unwrap()
        .push("beta/claude-opus-5-5".parse().unwrap());
    let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
    let ids = |d| {
        r.eligible(None, d)
            .iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(Difficulty::Hard), ["beta/claude-opus-5-5"]);
    assert_eq!(ids(Difficulty::Medium).len(), 4);
    for _ in 0..50 {
        let (e, route) = r
            .resolve(&ep, Difficulty::Hard, "agent", None, None, None, key)
            .unwrap();
        assert_eq!(
            (e.model.as_str(), route.source.as_deref()),
            ("claude-opus-5-5", Some("auto"))
        );
    }
    // An override below the task's difficulty is refused, not swapped.
    let err = r
        .resolve(&ep, Difficulty::Hard, "verifier", None, None, None, key)
        .unwrap_err();
    assert!(
        err.contains("beta/claude-sonnet-4-5")
            && err.contains("at most medium")
            && err.contains("chain"),
        "{err}"
    );
    assert!(r
        .resolve(&ep, Difficulty::Medium, "verifier", None, None, None, key)
        .is_ok());
    // No frontier model: hard has no candidate; the error says medium = 8 steps.
    cfg.workers.as_mut().unwrap().pool.as_mut().unwrap().pop();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    assert!(r.eligible(None, Difficulty::Hard).is_empty());
    assert_eq!(
        r.highest_difficulty(None, |_| true),
        Some(Difficulty::Medium)
    );
    let err = r
        .resolve(&ep, Difficulty::Hard, "agent", None, None, None, key)
        .unwrap_err();
    assert!(
        err.contains("highest difficulty available now is medium (at most 8 steps"),
        "{err}"
    );
    assert!(err.contains("chain") && err.contains("parallel"), "{err}");
    assert_eq!(
        difficulty_error(&active_rubric(), Difficulty::Easy, None),
        "No worker models are available in the active profile/project pool"
    );
}

#[test]
fn wildcard_pool_excludes_non_chat_but_explicit_pin_wins() {
    let (home, store, mut cfg, ep) = fixture();
    let alpha = &store.accounts()["alpha"];
    discovery::seed_cache(
        home.path(),
        "alpha",
        alpha,
        &[
            "gpt-5.4",
            "openai/gpt-5",
            "tts-1",
            "gpt-image-1",
            "openai/high/1024-x-1024/gpt-image-1",
            "text-embedding-3-small",
            "whisper-1",
        ],
    );
    let all = discovered(home.path(), &store);
    assert!(all.iter().all(|m| crate::models::is_chat_model(&m.model)));
    // Prefixed id gets catalogue tags, so the wildcard picks it up.
    assert!(all
        .iter()
        .any(|m| m.id == "alpha/openai/gpt-5" && m.tags != Tags::EMPTY));
    let w = cfg.workers.as_mut().unwrap();
    w.pool = Some(vec![
        "alpha/*".parse().unwrap(),
        "alpha/whisper-1".parse().unwrap(),
    ]);
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let ids = r.ids();
    assert!(ids.contains(&"alpha/gpt-5.4") && ids.contains(&"alpha/openai/gpt-5"));
    for hidden in [
        "alpha/tts-1",
        "alpha/gpt-image-1",
        "alpha/text-embedding-3-small",
    ] {
        assert!(!ids.contains(&hidden), "{hidden} leaked into {ids:?}");
    }
    assert!(ids.contains(&"alpha/whisper-1"), "explicit pin is honoured");
}
fn cand(id: &str, prior: f64, s: f64, f: f64, cost: f64) -> CandidateInput {
    CandidateInput {
        id: id.into(),
        tier_prior: prior,
        w_succ: s,
        w_fail: f,
        n: (s + f) as u32,
        cost_score: Some(cost),
        price: None,
        price_cache_in: None,
        cache_share: None,
        mean_tokens: None,
        mean_ms: None,
        load: 0.0,
        idle_ms: None,
        idle_known: true,
        low_balance: 0.0,
        layer: "account/model/difficulty",
        network: NetworkStats::default(),
        preferred: false,
    }
}

fn order(s: &[Scored]) -> Vec<&str> {
    s.iter().map(|s| s.id.as_str()).collect()
}

fn weights(pref: WorkPreference) -> RoutingWeights {
    RoutingPolicy::default().mode(pref).weights
}

fn score(pref: WorkPreference, inputs: &[CandidateInput]) -> Vec<Scored> {
    score_candidates(&weights(pref), inputs)
}

fn find<'a>(s: &'a [Scored], id: &str) -> &'a Scored {
    s.iter().find(|x| x.id == id).unwrap()
}

const PREFERENCES: [WorkPreference; 3] = [
    WorkPreference::Auto,
    WorkPreference::Economy,
    WorkPreference::HighQuality,
];

/// Exact totals under the default weights: `a` succeeds more, `b` is four
/// times cheaper, twice as fast, tagged, and half loaded.
#[test]
fn default_weights_give_exact_totals_per_preference() {
    let mut a = cand("a", 0.8, 0.0, 0.0, 4.0);
    a.mean_ms = Some(2_000.0);
    let mut b = cand("b", 0.6, 0.0, 0.0, 1.0);
    b.mean_ms = Some(1_000.0);
    b.preferred = true;
    b.load = 0.5;
    for (pref, total_a, total_b) in [
        // .8·s + .25·c + .5·v + 1·h  and  .6·s + c + v + t + .5·h
        (WorkPreference::Auto, 0.565, 0.755),
        (WorkPreference::Economy, 0.51, 0.82),
        (WorkPreference::HighQuality, 0.6375, 0.7),
    ] {
        let s = score(pref, &[a.clone(), b.clone()]);
        assert_eq!(order(&s), ["b", "a"], "{pref:?}");
        assert!((find(&s, "a").total - total_a).abs() < 1e-12, "{s:?}");
        assert!((find(&s, "b").total - total_b).abs() < 1e-12, "{s:?}");
    }
}

#[test]
fn ties_break_by_success_then_id_whatever_the_input_order() {
    let inputs = [cand("b", 0.7, 0.0, 0.0, 3.0), cand("a", 0.7, 0.0, 0.0, 3.0)];
    let reversed = [inputs[1].clone(), inputs[0].clone()];
    for pref in PREFERENCES {
        assert_eq!(order(&score(pref, &inputs)), ["a", "b"]);
        assert_eq!(score(pref, &inputs), score(pref, &reversed));
    }
    // Equal totals from tag alone vs success alone: success decides.
    let even = RoutingWeights::from_array([0.5, 0.0, 0.0, 0.5, 0.0]);
    let mut tagged = cand("a", 0.0, 0.0, 0.0, 3.0);
    tagged.preferred = true;
    let s = score_candidates(&even, &[tagged, cand("b", 1.0, 0.0, 0.0, 3.0)]);
    assert_eq!(s[0].total, s[1].total);
    assert_eq!(order(&s), ["b", "a"]);
}

#[test]
fn components_stay_in_range_for_missing_zero_and_broken_measurements() {
    assert_eq!(
        normalize_lower_better(&[Some(0.0), Some(2.0), None]),
        [1.0, 0.0, 0.5]
    );
    assert_eq!(normalize_lower_better(&[Some(3.0), Some(3.0)]), [1.0, 1.0]);
    assert_eq!(normalize_lower_better(&[None, None]), [0.5, 0.5]);
    let mut broken = cand("broken", f64::NAN, f64::INFINITY, -1.0, f64::NAN);
    broken.mean_ms = Some(f64::NAN);
    broken.mean_tokens = Some(f64::INFINITY);
    broken.load = f64::NAN;
    broken.low_balance = 7.0;
    broken.network.penalty = f64::INFINITY;
    let mut free = priced(cand("free", 0.7, 3.0, 1.0, 1.0), 0.0, 0.0);
    free.mean_ms = Some(0.0);
    for pref in PREFERENCES {
        for s in score(pref, &[broken.clone(), free.clone()]) {
            let c = s.components;
            for v in [c.success, c.cost, c.speed, c.tag, c.health, s.total] {
                assert!((0.0..=1.0).contains(&v), "{s:?}");
            }
        }
    }
    assert!(score(WorkPreference::Auto, &[]).is_empty());
}

/// Overload or a badly degraded network yields to a healthy candidate even
/// with a better total; slight problems only cost health; with nobody
/// healthy the totals decide again.
#[test]
fn severe_health_yields_only_to_a_healthy_alternative() {
    let weak = cand("weak", 0.1, 0.0, 0.0, 5.0);
    let mut strong = cand("strong", 0.9, 90.0, 0.0, 1.0);
    strong.preferred = true;
    let run = |load: f64, penalty: f64, other: &CandidateInput| {
        let mut s = strong.clone();
        s.load = load;
        s.network.penalty = penalty;
        score(WorkPreference::Auto, &[s, other.clone()])
    };
    for (load, penalty, severe) in [
        (1.0, 0.0, SevereHealth::Load),
        (0.0, 1.0, SevereHealth::Network),
    ] {
        let s = run(load, penalty, &weak);
        assert_eq!(order(&s), ["weak", "strong"]);
        assert_eq!((s[1].severe, s[1].yielded), (Some(severe), true));
        assert!(s[1].total > s[0].total, "only the guard explains it");
    }
    let s = run(0.75, 0.5, &weak);
    assert_eq!(order(&s), ["strong", "weak"]);
    assert_eq!(s[0].severe, None);
    assert!((s[0].components.health - 0.25 * (2.0 / 3.0)).abs() < 1e-12);
    let mut also_down = weak.clone();
    also_down.load = 1.0;
    let s = run(1.0, 0.0, &also_down);
    assert_eq!(order(&s), ["strong", "weak"]);
    assert!(s.iter().all(|s| s.severe.is_some() && !s.yielded));
}

/// `[orchestrator.routing]` reaches the ranking through the roster.
#[test]
fn configured_weights_drive_the_ranking() {
    let (home, _, mut cfg, ep) = fixture();
    let price = AccountStore::set_model_price;
    price(home.path(), "alpha", "gpt-5.4", Some((9.0, 9.0))).unwrap();
    price(home.path(), "beta", "claude-sonnet-4-5", Some((9.0, 9.0))).unwrap();
    price(home.path(), "beta", "org/custom", Some((1.0, 1.0))).unwrap();
    let store = AccountStore::load_in(home.path()).unwrap();
    let o = cfg.orchestrator.as_mut().unwrap();
    o.preference = Some(WorkPreference::Auto);
    o.routing.auto.weights = Some([0.0, 1.0, 0.0, 0.0, 0.0]);
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let candidates = r.eligible(None, Difficulty::Easy);
    let s = r.score(&candidates, Difficulty::Easy, &BTreeMap::new(), &[], |_| {
        0.0
    });
    assert_eq!((s[0].id.as_str(), s[0].total), ("beta/org/custom", 1.0));
    let (m, _) = r
        .select(Difficulty::Easy, "agent", None, None, None)
        .unwrap();
    assert_eq!(m.id, "beta/org/custom");
}

/// Dispatch durations and response latencies are never compared.
#[test]
fn speed_uses_one_time_scale_per_dispatch() {
    let (home, store, cfg, ep) = fixture();
    std::fs::write(
        home.path().join("model-latency.json"),
        r#"{"beta/org/custom": {"complete_count": 4, "complete_total_ms": 800},
            "alpha/gpt-5.4": {"complete_count": 2, "complete_total_ms": 800}}"#,
    )
    .unwrap();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let candidates = r.eligible(None, Difficulty::Easy);
    let speed = |rows: &[crate::stats::outcome::OutcomeAgg], id: &str| {
        let s = r.score(&candidates, Difficulty::Easy, &r.latency(), rows, |_| 0.0);
        find(&s, id).components.speed
    };
    assert_eq!(speed(&[], "beta/org/custom"), 1.0);
    assert_eq!(speed(&[], "alpha/gpt-5.4"), 0.5);
    let rows = [crate::stats::outcome::OutcomeAgg {
        account: "alpha".into(),
        model: "gpt-5.4".into(),
        difficulty: "easy".into(),
        w_succ: 5.0,
        w_fail: 1.0,
        n: 6,
        avg_turns: 3.0,
        avg_tokens: 1_000.0,
        avg_duration_ms: 60_000.0,
        avg_cache_input: 0.0,
    }];
    assert_eq!(speed(&rows, "alpha/gpt-5.4"), 1.0);
    assert_eq!(speed(&rows, "beta/org/custom"), NEUTRAL_COMPONENT);
}

/// A scored row with neutral cost and speed and full health.
fn sc(id: &str, success: f64, n: u32, total: f64) -> Scored {
    Scored {
        id: id.into(),
        components: ScoreComponents {
            success,
            cost: 0.5,
            speed: 0.5,
            tag: 0.0,
            health: 1.0,
        },
        total,
        severe: None,
        yielded: false,
        load: 0.0,
        low_balance: 0.0,
        net_penalty: 0.0,
        idle_ms: None,
        idle_known: true,
        est_cost: None,
        cost_known: true,
        mean_ms: Some(1_000.0),
        latency_1h: None,
        latency_7d: None,
        n,
        layer: "account/model/difficulty",
        preferred: false,
        task_tag: None,
    }
}

/// The archive carries exactly what ranked the candidates: a reader gets
/// the total back from the row alone, and the rows are in rank order.
#[test]
fn route_candidates_json_is_versioned_ordered_and_self_contained() {
    let mut down = cand("down", 0.9, 9.0, 0.0, 1.0);
    down.network.penalty = 1.5;
    let mut busy = cand("busy", 0.7, 1.0, 2.0, 3.0);
    busy.load = 0.25;
    busy.idle_ms = Some(0);
    let plain = cand("plain", 0.65, 0.0, 0.0, 2.0);
    let w = weights(WorkPreference::Economy);
    let scored = score_candidates(&w, &[down, busy, plain]);
    let json = route_candidates_json(&scored, "busy", &w);
    let rows = json.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for (i, (row, s)) in rows.iter().zip(&scored).enumerate() {
        assert_eq!(row["score_version"], SCORE_VERSION);
        assert_eq!(row["id"], s.id.as_str());
        assert_eq!(row["rank"], i + 1);
        assert_eq!(row["selected"], s.id == "busy");
        let sum: f64 = ["success", "cost", "speed", "tag", "health"]
            .iter()
            .map(|k| row["components"][k].as_f64().unwrap() * row["weights"][k].as_f64().unwrap())
            .sum();
        assert!((sum - row["total"].as_f64().unwrap()).abs() < 1e-12);
    }
    assert_eq!(rows[2]["id"], "down");
    assert_eq!(rows[2]["health"]["severe"], "network");
    assert_eq!(rows[2]["health"]["yielded"], true);
    let busy = rows.iter().find(|r| r["id"] == "busy").unwrap();
    assert_eq!(busy["health"]["load"], 0.25);
    assert_eq!(busy["idle_ms"], 0);
    for legacy in [
        "p",
        "utility",
        "sample_kind",
        "explored",
        "close",
        "idle_bonus",
    ] {
        assert!(rows[0].get(legacy).is_none(), "{legacy}");
    }
}

#[test]
fn low_balance_lowers_the_score_and_shows_in_the_reason() {
    let (home, store, cfg, ep) = fixture();
    let mut r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    r.preference = Some(WorkPreference::HighQuality);
    let candidates = r.eligible(None, Difficulty::Easy);
    let base = r.score(&candidates, Difficulty::Easy, &BTreeMap::new(), &[], |_| {
        0.0
    });
    let util = |s: &[Scored], id: &str| find(s, id).total;
    assert!(base.iter().all(|s| s.low_balance == 0.0));
    // Hand-written cache: alpha (a usage-free LiteLLM gateway) at 5% of budget.
    std::fs::write(
        home.path().join("accounts.toml"),
        std::fs::read_to_string(home.path().join("accounts.toml")).unwrap()
            + "[accounts.alpha.balance]\nprovider = 'litellm'\n",
    )
    .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(home.path().join("balance.json"), format!(r#"{{"accounts":{{"alpha":{{"status":{{"account":"alpha",
            "kind":{{"type":"spend","currency":"USD","spent":95.0,"budget":100.0}},"fetched_at":{now},"exhausted":false,
            "remaining_ratio":0.05,"low":true,"error":null}},"attempted_at":{now}}}}}}}"#)).unwrap();
    let store = AccountStore::load_in(home.path()).unwrap();
    let mut r2 = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    r2.preference = Some(WorkPreference::HighQuality);
    let low = r2.score(&candidates, Difficulty::Easy, &BTreeMap::new(), &[], |_| {
        0.0
    });
    let a = low.iter().find(|s| s.id == "alpha/gpt-5.4").unwrap();
    assert!((a.low_balance - 0.75).abs() < 1e-9, "{a:?}");
    assert!((a.components.health - 0.25).abs() < 1e-9, "{a:?}");
    assert!(util(&low, "alpha/gpt-5.4") < util(&base, "alpha/gpt-5.4") - 0.1);
    assert_eq!(
        util(&low, "beta/org/custom"),
        util(&base, "beta/org/custom")
    );
    let w = r2.weights();
    let reason = route_reason(WorkPreference::HighQuality, w, &low, "alpha/gpt-5.4", &[]);
    assert!(reason.contains("(low balance)"), "{reason}");
    let mut s = [sc("a/x", 0.9, 3, 0.8), sc("b/y", 0.9, 3, 0.7)];
    s[1].low_balance = 0.2;
    s[1].components.health = 0.8;
    assert!(route_reason(WorkPreference::HighQuality, w, &s, "a/x", &[])
        .ends_with("over y 0.70 (low balance)"));
}

#[test]
fn route_reason_names_the_score_and_the_main_difference() {
    let auto = weights(WorkPreference::Auto);
    let mut s = [
        sc("a/mimo-v2.6-flash", 0.86, 9, 0.8),
        sc("b/opus-5-5", 0.93, 4, 0.7),
        sc("a/glm-5.3-flash", 0.58, 8, 0.6),
    ];
    s[0].components.cost = 1.0;
    s[1].components.cost = 0.1;
    s[2].components.cost = 1.0;
    let reason =
        |s: &[Scored], chosen: &str| route_reason(WorkPreference::Auto, &auto, s, chosen, &[]);
    assert_eq!(
        reason(&s, "a/mimo-v2.6-flash"),
        "Auto: mimo-v2.6-flash — score 0.80, success 0.86 (n=9, account/model/difficulty) · over opus-5-5 0.70 (costlier), glm-5.3-flash 0.60 (less reliable)"
    );
    // The pick behind a skipped, better-scored candidate.
    let r = reason(&s, "b/opus-5-5");
    assert!(r.contains("over mimo-v2.6-flash 0.80 (unavailable)"), "{r}");
    // A higher total that yielded is explained by its health, and a tag
    // match and an exact tie say so.
    s[0].preferred = true;
    s[0].task_tag = Some("coding".into());
    s[1].total = 0.9;
    s[1].severe = Some(SevereHealth::Load);
    s[1].yielded = true;
    s[2].total = s[0].total;
    let r = reason(&s, "a/mimo-v2.6-flash");
    assert!(
        r.contains(", tag coding · over opus-5-5 0.90 (severe load), glm-5.3-flash 0.80 (tied)"),
        "{r}"
    );
}

#[test]
fn route_reason_prior_only_candidate_exclusions_and_length() {
    let w = weights(WorkPreference::HighQuality);
    let reason = |s: &[Scored], excluded: &[String]| {
        route_reason(WorkPreference::HighQuality, &w, s, &s[0].id, excluded)
    };
    assert_eq!(
        reason(
            &[sc("x/fresh", 0.85, 0, 0.9)],
            &["x/y tools support unknown".into()]
        ),
        "High Quality: fresh — score 0.90, prior 0.85 · only candidate · excluded: x/y tools support unknown"
    );
    let long = [
        sc(&"m".repeat(150), 0.9, 1, 1.0),
        sc(&"n".repeat(150), 0.5, 1, 0.0),
    ];
    let r = reason(&long, &[]);
    assert_eq!(r.chars().count(), ROUTE_REASON_MAX);
    assert!(r.ends_with('…'));
}

/// A model the user tagged for the task's tag gets the full tag component,
/// and the route reason says so.
#[test]
fn tag_match_lifts_the_score_and_the_reason_says_so() {
    let (home, _, cfg, ep) = fixture();
    crate::account::AccountStore::set_model_tags(
        home.path(),
        "beta",
        "org/custom",
        &["Coding".into()],
    )
    .unwrap();
    let store = AccountStore::load_in(home.path()).unwrap();
    let mut r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    r.preference = Some(WorkPreference::Economy);
    let candidates = r.eligible(None, Difficulty::Easy);
    let custom = candidates
        .iter()
        .find(|m| m.id == "beta/org/custom")
        .unwrap();
    assert_eq!(r.model_tags(custom), ["coding"]);
    let ids = |s: &[Scored]| s.iter().map(|x| x.id.clone()).collect::<Vec<_>>();
    let util = |s: &[Scored], id: &str| find(s, id).total;
    let plain = r.score_tagged(
        &candidates,
        Difficulty::Easy,
        &BTreeMap::new(),
        &[],
        None,
        &BTreeMap::new(),
        |_| 0.0,
    );
    assert!(!plain.iter().any(|s| s.preferred), "{:?}", ids(&plain));
    let tagged = r.score_tagged(
        &candidates,
        Difficulty::Easy,
        &BTreeMap::new(),
        &[],
        Some("coding"),
        &BTreeMap::new(),
        |_| 0.0,
    );
    let mine = tagged.iter().find(|s| s.id == "beta/org/custom").unwrap();
    assert!(mine.preferred);
    // Exactly the tag weight: everything else about the run is equal.
    let gain = util(&tagged, "beta/org/custom") - util(&plain, "beta/org/custom");
    assert!((gain - r.weights().tag).abs() < 1e-12, "{gain}");
    for other in ["alpha/gpt-5.4", "beta/claude-sonnet-4-5"] {
        assert_eq!(util(&tagged, other), util(&plain, other), "{other}");
    }
    let reason = route_reason(
        WorkPreference::Economy,
        r.weights(),
        &tagged,
        "beta/org/custom",
        &[],
    );
    assert!(reason.contains(", tag coding"), "{reason}");
    // Another tag: no preference, same order as without a tag.
    let other = r.score_tagged(
        &candidates,
        Difficulty::Easy,
        &BTreeMap::new(),
        &[],
        Some("docs"),
        &BTreeMap::new(),
        |_| 0.0,
    );
    assert_eq!(ids(&other), ids(&plain));
    assert!(!other.iter().any(|s| s.preferred), "{:?}", ids(&other));
}

#[test]
fn cost_and_speed_score_the_inverse_multiple_of_the_best() {
    let mut inputs = [
        cand("base", 0.7, 6.0, 2.0, 1.0),
        cand("twice", 0.7, 6.0, 2.0, 2.0),
        cand("dear", 0.7, 6.0, 2.0, 5.0),
    ];
    inputs[0].mean_ms = Some(4_000.0);
    inputs[1].mean_ms = Some(1_000.0);
    let s = score(WorkPreference::Economy, &inputs);
    let g = |id: &str| find(&s, id).components;
    assert_eq!((g("base").cost, g("base").speed), (1.0, 0.25));
    assert_eq!((g("twice").cost, g("twice").speed), (0.5, 1.0));
    assert_eq!((g("dear").cost, g("dear").speed), (0.2, 0.5), "no samples");
}

/// Design §12.6: fewer than ten hourly samples is no judgement; then
/// ≥1.5×/≥2.5× the own 7-day first-byte median costs 0.5/1, retries or
/// failures over 20% of the hour add 0.5 (over 50%: 1), the total caps at 1.5, and a
/// recovered hour costs nothing again.
#[test]
fn network_penalty_gates_on_ten_samples_and_caps_at_one_and_a_half() {
    let calm = vec![5_000u64; 10];
    assert_eq!(network_penalty(&calm[..9], 9, 0, Some(5_000)), 0.0, "<10");
    assert_eq!(network_penalty(&calm, 10, 0, Some(5_000)), 0.0, "recovered");
    assert_eq!(
        network_penalty(&vec![7_500u64; 10], 10, 0, Some(5_000)),
        0.5,
        "1.5×"
    );
    assert_eq!(
        network_penalty(&vec![12_500u64; 10], 10, 0, Some(5_000)),
        1.0,
        "2.5×"
    );
    assert_eq!(
        network_penalty(&calm, 10, 2, Some(5_000)),
        0.0,
        "20% is not over"
    );
    assert_eq!(network_penalty(&calm, 10, 3, Some(5_000)), 0.5, ">20% bad");
    assert_eq!(network_penalty(&calm, 10, 5, Some(5_000)), 0.5, "50%");
    assert_eq!(network_penalty(&[], 10, 10, None), 1.0, "all failing");
    assert_eq!(
        network_penalty(&vec![12_500u64; 10], 10, 3, Some(5_000)),
        1.5,
        "capped"
    );
}

/// The hour is judged against the model's own 7-day baseline: a slow
/// hour costs points, the same model at baseline costs none (design
/// §12.6: "office 变慢时降分、恢复后回到原分").
#[test]
fn network_stats_penalise_a_slow_hour_and_release_when_it_recovers() {
    let now = 1_800_000_000_000i64;
    let row = |at: i64, headers_ms: u64| crate::stats::model_response::NetRow {
        at,
        model: "office/m1".into(),
        ok: true,
        retries: 0,
        headers_ms: Some(headers_ms),
    };
    let rows: Vec<_> = (0..20)
        .map(|i| row(now - 7_200_000 + i, 5_000)) // 7-day baseline, outside the hour
        .chain((0..10).map(|i| row(now - 60_000 + i, 15_000))) // 3× slower this hour
        .collect();
    let slow = compute_network_stats(&rows, now);
    let s = &slow["office/m1"];
    assert_eq!(
        (s.median_1h_ms, s.median_7d_ms),
        (Some(15_000), Some(5_000))
    );
    assert_eq!(s.penalty, 1.0);
    // The hour recovers to the baseline: the penalty is gone.
    let calm_rows: Vec<_> = rows
        .iter()
        .map(|r| crate::stats::model_response::NetRow {
            headers_ms: Some(5_000),
            ..r.clone()
        })
        .collect();
    let calm = compute_network_stats(&calm_rows, now);
    let s = &calm["office/m1"];
    assert_eq!(s.median_1h_ms, Some(5_000));
    assert_eq!(s.penalty, 0.0);
    // Fewer than ten hourly samples: no judgement at all.
    let few: Vec<_> = (0..9).map(|i| row(now - 60_000 + i, 15_000)).collect();
    assert_eq!(compute_network_stats(&few, now)["office/m1"].penalty, 0.0);
}

fn priced(mut c: CandidateInput, price_in: f64, price_out: f64) -> CandidateInput {
    c.price = Some((price_in, price_out));
    c
}

/// Real prices drive the Economy cost term: the cheaper model wins even
/// when its 1–5 cost score says otherwise.
#[test]
fn economy_prefers_the_cheaper_listed_price() {
    let inputs = [
        // cost scores deliberately point the other way.
        priced(cand("dear", 0.7, 6.0, 2.0, 1.0), 15.0, 75.0),
        priced(cand("cheap", 0.7, 6.0, 2.0, 5.0), 0.3, 1.2),
    ];
    let s = score(WorkPreference::Economy, &inputs);
    assert_eq!(order(&s), ["cheap", "dear"]);
    assert!(s[0].components.cost > s[1].components.cost);
}

/// Price × estimated tokens: a pricier model that uses far fewer tokens
/// can still be cheaper per task.
#[test]
fn priced_cost_uses_measured_tokens_and_the_output_share() {
    let mut a = priced(cand("terse", 0.7, 6.0, 2.0, 3.0), 2.0, 10.0);
    a.mean_tokens = Some(10_000.0);
    let mut b = priced(cand("chatty", 0.7, 6.0, 2.0, 3.0), 1.0, 5.0);
    b.mean_tokens = Some(100_000.0);
    let s = score(WorkPreference::Economy, &[a, b]);
    assert_eq!(order(&s), ["terse", "chatty"]);
    // 10k tokens: 8.5k in × $2 + 1.5k out × $10 = $0.032
    assert!((priced_cost((2.0, 10.0), None, None, 10_000.0) - 0.032).abs() < 1e-9);
}

/// Cached input at the cache price: 10k tokens, 8.5k input of which 50 %
/// are cache hits. Without a cache price, or without a share, the
/// estimate is exactly the old one.
#[test]
fn priced_cost_charges_the_cached_share_at_the_cache_price() {
    let old = priced_cost((2.0, 10.0), None, None, 10_000.0);
    assert!((old - 0.032).abs() < 1e-9);
    // 4.25k in × $2 + 4.25k cached × $0.2 + 1.5k out × $10 = $0.02435
    let with = priced_cost((2.0, 10.0), Some(0.2), Some(0.5), 10_000.0);
    assert!((with - 0.02435).abs() < 1e-9, "{with}");
    // A share but no cache price, or a cache price but no share: unchanged.
    assert_eq!(priced_cost((2.0, 10.0), None, Some(0.5), 10_000.0), old);
    assert_eq!(priced_cost((2.0, 10.0), Some(0.2), None, 10_000.0), old);
    assert_eq!(
        priced_cost((2.0, 10.0), Some(0.2), Some(0.0), 10_000.0),
        old
    );
    // The share is clamped at 0.95.
    let capped = priced_cost((2.0, 10.0), Some(0.0), Some(5.0), 10_000.0);
    assert!((capped - (8_500.0 * 0.05 * 2.0 + 15_000.0) / 1e6).abs() < 1e-9);
    // And it decides the Economy order: the cache-priced model wins.
    let mut a = priced(cand("cheap-cache", 0.7, 6.0, 2.0, 3.0), 1.0, 5.0);
    a.mean_tokens = Some(100_000.0);
    a.price_cache_in = Some(0.01);
    a.cache_share = Some(0.9);
    let mut b = priced(cand("plain", 0.7, 6.0, 2.0, 3.0), 0.5, 5.0);
    b.mean_tokens = Some(100_000.0);
    let s = score(WorkPreference::Economy, &[b, a]);
    assert_eq!(order(&s), ["cheap-cache", "plain"]);
}

/// The cache share and the cache price reach the estimate through
/// `score_tagged`: share = avg cache_input / avg tokens of the outcome row;
/// no row = no share = the old estimate.
#[test]
fn cache_share_comes_from_the_outcome_row() {
    let (home, store, cfg, ep) = fixture();
    // `gpt-5.4`: 2.5 in / 15 out built-in; give it a manual cache price.
    crate::account::AccountStore::set_model_prices(
        home.path(),
        "alpha",
        "gpt-5.4",
        Some((2.5, 15.0, Some(0.25))),
    )
    .unwrap();
    let store2 = AccountStore::load_in(home.path()).unwrap();
    drop(store);
    let r = WorkerRouting::new(home.path(), store2, &cfg, &ep).unwrap();
    let roster = r.models.iter().find(|m| m.id == "alpha/gpt-5.4").unwrap();
    let est = |rows: &[crate::stats::outcome::OutcomeAgg]| {
        r.score_tagged(
            &[roster],
            Difficulty::Easy,
            &BTreeMap::new(),
            rows,
            None,
            &BTreeMap::new(),
            |_| 0.0,
        )
        .remove(0)
        .est_cost
        .unwrap()
    };
    let row = |tokens: f64, cache: f64| crate::stats::outcome::OutcomeAgg {
        account: "alpha".into(),
        model: "gpt-5.4".into(),
        difficulty: "easy".into(),
        w_succ: 5.0,
        w_fail: 1.0,
        n: 6,
        avg_turns: 3.0,
        avg_tokens: tokens,
        avg_duration_ms: 60_000.0,
        avg_cache_input: cache,
    };
    let none = est(&[]);
    // No cache hits in the row: exactly the old formula on 2M tokens.
    let t = 2_000_000.0;
    let plain = priced_cost((2.5, 15.0), None, None, t);
    assert!((est(&[row(t, 0.0)]) - plain).abs() < 1e-12);
    // 90 % cached.
    let cached = est(&[row(t, 1_800_000.0)]);
    let expected = priced_cost((2.5, 15.0), Some(0.25), Some(0.9), t);
    assert!((cached - expected).abs() < 1e-12, "{cached} vs {expected}");
    assert!(cached < plain);
    // The share is clamped: cache_input above tokens reads as 0.95.
    let over = est(&[row(t, 5.0 * t)]);
    assert!((over - priced_cost((2.5, 15.0), Some(0.25), Some(0.95), t)).abs() < 1e-12);
    // Cache hits of another difficulty do not leak in.
    let mut other = row(t, 1_800_000.0);
    other.difficulty = "hard".into();
    assert!((est(&[other]) - none).abs() < 1e-12);
}

/// `cache_share_of` clamps and never invents a share.
#[test]
fn cache_share_is_clamped_and_zero_without_data() {
    assert_eq!(cache_share_of(900.0, 1000.0), 0.9);
    assert_eq!(cache_share_of(2000.0, 1000.0), CACHE_SHARE_MAX);
    assert_eq!(cache_share_of(-5.0, 1000.0), 0.0);
    assert_eq!(cache_share_of(5.0, 0.0), 0.0);
    assert_eq!(cache_share_of(f64::NAN, 1000.0), 0.0);
}

/// A manual price wins over the catalogue for the cache price too; a
/// manual in/out without a cache price still takes the built-in cache
/// price of the same model; `set_model_price(None)` clears everything.
#[test]
fn manual_cache_price_wins_and_falls_back_to_the_catalogue() {
    let (home, store, cfg, ep) = fixture();
    let m = catalogue_model("alpha", "hy4-flash");
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let (src, price, cache) = r.model_price(&m).unwrap();
    assert!(src == PriceSource::Builtin || src == PriceSource::ModelsJson);
    assert_eq!(price, (f64::from(0.07f32), f64::from(0.28f32)));
    assert_eq!(cache, Some(f64::from(0.003f32)));
    let reload = |home: &std::path::Path| {
        WorkerRouting::new(home, AccountStore::load_in(home).unwrap(), &cfg, &ep).unwrap()
    };
    // Manual in/out + manual cache: all manual.
    crate::account::AccountStore::set_model_prices(
        home.path(),
        "alpha",
        "hy4-flash",
        Some((1.0, 2.0, Some(0.5))),
    )
    .unwrap();
    assert_eq!(
        reload(home.path()).model_price(&m),
        Some((PriceSource::Manual, (1.0, 2.0), Some(0.5)))
    );
    // Manual in/out only: the catalogue cache price is kept.
    crate::account::AccountStore::set_model_prices(
        home.path(),
        "alpha",
        "hy4-flash",
        Some((1.0, 2.0, None)),
    )
    .unwrap();
    assert_eq!(
        reload(home.path()).model_price(&m),
        Some((PriceSource::Manual, (1.0, 2.0), Some(f64::from(0.003f32))))
    );
    // Clearing removes the manual price and falls back to the catalogue.
    crate::account::AccountStore::set_model_price(home.path(), "alpha", "hy4-flash", None).unwrap();
    let after = reload(home.path()).model_price(&m).unwrap();
    assert_eq!(after.1, (f64::from(0.07f32), f64::from(0.28f32)));
    assert_eq!(after.2, Some(f64::from(0.003f32)));
}

/// The two catalogue cache prices (modelbank.ai, 2026-12-20) resolve
/// through `model_price_of`; models without one resolve to `None`.
#[test]
fn catalogue_cache_prices_for_hy4_flash_and_deepseek_flash() {
    let (home, store, cfg, ep) = fixture();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let cache = |model: &str| r.model_price(&catalogue_model("alpha", model)).unwrap().2;
    assert_eq!(cache("hy4-flash"), Some(f64::from(0.003f32)));
    assert_eq!(
        cache("deepseek-v4.1-flash-1214"),
        Some(f64::from(0.0165f32))
    );
    assert_eq!(cache("tencent/hy4-flash"), Some(f64::from(0.003f32)));
    assert_eq!(cache("gpt-5.4"), None);
    let b = |id: &str| {
        crate::models::builtin()
            .iter()
            .find(|c| c.id == id)
            .unwrap()
            .metadata
            .price_cache_in
    };
    assert_eq!(b("hy4-flash"), Some(0.003));
    assert_eq!(b("deepseek-v4.1-flash-1214"), Some(0.0165));
    assert_eq!(b("gpt-5.4"), None);
}

/// A cache share or cache price never makes an unpriced, unscored
/// candidate's cost known: it stays neutral.
#[test]
fn unknown_cost_stays_neutral_with_cache_data() {
    let mut a = priced(cand("known", 0.7, 6.0, 2.0, 3.0), 0.14, 0.28);
    a.price_cache_in = Some(0.01);
    a.cache_share = Some(0.9);
    let mut b = cand("unknown", 0.7, 6.0, 2.0, 3.0);
    b.cost_score = None;
    b.price_cache_in = Some(0.001);
    b.cache_share = Some(0.9);
    let s = score(WorkPreference::Economy, &[a, b]);
    let u = find(&s, "unknown");
    assert_eq!(u.components.cost, NEUTRAL_COMPONENT);
    assert_eq!((u.est_cost, u.cost_known), (None, false));
}

/// Without any price the old cost-score ordering is unchanged; a mix of
/// priced and unpriced candidates compares on one USD scale.
#[test]
fn unpriced_candidates_fall_back_to_the_cost_score() {
    let even = [
        cand("dear", 0.7, 6.0, 2.0, 5.0),
        cand("cheap", 0.7, 6.0, 2.0, 1.0),
    ];
    let s = score(WorkPreference::Economy, &even);
    assert_eq!(order(&s), ["cheap", "dear"]);
    assert_eq!((s[0].components.cost, s[1].components.cost), (1.0, 0.2));
    // Mixed: cost 5 ≈ $20/Mtok is dearer than a $1/$4 listed price, and
    // cost 1 ≈ $0.3/Mtok is cheaper.
    let mixed = [
        cand("unpriced-dear", 0.7, 6.0, 2.0, 5.0),
        priced(cand("listed", 0.7, 6.0, 2.0, 3.0), 1.0, 4.0),
        cand("unpriced-cheap", 0.7, 6.0, 2.0, 1.0),
    ];
    let s = score(WorkPreference::Economy, &mixed);
    assert_eq!(order(&s), ["unpriced-cheap", "listed", "unpriced-dear"]);
}

/// Models with neither a price nor a cost score have an unknown cost: a
/// neutral component, no est_cost, and no influence on the priced ones.
#[test]
fn unknown_cost_is_never_guessed() {
    let mut a = priced(cand("mimo/mimo-v2.6-flash", 0.7, 6.0, 2.0, 3.0), 0.14, 0.28);
    a.mean_tokens = Some(1_000_000.0);
    let mut b = cand("tencent/hy4-flash", 0.7, 6.0, 2.0, 3.0);
    b.cost_score = None;
    b.mean_tokens = Some(1_000_000.0);
    let s = score(WorkPreference::Economy, &[a, b]);
    let x = find(&s, "tencent/hy4-flash");
    assert_eq!(x.components.cost, NEUTRAL_COMPONENT);
    assert_eq!((x.est_cost, x.cost_known), (None, false));
    let m = find(&s, "mimo/mimo-v2.6-flash");
    assert_eq!((m.components.cost, m.cost_known), (1.0, true));
    let expected = priced_cost((0.14, 0.28), None, None, 1_000_000.0);
    assert!((m.est_cost.unwrap() - expected).abs() < 1e-12, "{m:?}");
}

/// A cost score without a price still compares on the mapped USD scale
/// when the other candidates are priced (no regression to unknown).
#[test]
fn cost_score_without_price_still_gets_the_mapped_penalty() {
    let mixed = [
        priced(cand("listed", 0.7, 6.0, 2.0, 3.0), 1.0, 4.0),
        cand("scored", 0.7, 6.0, 2.0, 1.0),
    ];
    let s = score(WorkPreference::Economy, &mixed);
    let g = |id: &str| s.iter().find(|x| x.id == id).unwrap();
    assert!(g("listed").cost_known && g("scored").cost_known);
    // cost 1 ≈ $0.3/Mtok undercuts the $1/$4 listed price ($1.45 blended).
    assert_eq!(g("scored").components.cost, 1.0, "{s:?}");
    assert!(
        (g("listed").components.cost - 0.3 / 1.45).abs() < 1e-9,
        "{s:?}"
    );
    assert!(g("listed").est_cost.is_some());
    assert!(g("scored").est_cost.is_some());
}

/// An unknown cost or speed scores neutral, so losing on it is never
/// called "costlier" or "slower".
#[test]
fn reason_does_not_compare_unknown_measurements() {
    let w = weights(WorkPreference::Economy);
    let mut s = [sc("a/x", 0.9, 5, 0.8), sc("b/y", 0.9, 5, 0.6)];
    let why = |s: &[Scored]| route_reason(WorkPreference::Economy, &w, s, "a/x", &[]);
    s[0].components.cost = 1.0;
    assert!(why(&s).ends_with("(costlier)"));
    s[1].cost_known = false;
    assert!(why(&s).ends_with("(cost unknown)"));
    s[0].components.cost = 0.5;
    s[0].components.speed = 1.0;
    assert!(why(&s).ends_with("(slower)"));
    s[1].mean_ms = None;
    assert!(why(&s).ends_with("(speed unknown)"));
}

/// Todo 0.19.1 #6: test-fixture and unknown-identity outcome rows never
/// reach routing; known rows pass through unchanged.
#[test]
fn routing_drops_test_and_unknown_outcome_identities() {
    let agg = |account: &str, model: &str| crate::stats::outcome::OutcomeAgg {
        account: account.into(),
        model: model.into(),
        difficulty: String::new(),
        w_succ: 9.0,
        w_fail: 1.0,
        n: 10,
        avg_turns: 0.0,
        avg_tokens: 0.0,
        avg_duration_ms: 0.0,
        avg_cache_input: 0.0,
    };
    let kept = routable_outcomes(vec![
        agg("fixture", "fake-model"),
        agg("beta", "org/fake-worker"),
        agg("", "(inherit)"),
        agg("", ""),
        agg("office", "m1"),
    ]);
    assert_eq!(kept, vec![agg("office", "m1")]);
}

fn stats_sample(run: &str, tag: Option<&str>) -> crate::stats::outcome::OutcomeRow {
    crate::stats::outcome::OutcomeRow {
        run: run.into(),
        agent: "a".into(),
        at: 1_800_000_000_000,
        account: "office".into(),
        model: "known-model".into(),
        difficulty: "easy".into(),
        steps_total: 1,
        steps_done: 1,
        state: "done".into(),
        worktree_outcome: None,
        checks_failed: 0,
        stop_by: None,
        provider_fault: false,
        superseded_by: None,
        score: Some(1.0),
        turns: 1,
        tokens: 1,
        duration_ms: 1,
        cache_hits: 0,
        cache_input: 0,
        tag: tag.map(str::to_string),
    }
}

#[test]
fn routing_stats_retries_only_contention_three_times() {
    use rusqlite::ffi::{Error, ErrorCode};
    let sqlite = |code, extended_code| {
        rusqlite::Error::SqliteFailure(
            Error {
                code,
                extended_code,
            },
            None,
        )
    };
    let mut attempts = 0;
    let mut sleeps = Vec::new();
    let result: rusqlite::Result<()> = retry_stats(
        || {
            attempts += 1;
            Err(sqlite(ErrorCode::DatabaseBusy, 5))
        },
        |d| sleeps.push(d.as_millis()),
    );
    assert!(result.is_err());
    assert_eq!((attempts, sleeps), (4, vec![10, 20, 40]));

    let mut attempts = 0;
    let result: rusqlite::Result<()> = retry_stats(
        || {
            attempts += 1;
            Err(sqlite(ErrorCode::CannotOpen, 14))
        },
        |_| panic!("non-retryable errors do not back off"),
    );
    assert!(result.is_err());
    assert_eq!(attempts, 1);
}

#[test]
fn routing_stats_distinguish_empty_failure_and_cache_successes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");
    assert_eq!(load_outcomes_in(&path, 1_800_000_000_000), Ok(Vec::new()));
    drop(crate::stats::tool_durations::Store::open(&path).unwrap());
    assert_eq!(load_outcomes_in(&path, 1_800_000_000_000), Ok(Vec::new()));
    let mut writer = crate::stats::tool_durations::Store::open(&path).unwrap();
    writer
        .record_outcome(&stats_sample("cached", Some("coding")))
        .unwrap();
    assert!(
        load_outcomes_in(&path, 1_800_000_000_000)
            .unwrap()
            .is_empty(),
        "successful empty result remains cached"
    );
    // The row did land: a fresh read bypasses the outcome cache.
    let fresh = read_routing_stats(&path, |s| {
        s.query_outcome_stats(
            1_800_000_000_000,
            crate::stats::outcome::OUTCOME_HALF_LIFE_DAYS,
        )
    })
    .unwrap()
    .unwrap();
    assert_eq!(fresh[0].n, 1);

    let failed = dir.path().join("failed.db");
    std::fs::write(&failed, b"not sqlite").unwrap();
    assert!(load_outcomes_in(&failed, 1_800_000_000_000).is_err());
    std::fs::remove_file(&failed).unwrap();
    let mut writer = crate::stats::tool_durations::Store::open(&failed).unwrap();
    writer
        .record_outcome(&stats_sample("after-failure", None))
        .unwrap();
    assert_eq!(
        load_outcomes_in(&failed, 1_800_000_000_000).unwrap()[0].n,
        1
    );
}

#[test]
fn routing_stats_read_committed_rows_during_an_uncommitted_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");
    let mut writer = crate::stats::tool_durations::Store::open(&path).unwrap();
    writer
        .record_outcome(&stats_sample("committed", Some("docs")))
        .unwrap();
    writer
        .conn_for_test()
        .execute_batch("BEGIN IMMEDIATE; DELETE FROM dispatch_outcomes;")
        .unwrap();
    let rows = load_outcomes_in(&path, 1_800_000_000_000).unwrap();
    assert_eq!(rows[0].n, 1);
    writer.conn_for_test().execute_batch("ROLLBACK").unwrap();
}

/// Design §12.8: the manual `/account` price overrides the catalogue;
/// clearing it falls back to the catalogue price (`builtin` when
/// `models.json` carries none); a model with no price anywhere reads
/// `None`. Routing sees the override on the next `score_tagged` call —
/// the store is re-read, there is no price cache.
#[test]
fn manual_price_overrides_catalogue_and_clearing_falls_back() {
    use crate::models::{ModelInfo, ModelTags};
    let (home, store, cfg, ep) = fixture();
    // `gpt-5.4` is priced in the built-in table: 2.5 in / 15 out.
    let m = catalogue_model("alpha", "gpt-5.4");
    let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
    assert_eq!(
        r.model_price(&m),
        Some((PriceSource::Builtin, (2.5, 15.0), None))
    );
    // A manual override wins and the score takes it at once.
    crate::account::AccountStore::set_model_price(
        home.path(),
        "alpha",
        "gpt-5.4",
        Some((9.0, 9.0)),
    )
    .unwrap();
    let store = AccountStore::load_in(home.path()).unwrap();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    assert_eq!(
        r.model_price(&m),
        Some((PriceSource::Manual, (9.0, 9.0), None))
    );
    let roster = r.models.iter().find(|m| m.id == "alpha/gpt-5.4").unwrap();
    let s = r
        .score_tagged(
            &[roster],
            Difficulty::Easy,
            &BTreeMap::new(),
            &[],
            None,
            &BTreeMap::new(),
            |_| 0.0,
        )
        .remove(0);
    let (pin, pout) = (f64::from(9.0), f64::from(9.0));
    let tokens = 1.0; // no measured tokens: the average is 1
    let share = crate::worker_routing::OUTPUT_TOKEN_SHARE;
    let expected = (pin * tokens * (1.0 - share) + pout * tokens * share) / 1e6;
    assert!((s.est_cost.unwrap() - expected).abs() < 1e-12, "{s:?}");
    // Clearing falls back to the catalogue price.
    crate::account::AccountStore::set_model_price(home.path(), "alpha", "gpt-5.4", None).unwrap();
    let store = AccountStore::load_in(home.path()).unwrap();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    assert_eq!(
        r.model_price(&m),
        Some((PriceSource::Builtin, (2.5, 15.0), None))
    );
    // A models.json-style entry that only changes the price reads as
    // `models.json`, not `builtin`.
    let replaced: &'static [ModelInfo] = Box::leak(
        crate::models::builtin()
            .iter()
            .map(|c| {
                if c.id == "gpt-5.4" {
                    ModelInfo {
                        metadata: ModelTags {
                            price_in: Some(1.0),
                            price_out: Some(2.0),
                            ..c.metadata
                        },
                        ..*c
                    }
                } else {
                    *c
                }
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let installed = crate::models::install(replaced);
    let _ = installed; // may be a no-op if another test installed first
                       // Compare against whichever table is now installed: the installed
                       // one must win over the built-in when they differ.
    let installed_price = crate::models::catalogue()
        .iter()
        .find(|c| c.id == "gpt-5.4")
        .and_then(|c| c.metadata.price_in.zip(c.metadata.price_out));
    let builtin_price = crate::models::builtin()
        .iter()
        .find(|c| c.id == "gpt-5.4")
        .and_then(|c| c.metadata.price_in.zip(c.metadata.price_out));
    let r_price = r.model_price(&m).map(|(_, p, _)| p);
    if installed_price != builtin_price {
        assert_eq!(r.model_price(&m).unwrap().0, PriceSource::ModelsJson);
        assert_eq!(
            r_price,
            installed_price.map(|(i, o)| (f64::from(i), f64::from(o)))
        );
    }
    // A model priced nowhere reads None (org/custom is not in any table).
    let unknown = catalogue_model("beta", "org/custom");
    if crate::models::lookup("org/custom").is_none() {
        let store = AccountStore::load_in(home.path()).unwrap();
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        assert_eq!(r.model_price(&unknown), None);
    }
}

/// Gateway-surfaced ids carry a vendor route (`anthropic/…`, Bedrock
/// `us.anthropic.…`) while the price tables store the bare id, so
/// `model_price_of` resolves through [`crate::models::lookup`]'s prefix
/// fallback instead of exact `eq_ignore_ascii_case`. Same price, same
/// source; bare ids and the manual override are unchanged.
#[test]
fn model_price_resolves_vendor_prefixed_ids() {
    let (home, store, cfg, ep) = fixture();
    let r = WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
    // `claude-opus-5-5` prices at 4.0 in / 20.0 out in the built-in
    // table; `anthropic/claude-opus-5-5` must read the same entry.
    let bare = catalogue_model("beta", "claude-opus-5-5");
    let prefixed = catalogue_model("beta", "anthropic/claude-opus-5-5");
    let expected = crate::models::lookup("claude-opus-5-5")
        .and_then(|e| e.metadata.price_in.zip(e.metadata.price_out))
        .map(|(i, o)| (PriceSource::Builtin, (f64::from(i), f64::from(o)), None))
        .expect("claude-opus-5-5 is priced in the built-in table");
    assert_eq!(r.model_price(&bare), Some(expected));
    assert_eq!(r.model_price(&prefixed), Some(expected));
    // Bedrock-style region + vendor dot prefixes resolve through the
    // same fallback, and case drift in the surfaced id does not matter.
    let bedrock = catalogue_model("beta", "us.anthropic.claude-opus-5-5");
    assert_eq!(r.model_price(&bedrock), Some(expected));
    let mixed_case = catalogue_model("beta", "Anthropic/Claude-Opus-5-5");
    assert_eq!(r.model_price(&mixed_case), Some(expected));
    // The manual `/account` override still wins over the resolved
    // catalogue price, keyed on the prefixed id as the panel stores it.
    crate::account::AccountStore::set_model_price(
        home.path(),
        "beta",
        "anthropic/claude-opus-5-5",
        Some((7.0, 8.0)),
    )
    .unwrap();
    let store = AccountStore::load_in(home.path()).unwrap();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    assert_eq!(
        r.model_price(&prefixed),
        Some((PriceSource::Manual, (7.0, 8.0), None))
    );
    // An id with no fallback match still reads None.
    let unknown = catalogue_model("beta", "office/org-totally-unknown");
    if crate::models::lookup("org-totally-unknown").is_none() {
        assert_eq!(r.model_price(&unknown), None);
    }
}

/// A `models.json` entry carrying the same price as the built-in is
/// not an override: the dedup arm labels the price `builtin`, not
/// `models.json`, even when the installed table differs elsewhere.
/// The meaningful assertion runs only when this test's table wins the
/// process-wide install (`install` is first-wins).
#[test]
fn model_price_installed_same_price_as_builtin_labels_builtin() {
    use crate::models::{ModelInfo, ModelTags};
    let (home, store, cfg, ep) = fixture();
    let marker: &'static [&'static str] = &["dedup-marker"];
    let table: &'static [ModelInfo] = Box::leak(
        crate::models::builtin()
            .iter()
            .map(|c| {
                if c.id == "qwen3-coder-480b-a35b-instruct" {
                    ModelInfo {
                        metadata: ModelTags {
                            tags: Some(marker),
                            ..c.metadata
                        },
                        ..*c
                    }
                } else {
                    *c
                }
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    if crate::models::install(table) {
        let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        // claude-opus-5-5 prices identically in both tables (no test
        // table touches it), so the dedup arm must label it `builtin`.
        let m = catalogue_model("beta", "claude-opus-5-5");
        let (i, o) = crate::models::builtin()
            .iter()
            .find(|c| c.id == "claude-opus-5-5")
            .and_then(|c| c.metadata.price_in.zip(c.metadata.price_out))
            .expect("claude-opus-5-5 is priced in the built-in table");
        assert_eq!(
            r.model_price(&m),
            Some((PriceSource::Builtin, (f64::from(i), f64::from(o)), None))
        );
    }
}
