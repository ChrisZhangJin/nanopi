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
    cfg.workers
        .as_mut()
        .unwrap()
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
        cost_score: cost,
        price: None,
        mean_tokens: None,
        mean_ms: None,
        load: 0.0,
        low_balance: 0.0,
        layer: "account/model/difficulty",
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
    assert_eq!((s[0].cost, s[1].cost), (1.0, 0.0));
    assert_eq!(s[0].time, 0.5, "unknown time is the midpoint");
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
        penalty: 0.0,
        balance_penalty: 0.0,
        utility,
        explored: false,
        n,
        mean,
        close: true,
        layer: "account/model/difficulty",
        preferred: false,
        tag_note: None,
    }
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
    // 0.92 vs 0.70: far outside the reliability margin, so the cheap,
    // fast model ranks after the reliable one under every preference.
    let mut inputs = vec![
        cand("reliable", 0.85, 9.0, 0.5, 5.0),
        cand("cheap", 0.55, 6.0, 3.0, 1.0),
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
    // High Quality only uses cost and time to break reliability ties.
    let s = score_candidates(WorkPreference::HighQuality, &inputs, 0.0, &mut seeded(4));
    assert_eq!(order(&s), ["dear", "quick"]);
}

fn tag_row(account: &str, model: &str, s: f64, f: f64) -> crate::stats::outcome::TagOutcome {
    crate::stats::outcome::TagOutcome {
        account: account.into(),
        model: model.into(),
        tag: "coding".into(),
        w_succ: s,
        w_fail: f,
        n: (s + f) as u64,
    }
}

/// Design §6.4: a model the user tagged for the task's tag ranks first,
/// even ahead of a more reliable one, and the reason says so; it yields
/// only when it is clearly worse on that tag, also stated.
#[test]
fn tag_preferred_model_ranks_first_unless_clearly_worse() {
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
    r.preference = Some(WorkPreference::HighQuality);
    let candidates = r.ranked(None);
    let custom = candidates
        .iter()
        .find(|m| m.id == "beta/org/custom")
        .unwrap();
    assert_eq!(r.model_tags(custom), ["coding"]);
    let ids = |s: &[Scored]| s.iter().map(|x| x.id.clone()).collect::<Vec<_>>();
    // Without a task tag, org/custom does not lead.
    let plain = r.score_tagged(
        &candidates,
        Difficulty::Easy,
        &BTreeMap::new(),
        &[],
        None,
        |_| 0.0,
    );
    assert_ne!(plain[0].id, "beta/org/custom", "{:?}", ids(&plain));
    // With the matching tag, the tagged model ranks first.
    let rows = [tag_row("beta", "org/custom", 3.0, 1.0)];
    let tagged = r.score_tagged(
        &candidates,
        Difficulty::Easy,
        &BTreeMap::new(),
        &[],
        Some(("coding", &rows)),
        |_| 0.0,
    );
    assert_eq!(tagged[0].id, "beta/org/custom", "{:?}", ids(&tagged));
    let reason = route_reason(WorkPreference::HighQuality, &tagged, "beta/org/custom", &[]);
    assert!(reason.contains("preferred for tag coding"), "{reason}");
    // Another tag: no preference.
    let other = r.score_tagged(
        &candidates,
        Difficulty::Easy,
        &BTreeMap::new(),
        &[],
        Some(("docs", &[])),
        |_| 0.0,
    );
    assert_eq!(ids(&other), ids(&plain));
    // Clearly worse on the tag (0 of 6): it yields, and the reason says why.
    let bad = [tag_row("beta", "org/custom", 0.0, 6.0)];
    let yielded = r.score_tagged(
        &candidates,
        Difficulty::Easy,
        &BTreeMap::new(),
        &[],
        Some(("coding", &bad)),
        |_| 0.0,
    );
    assert_eq!(ids(&yielded), ids(&plain));
    let reason = route_reason(WorkPreference::HighQuality, &yielded, &yielded[0].id, &[]);
    assert!(
        reason.contains("tag coding: org/custom yields") && reason.contains("clearly worse"),
        "{reason}"
    );
    // Too few samples on the tag: still preferred.
    let few = [tag_row("beta", "org/custom", 0.0, 2.0)];
    let kept = r.score_tagged(
        &candidates,
        Difficulty::Easy,
        &BTreeMap::new(),
        &[],
        Some(("coding", &few)),
        |_| 0.0,
    );
    assert_eq!(kept[0].id, "beta/org/custom");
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
    assert!((priced_cost((2.0, 10.0), 10_000.0) - 0.032).abs() < 1e-9);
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
    assert_eq!((s[0].cost, s[1].cost), (0.0, 1.0));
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
