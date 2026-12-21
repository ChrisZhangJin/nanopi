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
fn auto_without_pin_picks_uniformly_among_allowed() {
    let (home, store, mut cfg, ep) = fixture();
    cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Auto);
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    // Only the roster is a worker: no external service can be picked.
    assert_eq!(
        r.ids(),
        ["alpha/gpt-5.4", "beta/claude-sonnet-4-5", "beta/org/custom"]
    );
    let mut seen = std::collections::BTreeMap::<String, usize>::new();
    for _ in 0..600 {
        let (_, route) = r
            .resolve(&ep, Difficulty::Easy, "agent", None, None, None, key)
            .unwrap();
        assert_eq!(route.source.as_deref(), Some("auto"));
        *seen.entry(route.model.unwrap()).or_default() += 1;
    }
    assert_eq!(
        seen.keys().map(String::as_str).collect::<Vec<_>>(),
        ["claude-sonnet-4-5", "gpt-5.4", "org/custom"]
    );
    assert!(seen.values().all(|n| *n > 100), "not uniform: {seen:?}");
    // Pins still win under Auto.
    let (e, route) = r
        .resolve(&ep, Difficulty::Easy, "verifier", None, None, None, key)
        .unwrap();
    assert_eq!(
        (e.model.as_str(), route.source.as_deref()),
        ("claude-sonnet-4-5", Some("override"))
    );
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
fn random_index_stays_in_range() {
    let (home, store, cfg, ep) = fixture();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    assert!((0..1000).all(|_| random_index(3) < 3));
    assert_eq!(random_index(1), 0);
    let pick: fn(usize) -> usize = r.pick;
    let uniform: fn(usize) -> usize = random_index;
    assert_eq!(
        pick as usize, uniform as usize,
        "Auto's fallback pick stays uniform"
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
        .rank_with_latency(None, Difficulty::Medium)
        .0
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
    let (ranked, latency) = r.rank_with_latency(None, Difficulty::Medium);
    assert!(!ranked.iter().any(|m| m.id == "alpha/gpt-5.4"));
    assert_eq!(r.difficulty_excluded(None, Difficulty::Medium).len(), 1);
    let scored = r.score(&ranked, Difficulty::Medium, &latency, &[], |_| 0.0);
    let cost = |id: &str| scored.iter().find(|s| s.id == id).unwrap().cost;
    assert_eq!(
        cost("beta/claude-sonnet-4-5"),
        0.0,
        "cheapest eligible is the base"
    );
    assert!((cost("beta/org/custom") - 1.0).abs() < 1e-9);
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
    assert!(r
        .select(Difficulty::Medium, "verifier", None, None, None)
        .is_ok());
}

/// Idle input is built from an injected clock: running = 0, a readable
/// history without the model = max, unreadable history = neutral, a
/// future timestamp = age 0, a recorded age scales linearly.
#[test]
fn idle_inputs_from_injected_clock_history_and_live_load() {
    let (home, store, cfg, ep) = fixture();
    let r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let ranked = r.ranked(None);
    let now = 1_800_000_000_000i64;
    let hist: BTreeMap<(String, String), i64> = [
        (("alpha".to_string(), "gpt-5.4".to_string()), now + 5_000),
        (
            ("beta".to_string(), "org/custom".to_string()),
            now - 12 * 3_600_000,
        ),
    ]
    .into();
    let bonus = |last: Option<&BTreeMap<(String, String), i64>>, busy: &str| {
        r.score_tagged_with_idle(
            &ranked,
            Difficulty::Easy,
            &BTreeMap::new(),
            &[],
            None,
            &BTreeMap::new(),
            last,
            now,
            |m| if m.id == busy { 1.0 } else { 0.0 },
        )
        .into_iter()
        .map(|s| (s.id, (s.idle_ms, s.idle_bonus)))
        .collect::<BTreeMap<_, _>>()
    };
    let with = bonus(Some(&hist), "beta/claude-sonnet-4-5");
    assert_eq!(with["alpha/gpt-5.4"], (Some(0), 0.0), "future = age 0");
    assert_eq!(with["beta/org/custom"].0, Some(12 * 3_600_000));
    assert!((with["beta/org/custom"].1 - 0.125).abs() < 1e-9);
    assert_eq!(
        with["beta/claude-sonnet-4-5"],
        (Some(0), 0.0),
        "running = just used"
    );
    let empty = BTreeMap::new();
    let none = bonus(Some(&empty), "");
    assert!(none.values().all(|(ms, b)| ms.is_none() && *b == 0.25));
    let unavailable = bonus(None, "");
    assert!(unavailable
        .values()
        .all(|(ms, b)| ms.is_none() && *b == 0.0));
}

#[test]
fn idle_bonus_is_bounded_and_deterministic() {
    assert_eq!(idle_bonus(None), 0.0);
    assert_eq!(idle_bonus(Some(0)), 0.0);
    assert_eq!(idle_bonus(Some(IDLE_WINDOW_MS / 2)), 0.125);
    assert_eq!(idle_bonus(Some(IDLE_WINDOW_MS * 2)), 0.25);
    let mut a = cand("a", 0.8, 0.0, 0.0, 1.0);
    let mut b = cand("b", 0.8, 0.0, 0.0, 1.0);
    a.idle_bonus = 0.0;
    b.idle_bonus = 0.25;
    let scored = score_candidates(WorkPreference::HighQuality, &[a, b], 0.0, &mut || 0.5);
    assert_eq!(scored[0].id, "b");
    assert_eq!(scored[0].idle_bonus, 0.25);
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
        r.rank_with_latency(None, d)
            .0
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
    assert!(r.rank_with_latency(None, Difficulty::Hard).0.is_empty());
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
        difficulty_error(Difficulty::Easy, 2, None),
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
        model: id.into(),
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
        idle_bonus: 0.0,
        low_balance: 0.0,
        layer: "account/model/difficulty",
        network: NetworkStats::default(),
        preferred: false,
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
    let inputs = [
        cand("small", 0.55, 0.0, 0.0, 1.0),
        cand("frontier", 0.85, 0.0, 0.0, 5.0),
    ];
    let s = score_candidates(WorkPreference::HighQuality, &inputs, 0.05, &mut seeded(1));
    assert_eq!(order(&s), ["frontier", "small"]);
    assert!(s.iter().all(|s| !s.explored && s.n == 0));
    assert_eq!((s[0].cost, s[1].cost), (COST_PENALTY_CAP, 0.0));
    assert_eq!(s[0].time, 0.0, "no latency samples, no speed penalty");
}

#[test]
fn scoring_economy_prefers_cheap_at_equal_success_but_not_a_failing_one() {
    let even = [
        cand("dear", 0.7, 6.0, 2.0, 5.0),
        cand("cheap", 0.7, 6.0, 2.0, 1.0),
    ];
    assert_eq!(
        order(&score_candidates(
            WorkPreference::Economy,
            &even,
            0.0,
            &mut seeded(2)
        )),
        ["cheap", "dear"]
    );
    // 2/10 successes on the cheap model: posterior ≈ 0.30 < 0.85 − 0.40.
    let failing = [
        cand("cheap", 0.55, 2.0, 8.0, 1.0),
        cand("frontier", 0.85, 0.0, 0.0, 5.0),
    ];
    let s = score_candidates(WorkPreference::Economy, &failing, 0.0, &mut seeded(3));
    assert_eq!(order(&s), ["frontier", "cheap"]);
    assert_eq!(s[1].n, 10);
}

#[test]
fn scoring_high_quality_and_economy_ignore_the_rng() {
    let mut inputs = vec![
        cand("a", 0.7, 3.0, 1.0, 2.0),
        cand("b", 0.85, 1.0, 1.0, 5.0),
        cand("c", 0.55, 9.0, 1.0, 1.0),
    ];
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
    let inputs = [
        cand("a", 0.7, 3.0, 1.0, 2.0),
        cand("b", 0.85, 0.0, 0.0, 5.0),
    ];
    let s = score_candidates(WorkPreference::Auto, &inputs, 1.0, &mut seeded(11));
    assert!(s.iter().all(|s| s.explored), "{s:?}");
    let s = score_candidates(WorkPreference::Auto, &inputs, 0.0, &mut seeded(11));
    assert!(
        s.iter().all(|s| !s.explored && (0.0..=1.0).contains(&s.p)),
        "{s:?}"
    );
}

#[test]
fn scoring_load_pushes_a_slightly_better_candidate_back() {
    let mut inputs = vec![
        cand("better", 0.75, 0.0, 0.0, 3.0),
        cand("other", 0.70, 0.0, 0.0, 3.0),
    ];
    assert_eq!(
        order(&score_candidates(
            WorkPreference::Economy,
            &inputs,
            0.0,
            &mut seeded(5)
        )),
        ["better", "other"]
    );
    inputs[0].load = 1.0;
    let s = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(5));
    assert_eq!(order(&s), ["other", "better"]);
    assert!((s[1].penalty - 0.5).abs() < 1e-12);
}

#[test]
fn scoring_ties_break_by_id() {
    let inputs = [cand("b", 0.7, 0.0, 0.0, 3.0), cand("a", 0.7, 0.0, 0.0, 3.0)];
    assert_eq!(
        order(&score_candidates(
            WorkPreference::Economy,
            &inputs,
            0.0,
            &mut seeded(1)
        )),
        ["a", "b"]
    );
}

fn sc(id: &str, mean: f64, n: u32, cost: f64, utility: f64) -> Scored {
    Scored {
        id: id.into(),
        p: mean,
        cost,
        time: 0.5,
        net_penalty: 0.0,
        penalty: 0.0,
        balance_penalty: 0.0,
        idle_ms: None,
        idle_bonus: 0.0,
        utility,
        est_cost: None,
        cost_known: true,
        latency_1h: None,
        latency_7d: None,
        explored: false,
        n,
        mean,
        close: true,
        layer: "account/model/difficulty",
        preferred: false,
        tag_note: None,
        task_tag: None,
    }
}

#[test]
fn route_candidates_json_preserves_all_scored_candidates_in_order() {
    let mut matched = sc("matched", 0.7, 8, 0.0, 0.0);
    matched.preferred = true;
    matched.task_tag = Some("coding".into());
    let mut challenger = sc("challenger", 0.65, 0, 0.0, 0.0);
    challenger.layer = "prior";
    challenger.p = 0.82;
    challenger.task_tag = Some("coding".into());
    let mut blocker = sc("leader", 0.8, 5, 0.0, 0.0);
    blocker.preferred = true;
    blocker.task_tag = Some("coding".into());
    let scored = vec![
        blocker,
        matched,
        challenger,
        sc("fourth", 0.4, 0, 0.0, 0.0),
        sc("fifth", 0.4, 0, 0.0, 0.0),
        sc("sixth", 0.4, 0, 0.0, 0.0),
        sc("available", 0.4, 0, 0.0, 0.0),
    ];
    let rows = route_candidates_json(&scored, "available", WorkPreference::Auto);
    let rows = rows.as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "leader",
            "matched",
            "challenger",
            "fourth",
            "fifth",
            "sixth",
            "available"
        ]
    );
    assert_eq!(rows[6]["selected"], true);
    assert_eq!(rows[2]["selected"], false);
    assert_eq!(rows[2]["p"], 0.82);
    assert_eq!(rows[2]["mean"], 0.65);
    assert_eq!(rows[2]["layer"], "prior");
    assert_eq!(rows[2]["sample_kind"], "Thompson");
    assert_eq!(rows[2]["preferred"], false);
    assert_eq!(rows[3]["cost_known"], true);
}

#[test]
fn low_balance_lowers_the_score_and_shows_in_the_reason() {
    let (home, store, cfg, ep) = fixture();
    let mut r = WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    r.preference = Some(WorkPreference::HighQuality);
    let candidates = r.ranked(None);
    let base = r.score(&candidates, Difficulty::Easy, &BTreeMap::new(), &[], |_| {
        0.0
    });
    let util = |s: &[Scored], id: &str| s.iter().find(|x| x.id == id).unwrap().utility;
    assert!(base.iter().all(|s| s.balance_penalty == 0.0));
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
    assert!((a.balance_penalty - 0.75).abs() < 1e-9, "{a:?}");
    assert!(util(&low, "alpha/gpt-5.4") < util(&base, "alpha/gpt-5.4") - 0.1);
    assert_eq!(
        util(&low, "beta/org/custom"),
        util(&base, "beta/org/custom")
    );
    let reason = route_reason(WorkPreference::Economy, &low, "alpha/gpt-5.4", &[]);
    assert!(reason.contains("(low balance)"), "{reason}");
    let mut s = [sc("a/x", 0.6, 3, 0.0, 0.6), sc("b/y", 0.9, 3, 0.0, 0.5)];
    s[1].balance_penalty = 0.2;
    s[1].penalty = 0.2;
    assert!(route_reason(WorkPreference::Economy, &s, "a/x", &[])
        .ends_with("y 0.90 (n=3) (low balance)"));
}

#[test]
fn route_reason_names_winner_and_compares_others() {
    let s = [
        sc("a/mimo-v2.6-flash", 0.86, 9, 0.1, 0.8),
        sc("b/opus-5-5", 0.93, 4, 1.0, 0.7),
        sc("a/glm-5.3-flash", 0.58, 8, 0.0, 0.5),
    ];
    assert_eq!(route_reason(WorkPreference::Auto, &s, "a/mimo-v2.6-flash", &[]),
        "Auto: mimo-v2.6-flash — success 0.86 (n=9, account/model/difficulty) · beats opus-5-5 0.93 (n=4) (costlier), glm-5.3-flash 0.58 (n=8)");
    // The pick behind a skipped, better-scored candidate.
    let r = route_reason(WorkPreference::Economy, &s, "b/opus-5-5", &[]);
    assert!(r.starts_with("Economy: opus-5-5 — success 0.93 (n=4, account/model/difficulty) · beats mimo-v2.6-flash 0.86 (n=9) (unavailable)"), "{r}");
}

#[test]
fn route_reason_explore_and_prior_and_length() {
    let mut s = vec![
        sc("x/fresh", 0.85, 0, 0.0, 0.9),
        sc("x/old", 0.6, 3, 0.0, 0.5),
    ];
    s[0].explored = true;
    assert_eq!(
        route_reason(WorkPreference::Auto, &s, "x/fresh", &[]),
        "Auto (explore): fresh — prior 0.85 · beats old 0.60 (n=3)"
    );
    assert_eq!(
        route_reason(WorkPreference::HighQuality, &s[1..], "x/old", &[]),
        "High Quality: old — success 0.60 (n=3, account/model/difficulty) · only candidate"
    );
    let long = [
        sc(&"m".repeat(150), 0.9, 1, 0.0, 1.0),
        sc(&"n".repeat(150), 0.5, 1, 0.0, 0.0),
    ];
    let r = route_reason(WorkPreference::Auto, &long, &long[0].id, &[]);
    assert_eq!(r.chars().count(), ROUTE_REASON_MAX);
    assert!(r.ends_with('…'));
}

#[test]
fn beta_sampling_mean_is_close() {
    let mut rng = seeded(42);
    for (a, b) in [(2.0, 5.0), (0.5, 0.5), (8.0, 2.0), (0.3, 3.0)] {
        let mean = (0..1000).map(|_| sample_beta(a, b, &mut rng)).sum::<f64>() / 1000.0;
        assert!(
            (mean - a / (a + b)).abs() < 0.05,
            "Beta({a},{b}) mean {mean}"
        );
    }
    assert!((0..1000)
        .map(|_| random_uniform())
        .all(|u| (0.0..1.0).contains(&u)));
}

#[test]
fn scoring_unreliable_cheap_model_does_not_win() {
    // 0.92 vs 0.44: far outside the reliability margin, so the cheap,
    // fast model ranks after the reliable one under every preference.
    let mut inputs = vec![
        cand("reliable", 0.85, 9.0, 0.5, 5.0),
        cand("cheap", 0.55, 4.0, 6.0, 1.0),
    ];
    inputs[0].mean_ms = Some(9000.0);
    inputs[1].mean_ms = Some(1000.0);
    for pref in [WorkPreference::HighQuality, WorkPreference::Economy] {
        let s = score_candidates(pref, &inputs, 0.0, &mut seeded(9));
        assert_eq!(order(&s), ["reliable", "cheap"], "{pref:?}");
        assert!(s[0].close && !s[1].close);
    }
    let r = route_reason(
        WorkPreference::Economy,
        &score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(9)),
        "reliable",
        &["x/y tools support unknown".into()],
    );
    assert!(
        r.contains("(less reliable)") && r.ends_with("excluded: x/y tools support unknown"),
        "{r}"
    );
}

#[test]
fn scoring_within_group_picks_faster_cheaper() {
    // 0.90 vs 0.88: one group, so the faster and cheaper model wins.
    let mut inputs = vec![
        cand("dear", 0.9, 0.0, 0.0, 5.0),
        cand("quick", 0.88, 0.0, 0.0, 1.0),
    ];
    inputs[0].mean_ms = Some(9000.0);
    inputs[1].mean_ms = Some(2000.0);
    let s = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(4));
    assert_eq!(order(&s), ["quick", "dear"]);
    assert!(s.iter().all(|s| s.close));
    // High Quality keeps the reliability floor (one group) and ranks
    // the leading group by total score: the faster, cheaper model wins.
    let s = score_candidates(WorkPreference::HighQuality, &inputs, 0.0, &mut seeded(4));
    assert_eq!(order(&s), ["quick", "dear"]);
}

/// Design §6.4/§12.3: a model the user tagged for the task's tag earns
/// +1 on the total under Economy (and Auto — see the unit tests below),
/// and the route reason says why it won.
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
    // Real rng below: keep Economy deterministic.
    r.economy_explore = 0.0;
    let candidates = r.ranked(None);
    let custom = candidates
        .iter()
        .find(|m| m.id == "beta/org/custom")
        .unwrap();
    assert_eq!(r.model_tags(custom), ["coding"]);
    let ids = |s: &[Scored]| s.iter().map(|x| x.id.clone()).collect::<Vec<_>>();
    let util = |s: &[Scored], id: &str| s.iter().find(|x| x.id == id).unwrap().utility;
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
    assert_eq!(mine.tag_note.as_deref(), Some("preferred for tag coding"));
    // Exactly the +1 tag bonus: everything else about the run is equal.
    assert!(
        (util(&tagged, "beta/org/custom") - util(&plain, "beta/org/custom") - 1.0).abs() < 1e-12
    );
    for other in ["alpha/gpt-5.4", "beta/claude-sonnet-4-5"] {
        assert_eq!(util(&tagged, other), util(&plain, other), "{other}");
    }
    let reason = route_reason(WorkPreference::Economy, &tagged, "beta/org/custom", &[]);
    assert!(reason.contains("preferred for tag coding"), "{reason}");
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

/// The tag bonus is +1 under Economy and Auto and nothing under High
/// Quality outside the leading group (design §12.3).
#[test]
fn tag_bonus_is_one_under_economy_and_auto_only() {
    let mut inputs = [
        cand("plain", 0.7, 6.0, 2.0, 1.0),
        cand("tagged", 0.7, 6.0, 2.0, 1.0),
    ];
    inputs[1].preferred = true;
    for pref in [WorkPreference::Economy, WorkPreference::Auto] {
        let s = score_candidates(pref, &inputs, 0.0, &mut seeded(8));
        let plain = s.iter().find(|x| x.id == "plain").unwrap();
        let tagged = s.iter().find(|x| x.id == "tagged").unwrap();
        assert_eq!(plain.utility, 0.0, "{pref:?}");
        assert_eq!(tagged.utility, 1.0, "{pref:?}");
        assert_eq!(tagged.cost, plain.cost, "{pref:?}");
    }
    let s = score_candidates(WorkPreference::HighQuality, &inputs, 0.0, &mut seeded(8));
    assert_eq!(
        s.iter().find(|x| x.id == "tagged").unwrap().utility,
        0.0,
        "High Quality does not add the bonus"
    );
}

/// High Quality ranks by reliability first; a tagged candidate only
/// wins inside the leading group (design §12.3, §7.2).
#[test]
fn high_quality_tag_priority_stays_inside_the_leading_group() {
    let mut tied = [
        cand("tagged", 0.7, 6.0, 2.0, 1.0),
        cand("plain", 0.7, 6.0, 2.0, 1.0),
    ];
    tied[0].preferred = true;
    let s = score_candidates(WorkPreference::HighQuality, &tied, 0.0, &mut seeded(2));
    assert_eq!(order(&s), ["tagged", "plain"]);
    let mut apart = [
        cand("tagged", 0.55, 0.0, 0.0, 1.0),
        cand("reliable", 0.85, 0.0, 0.0, 1.0),
    ];
    apart[0].preferred = true;
    let s = score_candidates(WorkPreference::HighQuality, &apart, 0.0, &mut seeded(2));
    assert_eq!(order(&s), ["reliable", "tagged"], "outside the group");
}

/// Auto's Thompson draw defines the leading group; inside it the total
/// score (tag +1 included) decides, outside it the draw does (design
/// §12.5).
#[test]
fn auto_leading_group_ranks_by_total_score_including_the_tag() {
    let mut inputs = [
        cand("leader", 0.7, 0.0, 0.0, 1.0),
        cand("tagged", 0.7, 0.0, 0.0, 1.0),
    ];
    inputs[1].preferred = true;
    // explore = 1.0: the second draw of each candidate sets its p.
    let mut draws = [0.0, 0.92, 0.0, 0.90].into_iter();
    let s = score_candidates(WorkPreference::Auto, &inputs, 1.0, &mut || {
        draws.next().unwrap()
    });
    assert!(s.iter().all(|x| x.explored), "{s:?}");
    assert_eq!(
        order(&s),
        ["tagged", "leader"],
        "inside the group the tag bonus outweighs the higher draw"
    );
    // Outside the margin the draw keeps the lead.
    let mut draws = [0.0, 0.95, 0.0, 0.70].into_iter();
    let s = score_candidates(WorkPreference::Auto, &inputs, 1.0, &mut || {
        draws.next().unwrap()
    });
    assert_eq!(order(&s), ["leader", "tagged"]);
}

/// Economy's gate (design §12.4): qualified candidates (posterior ≥
/// 0.6, layer fallback included) rank by total score; without any
/// qualified candidate the highest success wins, however cheap the
/// loser is.
#[test]
fn economy_ranks_qualified_by_score_else_highest_success() {
    let inputs = [
        cand("qualified-dear", 0.7, 6.0, 2.0, 5.0),
        cand("qualified-cheap", 0.7, 6.0, 2.0, 1.0),
        cand("below", 0.55, 6.0, 4.0, 5.0),
    ];
    let s = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(3));
    assert_eq!(order(&s), ["qualified-cheap", "qualified-dear", "below"]);
    assert_eq!(
        s[1].cost, COST_PENALTY_CAP,
        "the cap holds at 5× the cheapest"
    );
    // The threshold itself counts as qualified: 0.6 with no samples.
    let edge = [
        cand("edge", 0.6, 0.0, 0.0, 5.0),
        cand("below-edge", 0.59, 0.0, 0.0, 1.0),
    ];
    let s = score_candidates(WorkPreference::Economy, &edge, 0.0, &mut seeded(3));
    assert_eq!(order(&s), ["edge", "below-edge"]);
    // Nobody qualifies: the highest success wins over the cheaper one.
    let none = [
        cand("hi", 0.55, 6.0, 4.0, 5.0),
        cand("lo", 0.55, 2.0, 8.0, 1.0),
    ];
    let s = score_candidates(WorkPreference::Economy, &none, 0.0, &mut seeded(3));
    assert_eq!(order(&s), ["hi", "lo"]);
    assert!(s.iter().all(|x| x.mean < QUALIFIED_MIN_SUCCESS), "{s:?}");
}

/// The cost term is one point per multiple over the cheapest candidate,
/// capped at three (design §12.2).
#[test]
fn cost_penalty_is_one_point_per_multiple_capped_at_three() {
    let inputs = [
        cand("base", 0.7, 6.0, 2.0, 1.0),
        cand("twice", 0.7, 6.0, 2.0, 2.0),
        cand("dear", 0.7, 6.0, 2.0, 5.0),
    ];
    let s = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(4));
    let g = |id: &str| s.iter().find(|x| x.id == id).unwrap().cost;
    assert_eq!(g("base"), 0.0);
    assert_eq!(g("twice"), 1.0);
    assert_eq!(g("dear"), 3.0, "5× → 4 points, capped at 3");
}

/// The speed term is half a point per multiple over the fastest
/// candidate, capped at 1.5 (design §12.2); without latency samples a
/// candidate pays the neutral midpoint.
#[test]
fn speed_penalty_is_half_a_point_per_multiple_capped() {
    let mut inputs = [
        cand("fast", 0.7, 6.0, 2.0, 1.0),
        cand("slow", 0.7, 6.0, 2.0, 1.0),
    ];
    inputs[0].mean_ms = Some(1_000.0);
    inputs[1].mean_ms = Some(2_000.0);
    let s = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(5));
    assert_eq!(order(&s), ["fast", "slow"]);
    assert_eq!((s[0].time, s[1].time), (0.0, 0.5));
    inputs[1].mean_ms = Some(50_000.0); // 50×, multiple capped at 4
    let s = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(5));
    assert_eq!(s[1].time, 1.5, "0.5 × (4 − 1)");
}

/// Design §12.6: fewer than ten hourly samples is no judgement; then
/// ≥1.5×/≥2.5× the own 7-day first-byte median costs 0.5/1, retries or
/// failures over 20% of the hour add 0.5, the total caps at 1.5, and a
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
    let s = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(11));
    assert_eq!(order(&s), ["cheap", "dear"]);
    assert!(s[0].cost < s[1].cost);
}

/// Price × estimated tokens: a pricier model that uses far fewer tokens
/// can still be cheaper per task.
#[test]
fn priced_cost_uses_measured_tokens_and_the_output_share() {
    let mut a = priced(cand("terse", 0.7, 6.0, 2.0, 3.0), 2.0, 10.0);
    a.mean_tokens = Some(10_000.0);
    let mut b = priced(cand("chatty", 0.7, 6.0, 2.0, 3.0), 1.0, 5.0);
    b.mean_tokens = Some(100_000.0);
    let s = score_candidates(WorkPreference::Economy, &[a, b], 0.0, &mut seeded(12));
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
    let s = score_candidates(WorkPreference::Economy, &[b, a], 0.0, &mut seeded(31));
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
/// candidate's cost known: penalty stays 0 (c44fa82).
#[test]
fn unknown_cost_stays_penalty_free_with_cache_data() {
    let mut a = priced(cand("known", 0.7, 6.0, 2.0, 3.0), 0.14, 0.28);
    a.mean_tokens = Some(1_000_000.0);
    a.price_cache_in = Some(0.01);
    a.cache_share = Some(0.9);
    let mut b = cand("unknown", 0.7, 6.0, 2.0, 3.0);
    b.cost_score = None;
    b.mean_tokens = Some(1_000_000.0);
    b.price_cache_in = Some(0.001);
    b.cache_share = Some(0.9);
    let s = score_candidates(WorkPreference::Economy, &[a, b], 0.0, &mut seeded(41));
    let u = s.iter().find(|x| x.id == "unknown").unwrap();
    assert_eq!(u.cost, 0.0);
    assert_eq!(u.est_cost, None);
    assert!(!u.cost_known);
}

/// Without any price the old cost-score ordering is unchanged; a mix of
/// priced and unpriced candidates compares on one USD scale.
#[test]
fn unpriced_candidates_fall_back_to_the_cost_score() {
    let even = [
        cand("dear", 0.7, 6.0, 2.0, 5.0),
        cand("cheap", 0.7, 6.0, 2.0, 1.0),
    ];
    let s = score_candidates(WorkPreference::Economy, &even, 0.0, &mut seeded(13));
    assert_eq!(order(&s), ["cheap", "dear"]);
    assert_eq!((s[0].cost, s[1].cost), (0.0, COST_PENALTY_CAP));
    // Mixed: cost 5 ≈ $20/Mtok is dearer than a $1/$4 listed price, and
    // cost 1 ≈ $0.3/Mtok is cheaper.
    let mixed = [
        cand("unpriced-dear", 0.7, 6.0, 2.0, 5.0),
        priced(cand("listed", 0.7, 6.0, 2.0, 3.0), 1.0, 4.0),
        cand("unpriced-cheap", 0.7, 6.0, 2.0, 1.0),
    ];
    let s = score_candidates(WorkPreference::Economy, &mixed, 0.0, &mut seeded(14));
    assert_eq!(order(&s), ["unpriced-cheap", "listed", "unpriced-dear"]);
}

/// A much less reliable cheap model still does not win on price.
#[test]
fn a_cheap_unreliable_priced_model_does_not_win() {
    let inputs = [
        priced(cand("cheap", 0.55, 2.0, 8.0, 1.0), 0.1, 0.4),
        priced(cand("frontier", 0.85, 0.0, 0.0, 5.0), 15.0, 75.0),
    ];
    let s = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut seeded(15));
    assert_eq!(order(&s), ["frontier", "cheap"]);
}

/// A model with neither a price nor a cost score (tencent/hy4-flash on
/// a real dispatch, shown as $24.365 against mimo's $1.308) has an
/// unknown cost: no raw cost, no penalty, no est_cost, and it never
/// sets the cheapest-cost base the priced models compare against.
#[test]
fn unknown_cost_is_never_guessed_at_three_dollars() {
    let mut a = priced(cand("mimo/mimo-v2.6-flash", 0.7, 6.0, 2.0, 3.0), 0.14, 0.28);
    a.mean_tokens = Some(1_000_000.0);
    let mut b = cand("tencent/hy4-flash", 0.7, 6.0, 2.0, 3.0);
    b.cost_score = None;
    b.mean_tokens = Some(1_000_000.0);
    let mut c = cand("tencent/deepseek-v4.1-flash-1214", 0.7, 6.0, 2.0, 3.0);
    c.cost_score = None;
    c.mean_tokens = Some(1_000_000.0);
    let s = score_candidates(WorkPreference::Economy, &[a, b, c], 0.0, &mut seeded(21));
    let g = |id: &str| s.iter().find(|x| x.id == id).unwrap();
    for id in ["tencent/hy4-flash", "tencent/deepseek-v4.1-flash-1214"] {
        let x = g(id);
        assert_eq!(x.cost, 0.0, "no cost penalty: {id} {x:?}");
        assert_eq!(x.est_cost, None, "no guessed price: {id} {x:?}");
        assert!(!x.cost_known, "{id}");
    }
    // The priced model keeps its real price: 1M tokens × $0.14 in /
    // $0.28 out, and the unpriced ones do not make it look costly.
    let m = g("mimo/mimo-v2.6-flash");
    assert_eq!(m.cost, 0.0, "{m:?}");
    assert!(m.cost_known);
    let expected = priced_cost((0.14, 0.28), None, None, 1_000_000.0);
    assert!((m.est_cost.unwrap() - expected).abs() < 1e-12, "{m:?}");
    // No pairwise "costlier" when either side's cost is unknown.
    for chosen in ["mimo/mimo-v2.6-flash", "tencent/hy4-flash"] {
        let r = route_reason(WorkPreference::Economy, &s, chosen, &[]);
        assert!(!r.contains("costlier"), "{r}");
    }
}

/// A cost score without a price still compares on the mapped USD scale
/// when the other candidates are priced (no regression to unknown).
#[test]
fn cost_score_without_price_still_gets_the_mapped_penalty() {
    let mixed = [
        priced(cand("listed", 0.7, 6.0, 2.0, 3.0), 1.0, 4.0),
        cand("scored", 0.7, 6.0, 2.0, 1.0),
    ];
    let s = score_candidates(WorkPreference::Economy, &mixed, 0.0, &mut seeded(22));
    let g = |id: &str| s.iter().find(|x| x.id == id).unwrap();
    assert!(g("listed").cost_known && g("scored").cost_known);
    // cost 1 ≈ $0.3/Mtok undercuts the $1/$4 listed price, so the
    // scored candidate is the base and the listed one pays the cap.
    assert_eq!(g("scored").cost, 0.0, "{s:?}");
    assert_eq!(g("listed").cost, COST_PENALTY_CAP, "{s:?}");
    assert!(g("listed").est_cost.is_some());
    assert!(g("scored").est_cost.is_some());
}

/// The pairwise reason never calls a candidate "costlier" when either
/// side's cost is unknown, even when the known side carries a penalty.
#[test]
fn reason_never_says_costlier_with_an_unknown_cost() {
    let mut unknown = sc("b/unknown", 0.9, 5, 0.0, 0.5);
    unknown.cost_known = false;
    let both = [unknown, sc("a/known", 0.9, 5, 2.0, 0.5)];
    let r = route_reason(WorkPreference::Economy, &both, "b/unknown", &[]);
    assert!(!r.contains("costlier"), "{r}");
    // Both sides known: the label still works.
    let known = [sc("a/x", 0.9, 5, 0.0, 0.5), sc("b/y", 0.9, 5, 2.0, 0.5)];
    let r = route_reason(WorkPreference::Economy, &known, "a/x", &[]);
    assert!(r.contains("(costlier)"), "{r}");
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

/// Replays `draws` in order, then panics: a scripted rng.
fn scripted(draws: &[f64]) -> impl FnMut() -> f64 + '_ {
    let mut i = 0;
    move || {
        let v = *draws.get(i).expect("rng called more often than scripted");
        i += 1;
        v
    }
}

/// `top` (utility 0), `b` (-1, n=10), `c` (-1, n=0), `far` (-3, beyond the
/// margin) and `bad` (unqualified, utility 0).
fn explore_pool() -> Vec<CandidateInput> {
    vec![
        cand("top", 0.8, 10.0, 0.0, 1.0),
        cand("b", 0.8, 10.0, 0.0, 2.0),
        cand("c", 0.8, 0.0, 0.0, 2.0),
        cand("far", 0.8, 10.0, 0.0, 5.0),
        cand("bad", 0.4, 0.0, 0.0, 1.0),
    ]
}

#[test]
fn economy_explore_zero_matches_plain_scoring() {
    let inputs = explore_pool();
    let plain = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut || 0.0);
    let s = score_candidates_with(WorkPreference::Economy, &inputs, 0.0, 0.0, &mut || {
        panic!("rate 0 must not draw")
    });
    assert_eq!(plain, s);
    assert_eq!(s[0].id, "top");
    assert!(s.iter().all(|x| !x.explored));
    // A draw at or above the rate also keeps the top pick.
    let s = score_candidates_with(WorkPreference::Economy, &inputs, 0.0, 0.15, &mut || 0.15);
    assert_eq!(order(&s), order(&plain));
    assert!(s.iter().all(|x| !x.explored));
}

#[test]
fn economy_explore_draw_picks_a_non_top_eligible_candidate() {
    let inputs = explore_pool();
    let plain = score_candidates(WorkPreference::Economy, &inputs, 0.0, &mut || 0.0);
    assert_eq!(order(&plain)[..3], ["top", "b", "c"]);
    let draws = [0.01, 0.0];
    let s = score_candidates_with(
        WorkPreference::Economy,
        &inputs,
        0.0,
        0.15,
        &mut scripted(&draws),
    );
    assert_eq!(s[0].id, "b");
    assert!(s[0].explored);
    assert!(s[1..].iter().all(|x| !x.explored));
    assert_eq!(s.len(), plain.len());
    let line = reason_line(WorkPreference::Economy, &s, 0);
    assert!(line.starts_with("Economy (explore): "), "{line}");
}

#[test]
fn economy_explore_never_picks_unqualified_or_beyond_the_margin() {
    let inputs = explore_pool();
    for u in [0.0, 0.2, 0.4, 0.6, 0.8, 0.999] {
        let draws = [0.0, u];
        let s = score_candidates_with(
            WorkPreference::Economy,
            &inputs,
            0.0,
            0.15,
            &mut scripted(&draws),
        );
        assert!(s[0].explored);
        assert!(["b", "c"].contains(&s[0].id.as_str()), "u={u}: {}", s[0].id);
    }
}

#[test]
fn economy_explore_weights_cold_start_models() {
    let inputs = explore_pool();
    // Eligible order is b (n=10, weight 1) then c (n=0, weight 2): the
    // weighted draw lands on b below 1/3 and on c above it.
    for (u, want) in [(0.2, "b"), (0.34, "c"), (0.5, "c"), (0.99, "c")] {
        let draws = [0.0, u];
        let s = score_candidates_with(
            WorkPreference::Economy,
            &inputs,
            0.0,
            0.15,
            &mut scripted(&draws),
        );
        assert_eq!(s[0].id, want, "u={u}");
    }
}

#[test]
fn economy_explore_needs_two_eligible_candidates() {
    let lone = [cand("only", 0.8, 10.0, 0.0, 1.0)];
    let s = score_candidates_with(WorkPreference::Economy, &lone, 0.0, 1.0, &mut || 0.0);
    assert!(!s[0].explored);
    // Top plus one eligible (`b`); `far` and `bad` are not eligible.
    let one = [
        cand("top", 0.8, 10.0, 0.0, 1.0),
        cand("b", 0.8, 10.0, 0.0, 2.0),
        cand("far", 0.8, 10.0, 0.0, 5.0),
        cand("bad", 0.4, 0.0, 0.0, 1.0),
    ];
    let s = score_candidates_with(WorkPreference::Economy, &one, 0.0, 1.0, &mut || 0.0);
    assert_eq!(s[0].id, "top");
    assert!(s.iter().all(|x| !x.explored));
}
