use super::*;
use std::collections::HashMap;
use std::io::Write;

/// The random-selection keys load with any value, change nothing and are
/// reported once each.
#[test]
fn legacy_random_selection_keys_load_and_are_inert() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[orchestrator]\nauto_explore = 1.5\neconomy_explore = \"x\"\nauto_strategy = \"random\"\n",
    )
    .unwrap();
    let cfg = load_profile_config(&path).unwrap();
    assert_eq!(cfg.routing_policy(), RoutingPolicy::default());
    let warnings = deprecation_warnings(&cfg);
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    for (w, key) in warnings
        .iter()
        .zip(["auto_strategy", "auto_explore", "economy_explore"])
    {
        assert!(w.contains(key) && w.contains("deprecated"), "{w}");
    }
    assert!(deprecation_warnings(&Config::default()).is_empty());
}

#[test]
fn routing_policy_defaults_and_partial_overrides() {
    let d = Config::default().routing_policy();
    let mode = |weights, idle_hours, rotation_interval| RoutingMode {
        weights: RoutingWeights::from_array(weights),
        idle_hours,
        rotation_interval,
    };
    assert!(d.idle_rotation);
    assert_eq!(d.auto, mode([0.30, 0.10, 0.10, 0.25, 0.25], 24, 20));
    assert_eq!(d.economy, mode([0.20, 0.40, 0.10, 0.10, 0.20], 24, 20));
    assert_eq!(d.high_quality, mode([0.50, 0.05, 0.05, 0.20, 0.20], 48, 40));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
[orchestrator]
preference = "auto"
[orchestrator.routing]
idle_rotation = false
[orchestrator.routing.auto]
weights = [1, 0, 0, 0, 0]
[orchestrator.routing.high_quality]
idle_hours = 12
"#,
    )
    .unwrap();
    let p = load_profile_config(&path).unwrap().routing_policy();
    assert!(!p.idle_rotation);
    assert_eq!(p.auto, mode([1.0, 0.0, 0.0, 0.0, 0.0], 24, 20));
    assert_eq!(p.economy, d.economy);
    assert_eq!(
        p.high_quality,
        RoutingMode {
            idle_hours: 12,
            ..d.high_quality
        }
    );
}

#[test]
fn routing_policy_rejects_invalid_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    for (body, needle) in [
        ("weights = [0.5, 0.5, 0.5, 0.0, 0.0]", "must sum to 1"),
        ("weights = [1.5, -0.5, 0.0, 0.0, 0.0]", "not negative"),
        ("weights = [nan, 0.0, 0.0, 0.0, 1.0]", "finite"),
        ("weights = [inf, 0.0, 0.0, 0.0, 0.0]", "finite"),
        ("weights = [0.5, 0.5]", "[orchestrator.routing]"),
        ("idle_hours = 0", "idle_hours must be between 1 and 8760"),
        ("idle_hours = 8761", "idle_hours must be between"),
        ("idle_hours = -1", "[orchestrator.routing]"),
        (
            "rotation_interval = 0",
            "rotation_interval must be at least 1",
        ),
        ("rotation = 5", "unknown field"),
    ] {
        std::fs::write(&path, format!("[orchestrator.routing.economy]\n{body}\n")).unwrap();
        let err = load_profile_config(&path).unwrap_err().to_string();
        assert!(err.contains(needle), "{body}: {err}");
    }
}

#[test]
fn economy_preference_accepts_legacy_fast() {
    for v in ["fast", "economy"] {
        let cfg: Config =
            toml::from_str(&format!("[orchestrator]\npreference = \"{v}\"\n")).unwrap();
        assert_eq!(cfg.work_preference(), Some(WorkPreference::Economy), "{v}");
    }
    assert_eq!(WorkPreference::Economy.as_str(), "economy");
    assert_eq!(WorkPreference::Economy.label(), "Economy");
}

/// Build a fresh temp dir; auto-cleaned on drop.
struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
impl TempDir {
    fn new() -> Self {
        let mut p = std::env::temp_dir();
        p.push(format!("nanopi-test-{}", uuid_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn write(&self, name: &str, content: &str) -> PathBuf {
        let p = self.0.join(name);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        p
    }
    fn _unused(&self) -> HashMap<(), ()> {
        HashMap::new()
    }
}

fn uuid_v7() -> String {
    crate::util::uuid::v7().to_string()
}

#[test]
fn allow_store_defaults_off_and_parses() {
    let cfg: Config = toml::from_str(
        "[[extensions]]\npath = \"a.wasm\"\n\n\
             [[extensions]]\npath = \"b.wasm\"\nallow_store = true\n",
    )
    .expect("valid config");
    assert!(
        !cfg.extensions[0].allow_store,
        "a durable store must be opt-in, like every other grant"
    );
    assert!(cfg.extensions[1].allow_store);
}

/// SUPERSEDES stage 1's
/// `a_typod_extension_grant_is_currently_ignored_not_refused`,
/// which pinned the opposite behaviour and said in its own doc
/// comment that flipping it had to be deliberate and visible. This
/// is the flip: `ExtensionConfig` now carries
/// `deny_unknown_fields`, so a typo'd grant is a load error.
///
/// The error must NAME the offending field and the valid
/// alternatives, because "unknown field" alone leaves a user
/// staring at a key that looks correct.
#[test]
fn a_typod_extension_grant_is_a_load_error_naming_the_valid_fields() {
    let err = toml::from_str::<Config>("[[extensions]]\npath = \"a.wasm\"\nallow_contxt = true\n")
        .expect_err(
            "a misspelled grant must be REFUSED — silently ignoring it leaves \
             the user believing they granted a capability they did not",
        );
    let msg = err.to_string();
    assert!(msg.contains("allow_contxt"), "must name the typo: {msg}");
    assert!(
        msg.contains("allow_context"),
        "must offer the valid spelling: {msg}"
    );
}

/// The other half, and the half that catches an accidentally
/// renamed or removed field: a config using EVERY valid
/// `[[extensions]]` key must still load. Without this,
/// `deny_unknown_fields` plus a rename would turn working configs
/// into load errors and only this test would notice.
#[test]
fn a_config_using_every_valid_extension_key_still_loads() {
    let cfg: Config = toml::from_str(
        "[[extensions]]\n\
             path = \"a.wasm\"\n\
             max_files = 8\n\
             allow_network = true\n\
             allow_fs = true\n\
             allow_store = true\n\
             allow_context = true\n\
             allow_tools = [\"read\"]\n\
             url_allowlist = [\"example.com\"]\n\
             events = [\"input\"]\n",
    )
    .expect("every documented key must remain valid");
    let e = &cfg.extensions[0];
    assert_eq!(e.max_files, 8);
    assert!(e.allow_network && e.allow_fs && e.allow_store && e.allow_context);
    assert_eq!(e.allow_tools, vec!["read".to_string()]);
    assert_eq!(e.url_allowlist, vec!["example.com".to_string()]);
    assert_eq!(e.events, vec!["input".to_string()]);
}

/// The new grant parses and is OFF unless asked for — every
/// capability grant defaults closed.
#[test]
fn allow_context_parses_and_defaults_off() {
    let cfg: Config = toml::from_str(
        "[[extensions]]\npath = \"a.wasm\"\n\n\
             [[extensions]]\npath = \"b.wasm\"\nallow_context = true\n",
    )
    .expect("parses");
    assert!(
        !cfg.extensions[0].allow_context,
        "writing the model's instructions must be opt-in, like every \
             other grant"
    );
    assert!(cfg.extensions[1].allow_context);
}

/// The grant that spends money. Same default-closed rule, and worth
/// its own test rather than folding into the every-grant one above:
/// a regression that flipped this default on would let any
/// installed plugin bill the user.
#[test]
fn allow_send_message_parses_and_defaults_off() {
    let cfg: Config = toml::from_str(
        "[[extensions]]\npath = \"a.wasm\"\n\n\
             [[extensions]]\npath = \"b.wasm\"\nallow_send_message = true\n",
    )
    .expect("parses");
    assert!(
        !cfg.extensions[0].allow_send_message,
        "spending the user's money must be opt-in — this is the one \
             grant whose default being wrong costs cash"
    );
    assert!(cfg.extensions[1].allow_send_message);
}

/// `ExtensionConfig` carries `deny_unknown_fields` since stage 2,
/// so the near-miss spellings a user is likeliest to write are load
/// ERRORS naming the key, not grants that parse and do nothing.
#[test]
fn a_typod_send_grant_is_a_load_error_not_a_silent_no_grant() {
    let err =
        toml::from_str::<Config>("[[extensions]]\npath = \"a.wasm\"\nallow_send_messages = true\n")
            .expect_err("a typo must not parse into a silently ungranted plugin");
    let msg = err.to_string();
    assert!(
        msg.contains("allow_send_messages"),
        "and it must name the offending key: {msg}"
    );
}

#[test]
fn disabled_models_are_profile_scoped_and_qualified() {
    let cfg: Config = toml::from_str("disabled_models = ['office/org/model', 'home/*']").unwrap();
    assert!(disabled_model(&cfg.disabled_models, "office", "org/model").is_some());
    assert!(disabled_model(&cfg.disabled_models, "office", "org/other").is_none());
    assert!(disabled_model(&cfg.disabled_models, "home", "anything")
        .unwrap()
        .contains("home/*"));
    assert!(
        Config::default().disabled_models.is_empty(),
        "old configs disable nothing"
    );
    assert!(toml::from_str::<Config>("disabled_models = ['bare']").is_err());
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".nanopi")).unwrap();
    std::fs::write(
        dir.path().join(".nanopi/config.toml"),
        "disabled_models = ['office/*']",
    )
    .unwrap();
    assert!(load_config_from(None, dir.path()).is_err());
}

#[test]
fn builtin_defaults() {
    let c = Config::default();
    assert_eq!(c.model, None);
    assert_eq!(c.base_url, None);
}

/// ORC-01: orchestrator mode is the default main flow and only
/// turns off with an explicit `[experimental] orchestrator = false`.
#[test]
fn experimental_orchestrator_defaults_true() {
    let empty: Config = toml::from_str("").unwrap();
    assert!(empty.experimental.orchestrator_enabled());
    assert!(
        !empty.experimental.orchestrator_is_explicit(),
        "an absent key must not look explicit"
    );

    let off: Config = toml::from_str("[experimental]\norchestrator = false").unwrap();
    assert!(!off.experimental.orchestrator_enabled());
    assert!(off.experimental.orchestrator_is_explicit());

    let on: Config = toml::from_str("[experimental]\norchestrator = true").unwrap();
    assert!(on.experimental.orchestrator_enabled());
    assert!(on.experimental.orchestrator_is_explicit());
}

/// The global→project merge must key on key PRESENCE, not on
/// "differs from the default". Once `true` is the default, a
/// project file saying `orchestrator = true` parses to the same
/// value as an empty section, so a section-level comparison would
/// discard it and let the global `false` win — the opt-IN
/// direction would silently stop working while the opt-OUT
/// direction kept passing.
#[test]
fn project_orchestrator_wins_over_global_in_both_directions() {
    let global_off: Config = toml::from_str("[experimental]\norchestrator = false").unwrap();
    let project_on: Config = toml::from_str("[experimental]\norchestrator = true").unwrap();
    let merged = merge(global_off.clone(), project_on);
    assert!(
        merged.experimental.orchestrator_enabled(),
        "explicit project `true` must beat global `false`"
    );

    let global_on: Config = toml::from_str("[experimental]\norchestrator = true").unwrap();
    let project_off: Config = toml::from_str("[experimental]\norchestrator = false").unwrap();
    let merged = merge(global_on, project_off);
    assert!(
        !merged.experimental.orchestrator_enabled(),
        "explicit project `false` must beat global `true`"
    );

    // A project file that says nothing inherits the global value.
    let project_silent: Config = toml::from_str("").unwrap();
    let merged = merge(global_off, project_silent);
    assert!(
        !merged.experimental.orchestrator_enabled(),
        "an absent project key must inherit the global value"
    );
}

#[test]
fn missing_files_use_defaults() {
    let _h = crate::TempNanopiHome::new();
    let tmp = TempDir::new();
    let c = load_config(tmp.path()).unwrap();
    assert_eq!(c.model, None);
}

#[test]
fn project_overrides_global() {
    let _h = crate::TempNanopiHome::new();
    let tmp = TempDir::new();
    tmp.write(
        ".nanopi/config.toml",
        r#"
model = "project-model"
base_url = "https://project.example/v1"
"#,
    );
    let c = load_config(tmp.path()).unwrap();
    assert_eq!(c.model.as_deref(), Some("project-model"));
    assert_eq!(c.base_url.as_deref(), Some("https://project.example/v1"));
}

#[test]
fn invalid_toml_is_error() {
    let _h = crate::TempNanopiHome::new();
    let tmp = TempDir::new();
    tmp.write(".nanopi/config.toml", "this is not valid toml = === =");
    let r = load_config(tmp.path());
    assert!(matches!(r, Err(ConfigError::Toml { .. })));
}

/// v0.12.0 §2.3: a retired hook key is a hard load error naming both
/// the retired key and its replacement.
#[test]
fn retired_hook_key_is_a_hard_error_naming_the_replacement() {
    let _h = crate::TempNanopiHome::new();
    let tmp = TempDir::new();
    tmp.write(
        ".nanopi/config.toml",
        r#"
[[hooks.pre_tool_use]]
matcher = "*"
command = "echo hi"
"#,
    );
    let r = load_config(tmp.path());
    let err = match r {
        Err(ConfigError::Toml { source, .. }) => source.to_string(),
        other => panic!("expected a Toml error, got {other:?}"),
    };
    assert!(
        err.contains("pre_tool_use"),
        "error should name the retired key: {err}"
    );
    assert!(
        err.contains("tool_execution_start"),
        "error should name the replacement: {err}"
    );
}

/// A `[tool_exec_overrides]` key naming a tool that does not exist
/// is refused at load, naming the valid set — the same rule as a
/// retired hook key. `bahs = "sequential"` would otherwise parse
/// clean, change nothing, and leave the user concluding that
/// concurrent bash is simply still broken.
#[test]
fn an_unknown_tool_exec_override_is_a_load_error_naming_the_valid_set() {
    let _h = crate::TempNanopiHome::new();
    let cwd = std::env::temp_dir().join(format!("np-teo-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(cwd.join(".nanopi")).unwrap();
    std::fs::write(
        cwd.join(".nanopi").join("config.toml"),
        "[tool_exec_overrides]\nbahs = \"sequential\"\n",
    )
    .unwrap();

    let err = load_config(&cwd).expect_err("must refuse an unknown tool name");
    let msg = err.to_string();
    assert!(msg.contains("bahs"), "must name the offending key: {msg}");
    assert!(
        msg.contains("bash"),
        "must list the valid names so the typo is obvious: {msg}"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// And a correct one loads.
#[test]
fn a_valid_tool_exec_override_loads() {
    let _h = crate::TempNanopiHome::new();
    let cwd = std::env::temp_dir().join(format!("np-teo-ok-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(cwd.join(".nanopi")).unwrap();
    std::fs::write(
        cwd.join(".nanopi").join("config.toml"),
        "[tool_exec_overrides]\nbash = \"parallel\"\n",
    )
    .unwrap();

    let cfg = load_config(&cwd).expect("valid override must load");
    assert_eq!(
        cfg.tool_exec_overrides.get("bash"),
        Some(&crate::tool::ExecutionMode::Parallel)
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// A merely-misspelled hook key (never a shipped name) is still a
/// hard error — it just isn't rewritten by the retired-key table.
#[test]
fn misspelled_hook_key_is_still_an_error() {
    let _h = crate::TempNanopiHome::new();
    let tmp = TempDir::new();
    tmp.write(
        ".nanopi/config.toml",
        r#"
[[hooks.turn_startt]]
matcher = "*"
command = "echo hi"
"#,
    );
    let r = load_config(tmp.path());
    assert!(matches!(r, Err(ConfigError::Toml { .. })));
}

#[test]
fn config_loads_provider_field() {
    let text = "provider = \"deepseek\"\n";
    let c: Config = toml::from_str(text).unwrap();
    assert_eq!(c.provider.as_deref(), Some("deepseek"));
}

#[test]
fn merge_preserves_unset_fields() {
    let a = Config {
        model: Some("a-model".into()),
        api_key_file: Some("/tmp/key".into()),
        ..Config::default()
    };
    let b = Config {
        base_url: Some("https://b".into()),
        ..Config::default()
    };
    let m = merge(a, b);
    assert_eq!(m.model.as_deref(), Some("a-model"));
    assert_eq!(m.base_url.as_deref(), Some("https://b"));
    assert_eq!(m.api_key_file.as_deref(), Some(Path::new("/tmp/key")));
}

#[test]
fn config_loads_inline_api_key_and_hooks() {
    let _h = crate::TempNanopiHome::new();
    let tmp = TempDir::new();
    tmp.write(
        ".nanopi/config.toml",
        r#"
model = "cfg-model"
base_url = "https://cfg.example/v1"
api_key = "sk-inline-secret"

[[hooks.tool_execution_start]]
matcher = "bash"
type = "command"
command = "/bin/true"
timeout = 5000

[[hooks.session_start]]
matcher = "*"
type = "command"
command = "/bin/true"
"#,
    );
    let c = load_config(tmp.path()).unwrap();
    assert_eq!(c.model.as_deref(), Some("cfg-model"));
    assert_eq!(c.api_key.as_deref(), Some("sk-inline-secret"));
    // Project hooks are shell commands: they are carried apart from the
    // merged (global) `hooks` so only a trusted project can run them.
    assert!(c.hooks.is_empty());
    assert_eq!(c.project_hooks.tool_execution_start.len(), 1);
    assert_eq!(c.project_hooks.tool_execution_start[0].matcher, "bash");
    assert_eq!(c.project_hooks.session_start.len(), 1);
}

#[test]
fn merge_concatenates_hooks() {
    use crate::agent::hook::HookConfig;
    let a = Config {
        hooks: HooksSection {
            tool_execution_start: vec![HookConfig {
                matcher: "a".into(),
                kind: "command".into(),
                command: "x".into(),
                timeout: 1000,
            }],
            ..HooksSection::default()
        },
        ..Config::default()
    };
    let b = Config {
        hooks: HooksSection {
            tool_execution_start: vec![HookConfig {
                matcher: "b".into(),
                kind: "command".into(),
                command: "y".into(),
                timeout: 1000,
            }],
            ..HooksSection::default()
        },
        ..Config::default()
    };
    let m = merge(a, b);
    assert_eq!(m.hooks.tool_execution_start.len(), 2);
    assert_eq!(m.hooks.tool_execution_start[0].matcher, "a");
    assert_eq!(m.hooks.tool_execution_start[1].matcher, "b");
}

#[test]
fn merge_lets_b_override_a() {
    let a = Config {
        model: Some("a-model".into()),
        ..Config::default()
    };
    let b = Config {
        model: Some("b-model".into()),
        ..Config::default()
    };
    let m = merge(a, b);
    assert_eq!(m.model.as_deref(), Some("b-model"));
}

#[test]
fn merge_project_max_replay_entries_wins_else_global() {
    // Project (b) set, global (a) unset -> project wins.
    let a = Config::default();
    let b = Config {
        max_replay_entries: Some(10),
        ..Config::default()
    };
    assert_eq!(merge(a, b).max_replay_entries, Some(10));

    // Global (a) set, project (b) unset -> global preserved.
    let a = Config {
        max_replay_entries: Some(80),
        ..Config::default()
    };
    let b = Config::default();
    assert_eq!(merge(a, b).max_replay_entries, Some(80));

    // Both unset -> None (caller applies the 40 default).
    assert_eq!(
        merge(Config::default(), Config::default()).max_replay_entries,
        None
    );
}

#[test]
fn config_parses_max_replay_entries() {
    let _h = crate::TempNanopiHome::new();
    let tmp = TempDir::new();
    tmp.write(".nanopi/config.toml", "max_replay_entries = 5\n");
    let c = load_config(tmp.path()).unwrap();
    assert_eq!(c.max_replay_entries, Some(5));
}

#[test]
fn agent_config_defaults() {
    let c: Config = toml::from_str("").unwrap();
    assert_eq!(
        c.agent_config(),
        AgentConfig {
            max_live: 8,
            max_concurrency: 4,
            max_turns: 200,
            token_budget: None,
            timeout_secs: 10_800,
            archive_keep_days: 2,
        }
    );
}

#[test]
fn agent_config_archive_keep_days_zero_is_valid() {
    let c: Config = toml::from_str("[agent]\narchive_keep_days = 0\n").unwrap();
    assert_eq!(c.agent_config().archive_keep_days, 0);
    // Hermetic: never read the developer's real profile.
    let _home = crate::TempNanopiHome::new();
    let tmp = TempDir::new();
    tmp.write(".nanopi/config.toml", "[agent]\narchive_keep_days = 0\n");
    assert!(load_config(tmp.path()).is_ok());
}

#[test]
fn agent_config_partial_override() {
    let c: Config = toml::from_str("[agent]\nmax_live = 2\n").unwrap();
    let a = c.agent_config();
    assert_eq!(a.max_live, 2);
    assert_eq!(a.max_concurrency, 4);
    assert_eq!(a.timeout_secs, 10_800);
}

#[test]
fn agent_zero_caps_rejected_at_load() {
    let _home = crate::TempNanopiHome::new();
    for key in ["max_live", "timeout_secs"] {
        let tmp = TempDir::new();
        tmp.write(".nanopi/config.toml", &format!("[agent]\n{key} = 0\n"));
        let err = load_config(tmp.path()).unwrap_err().to_string();
        assert!(err.contains(key), "{err}");
    }
}

// ----- Issue #4: project values equal to the built-in default must
// still override a non-default global value, through the REAL load
// path (global file + project file → `load_config`).

/// Write an optional global and an optional project `config.toml`,
/// run the real `load_config`, hand back the merged result.
/// `[watchdog]` defaults equal the design table (§3.2), and a project
/// layer overrides only the keys it sets, field by field.
#[test]
fn watchdog_defaults_match_the_design_and_overrides_merge_per_key() {
    let d = WatchdogConfig::default();
    assert!(d.enabled);
    assert_eq!(d.stream_silence_ms, 60_000);
    assert_eq!(d.headers_slow_ms, 45_000);
    assert!(
        d.headers_slow_ms < crate::provider::HEADER_TIMEOUT.as_millis() as u64,
        "headers_slow must be reachable before the header timeout cuts the span"
    );
    assert_eq!(d.tool_overrun_cold_bash_ms, 30 * 60_000);
    assert_eq!(d.tool_overrun_cold_other_ms, 5 * 60_000);
    assert_eq!(d.tool_silent_ms, 600_000);
    assert_eq!(d.same_failing_calls, 3);
    assert_eq!(d.edit_failures, 4);
    assert_eq!(d.retry_storm_count, 5);
    assert_eq!(d.heartbeat_lost_ms, 180_000);
    assert_eq!(d.no_progress_ms, 900_000);
    assert_eq!(d.step_max_ms, 30 * 60_000);
    assert_eq!(d.unknown_pct, 10);

    let global: Config =
        toml::from_str("[watchdog]\ntool_silent_secs = 900\nedit_failures = 6\n").unwrap();
    let project: Config =
        toml::from_str("[watchdog]\nedit_failures = 2\nenabled = false\n").unwrap();
    let merged = merge(global, project).watchdog_config();
    assert_eq!(merged.tool_silent_ms, 900_000, "global key kept");
    assert_eq!(merged.edit_failures, 2, "project key wins");
    assert!(!merged.enabled, "project switch wins");
    assert_eq!(merged.same_failing_calls, 3, "unset keys keep the default");
    let step: Config = toml::from_str("[watchdog]\nstep_max_minutes = 45\n").unwrap();
    assert_eq!(
        step.watchdog_config().step_max_ms,
        45 * 60_000,
        "step_max_minutes is minutes"
    );
}

fn load_layers(global: Option<&str>, project: Option<&str>) -> Config {
    let h = crate::TempNanopiHome::new();
    if let Some(g) = global {
        std::fs::write(h.path().join("config.toml"), g).unwrap();
    }
    let tmp = TempDir::new();
    if let Some(p) = project {
        tmp.write(".nanopi/config.toml", p);
    }
    load_config(tmp.path()).expect("layers must load")
}

#[test]
fn orchestrator_sections_parse_and_project_pool_intersects_patterns() {
    let cfg = load_layers(
        Some(
            r#"
[orchestrator]
model = "work/org/model"
preference = "auto"
thinking = "high"
[workers]
default = "work/org/model"
pool = ["work/*", "personal/a"]
fallback = ["personal/a", "work/org/model"]
fallback_cross_account = false
auto_worktree = true
[workers.overrides]
verifier = "personal/a"
[workers.max_difficulty]
"personal/a" = "easy"
"work/org/model" = "hard"
[budget]
max_tokens_per_run = 100_000
max_frontier_parallel = 2
per_model_tokens = { "work/org/model" = 5_000 }
[verify]
command = "cargo test -q"
"#,
        ),
        Some(
            r#"
[workers]
pool = ["work/org/model", "personal/*", "unlisted/x"]
"#,
        ),
    );
    assert_eq!(cfg.work_preference(), Some(WorkPreference::Auto));
    let o = cfg.orchestrator.unwrap();
    assert_eq!(o.model.unwrap().model(), "org/model");
    assert_eq!(o.thinking.as_deref(), Some("high"));
    let w = cfg.workers.unwrap();
    assert_eq!(w.default.as_ref().unwrap().account(), Some("work"));
    assert_eq!(w.fallback.as_ref().unwrap()[0].model(), "a");
    assert_eq!(
        w.overrides.as_ref().unwrap()["verifier"].account(),
        Some("personal")
    );
    assert!(!w.fallback_cross_account());
    let max = w.max_difficulty.as_ref().unwrap();
    assert_eq!(
        max["personal/a"],
        crate::agent::difficulty::Difficulty::Easy
    );
    assert_eq!(
        max["work/org/model"],
        crate::agent::difficulty::Difficulty::Hard
    );
    assert!(WorkersSection::default().fallback_cross_account());
    assert_eq!(w.auto_worktree, Some(true));
    assert!(w.allows_model("work", "org/model", "work"));
    assert!(w.allows_model("personal", "a", "work"));
    assert!(!w.allows_model("work", "other", "work"));
    assert!(!w.allows_model("personal", "b", "work"));
    assert!(!w.allows_model("unlisted", "x", "work"));
    let b = cfg.budget.unwrap();
    assert_eq!(b.max_tokens_per_run, Some(100_000));
    assert_eq!(b.max_frontier_parallel, Some(2));
    assert_eq!(b.per_model_tokens.unwrap()["work/org/model"], 5_000);
    assert_eq!(
        cfg.verify.unwrap().command.as_deref(),
        Some("cargo test -q")
    );
}

#[test]
fn removed_routing_settings_fail_with_their_replacement() {
    for (body, needle) in [
        ("routing='triage'", "routing was removed"),
        ("routing='orchestrator'", "preference = \"auto\""),
        (
            "routing='fixed'",
            "delete the line `routing = \"fixed\"` from [orchestrator]",
        ),
        ("routing=1", "delete the line `routing = ...`"),
        ("triage_model=''", "triage_model/judge_model was removed"),
        ("triage_model='a/b'", "delete the line"),
        ("judge_model='a/b'", "was removed"),
        ("judger_model='a/b'", "was removed"),
    ] {
        let e = toml::from_str::<Config>(&format!("[orchestrator]\n{body}\n"))
            .unwrap_err()
            .to_string();
        assert!(e.contains(needle), "{body}: {e}");
        // The profile loader reports it as a startup error naming the file.
        let h = crate::TempNanopiHome::new();
        let path = h.path().join("config.toml");
        std::fs::write(&path, format!("[orchestrator]\n{body}\n")).unwrap();
        let tmp = TempDir::new();
        let e = load_config(tmp.path()).unwrap_err().to_string();
        assert!(
            e.contains(&path.display().to_string()) && e.contains("removed"),
            "{e}"
        );
        // The TOML diagnostic points at the stale line.
        assert!(e.contains("line 2"), "{e}");
    }
    // Without a preference, auto routing is simply off: fixed default.
    let cfg: Config = toml::from_str("[workers]\npool=['a/b']\n").unwrap();
    assert_eq!(cfg.work_preference(), None);
}

#[test]
fn project_cannot_enable_workers_or_inject_routing_settings() {
    let cfg = load_layers(
        Some("[orchestrator]\nmodel='a/b'"),
        Some("[workers]\npool=['any/*']"),
    );
    assert!(cfg.workers.is_none());
    let cfg = load_layers(Some("[workers]"), Some("[workers]\npool=[]"));
    assert!(!cfg.workers.unwrap().allows_model("any", "model", "any"));
    let tmp = TempDir::new();
    for project in [
        "[accounts.injected]\nkey_env='OTHER_TOKEN'",
        "[workers]\nfallback=['other/m']",
        "[workers.max_difficulty]\n\"other/m\"='hard'",
        "[orchestrator]\nmodel='other/m'",
        "[verify]\ncommand='unexpected'",
        "[budget]\nmax_tokens_per_run=1",
    ] {
        let path = tmp.write(".nanopi/config.toml", project);
        let e = load_config_from(None, tmp.path()).unwrap_err().to_string();
        assert!(e.contains(&path.display().to_string()));
        assert!(e.contains("global accounts.toml") || e.contains("only restrict"));
    }
}

fn mode_of(c: &Config) -> ToolExecMode {
    c.tool_exec_mode()
}

fn agent_of(c: &Config) -> AgentConfig {
    c.agent_config()
}

fn mode_toml(m: &str) -> String {
    format!("tool_exec_mode = \"{m}\"\n")
}

#[test]
fn tool_exec_mode_layering_matrix_through_load_config() {
    use ToolExecMode::{Parallel, Sequential};
    let seq = mode_toml("sequential");
    let par = mode_toml("parallel");
    // (global, project, expected)
    let cases: [(Option<&str>, Option<&str>, ToolExecMode); 9] = [
        // The reported defect: explicit project parallel must beat
        // global sequential.
        (Some(&seq), Some(&par), Parallel),
        (Some(&par), Some(&seq), Sequential),
        // Absent project key -> global wins.
        (Some(&seq), Some("model = \"x\"\n"), Sequential),
        (Some(&seq), None, Sequential),
        (Some(&par), None, Parallel),
        // Absent global key -> project wins.
        (None, Some(&seq), Sequential),
        (None, Some(&par), Parallel),
        (Some("model = \"x\"\n"), Some(&seq), Sequential),
        // Both absent -> default.
        (None, None, Parallel),
    ];
    for (i, (g, p, want)) in cases.iter().enumerate() {
        let c = load_layers(*g, *p);
        assert_eq!(mode_of(&c), *want, "case {i}: global={g:?} project={p:?}");
    }
}

/// `(key, built-in default, a non-default global value)` for every
/// `[agent]` field.
/// `[agent]` field with a numeric default (`token_budget` defaults
/// to unlimited and has its own test).
const AGENT_FIELDS: [(&str, u64, u64); 5] = [
    ("max_live", 8, 3),
    ("max_concurrency", 4, 2),
    ("max_turns", 200, 7),
    ("timeout_secs", 10_800, 60),
    ("archive_keep_days", 2, 9),
];

fn agent_field(a: &AgentConfig, key: &str) -> u64 {
    match key {
        "max_live" => a.max_live as u64,
        "max_concurrency" => a.max_concurrency as u64,
        "max_turns" => a.max_turns as u64,
        "timeout_secs" => a.timeout_secs,
        "archive_keep_days" => a.archive_keep_days,
        other => panic!("unknown agent key {other}"),
    }
}

#[test]
fn token_budget_defaults_unlimited_and_layers() {
    assert_eq!(agent_of(&load_layers(None, None)).token_budget, None);
    let g = "[agent]\ntoken_budget = 1000\n";
    assert_eq!(
        agent_of(&load_layers(Some(g), None)).token_budget,
        Some(1000)
    );
    assert_eq!(
        agent_of(&load_layers(Some(g), Some("model = \"x\"\n"))).token_budget,
        Some(1000)
    );
    assert_eq!(
        agent_of(&load_layers(Some(g), Some("[agent]\ntoken_budget = 5\n"))).token_budget,
        Some(5)
    );
    assert_eq!(
        agent_of(&load_layers(None, Some(g))).token_budget,
        Some(1000)
    );
}

#[test]
fn every_agent_field_layers_independently_through_load_config() {
    for (key, default, non_default) in AGENT_FIELDS {
        let g = format!("[agent]\n{key} = {non_default}\n");
        let p_default = format!("[agent]\n{key} = {default}\n");
        let p_other = format!("[agent]\n{key} = {}\n", non_default + 1);

        // Project value EQUAL to the built-in default must override
        // a non-default global value.
        let c = load_layers(Some(&g), Some(&p_default));
        assert_eq!(
            agent_field(&agent_of(&c), key),
            default,
            "{key}: project default must win"
        );

        // Project non-default beats global.
        let c = load_layers(Some(&g), Some(&p_other));
        assert_eq!(
            agent_field(&agent_of(&c), key),
            non_default + 1,
            "{key}: project must win"
        );

        // Absent project key -> global wins (project file exists
        // but says nothing about [agent]).
        let c = load_layers(Some(&g), Some("model = \"x\"\n"));
        assert_eq!(
            agent_field(&agent_of(&c), key),
            non_default,
            "{key}: global must survive"
        );
        let c = load_layers(Some(&g), None);
        assert_eq!(
            agent_field(&agent_of(&c), key),
            non_default,
            "{key}: global alone"
        );

        // Global default-valued, project absent -> default.
        let c = load_layers(Some(&p_default), None);
        assert_eq!(
            agent_field(&agent_of(&c), key),
            default,
            "{key}: explicit default"
        );

        // Project only.
        let c = load_layers(None, Some(&g));
        assert_eq!(
            agent_field(&agent_of(&c), key),
            non_default,
            "{key}: project only"
        );

        // Both absent -> built-in default.
        let c = load_layers(None, None);
        assert_eq!(
            agent_field(&agent_of(&c), key),
            default,
            "{key}: both absent"
        );
    }
}

/// A project that sets only `max_turns` must not discard the global
/// `max_concurrency` (the pre-fix section-level merge did exactly
/// that: any non-default `[agent]` replaced the whole section, so
/// the global value fell back to the built-in default).
#[test]
fn agent_fields_fall_through_field_by_field() {
    let c = load_layers(
        Some("[agent]\nmax_concurrency = 2\ntimeout_secs = 60\n"),
        Some("[agent]\nmax_turns = 7\n"),
    );
    let a = agent_of(&c);
    assert_eq!(a.max_turns, 7, "project field applies");
    assert_eq!(
        a.max_concurrency, 2,
        "global field the project did not set survives"
    );
    assert_eq!(a.timeout_secs, 60, "so does every other global field");
    assert_eq!(a.max_live, 8);
    assert_eq!(a.token_budget, None);

    // And the sneaky variant: project sets one field to the default.
    let c = load_layers(
        Some("[agent]\nmax_concurrency = 2\nmax_turns = 7\n"),
        Some("[agent]\nmax_turns = 200\n"),
    );
    let a = agent_of(&c);
    assert_eq!(a.max_turns, 200);
    assert_eq!(a.max_concurrency, 2);
}

/// Zero caps are still refused after the merge, and a project value
/// can repair a bad global one.
#[test]
fn agent_zero_cap_is_judged_on_the_merged_value() {
    let h = crate::TempNanopiHome::new();
    std::fs::write(h.path().join("config.toml"), "[agent]\nmax_live = 0\n").unwrap();
    let tmp = TempDir::new();
    assert!(
        load_config(tmp.path()).is_err(),
        "global zero alone is refused"
    );
    tmp.write(".nanopi/config.toml", "[agent]\nmax_live = 8\n");
    let c = load_config(tmp.path()).expect("project value repairs it");
    assert_eq!(agent_of(&c).max_live, 8);
}

// ----- [session] retention -----

#[test]
fn session_config_defaults() {
    let c: Config = toml::from_str("").unwrap();
    assert_eq!(
        c.session_config(),
        SessionConfig {
            keep_days: 30,
            max_total_mb: 500,
        }
    );
    assert_eq!(Config::default().session_config(), SessionConfig::default());
}

#[test]
fn session_config_zero_disables_and_is_valid() {
    let text = "[session]\nkeep_days = 0\nmax_total_mb = 0\n";
    let c: Config = toml::from_str(text).unwrap();
    assert_eq!(c.session_config().keep_days, 0);
    assert_eq!(c.session_config().max_total_mb, 0);
    let _h = crate::TempNanopiHome::new();
    let tmp = TempDir::new();
    tmp.write(".nanopi/config.toml", text);
    assert!(load_config(tmp.path()).is_ok());
}

#[test]
fn session_config_negative_or_non_numeric_is_refused() {
    for bad in ["keep_days = -1", "max_total_mb = \"big\""] {
        let _h = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        tmp.write(".nanopi/config.toml", &format!("[session]\n{bad}\n"));
        assert!(
            matches!(load_config(tmp.path()), Err(ConfigError::Toml { .. })),
            "{bad} must be refused"
        );
    }
}

/// `(key, built-in default, a non-default global value)` for every
/// `[session]` field.
const SESSION_FIELDS: [(&str, u64, u64); 2] = [("keep_days", 30, 7), ("max_total_mb", 500, 64)];

fn session_field(s: &SessionConfig, key: &str) -> u64 {
    match key {
        "keep_days" => s.keep_days,
        "max_total_mb" => s.max_total_mb,
        other => panic!("unknown session key {other}"),
    }
}

#[test]
fn every_session_field_layers_independently_through_load_config() {
    for (key, default, non_default) in SESSION_FIELDS {
        let g = format!("[session]\n{key} = {non_default}\n");
        let p_default = format!("[session]\n{key} = {default}\n");
        let p_zero = format!("[session]\n{key} = 0\n");
        let get = |c: &Config| session_field(&c.session_config(), key);

        assert_eq!(
            get(&load_layers(Some(&g), Some(&p_default))),
            default,
            "{key}: project default wins"
        );
        assert_eq!(
            get(&load_layers(Some(&g), Some(&p_zero))),
            0,
            "{key}: project 0 wins"
        );
        assert_eq!(
            get(&load_layers(Some(&g), Some("model = \"x\"\n"))),
            non_default,
            "{key}: global survives"
        );
        assert_eq!(
            get(&load_layers(Some(&g), None)),
            non_default,
            "{key}: global alone"
        );
        assert_eq!(
            get(&load_layers(None, Some(&g))),
            non_default,
            "{key}: project only"
        );
        assert_eq!(get(&load_layers(None, None)), default, "{key}: both absent");
    }
    // Field by field: a project that sets one key keeps the other
    // from the global file.
    let c = load_layers(
        Some("[session]\nkeep_days = 7\nmax_total_mb = 64\n"),
        Some("[session]\nkeep_days = 3\n"),
    );
    assert_eq!(
        c.session_config(),
        SessionConfig {
            keep_days: 3,
            max_total_mb: 64
        }
    );
}

/// Started from the home directory, `./.nanopi/config.toml` IS the
/// default profile's file. It must not be layered over another
/// profile as if it were a project config, or switching profiles
/// there silently keeps the default's model and endpoint.
#[test]
fn home_config_is_not_a_project_layer_over_another_profile() {
    let g = crate::TempNanopiHome::new();
    let home = g.path();
    std::fs::write(home.join("config.toml"), "model = \"default-model\"\n").unwrap();
    let office = crate::profile::create_in(home, "office", None).unwrap();
    std::fs::write(&office, "model = \"office-model\"\n").unwrap();

    // cwd = "~": its .nanopi is the nanopi home (via a symlink here).
    let user_home = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(home, user_home.path().join(".nanopi")).unwrap();
    #[cfg(unix)]
    {
        let c = load_config_from(Some(&office), user_home.path()).unwrap();
        assert_eq!(c.model.as_deref(), Some("office-model"));
        let c = load_config_from(Some(&home.join("config.toml")), user_home.path()).unwrap();
        assert_eq!(c.model.as_deref(), Some("default-model"));
    }

    // A real project config still overrides the profile.
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join(".nanopi")).unwrap();
    std::fs::write(
        project.path().join(".nanopi/config.toml"),
        "model = \"project-model\"\n",
    )
    .unwrap();
    let c = load_config_from(Some(&office), project.path()).unwrap();
    assert_eq!(c.model.as_deref(), Some("project-model"));
}

/// ISSUE #5: idle compaction is an opt-in experiment.
#[test]
fn idle_compact_defaults_off_and_merges_by_key() {
    let empty: Config = toml::from_str("").unwrap();
    assert_eq!(empty.experimental.idle_compact_after(), None);
    let zero: Config = toml::from_str("[experimental]\nidle_compact_after_secs = 0").unwrap();
    assert_eq!(zero.experimental.idle_compact_after(), None);
    let on: Config = toml::from_str("[experimental]\nidle_compact_after_secs = 600").unwrap();
    assert_eq!(
        on.experimental.idle_compact_after(),
        Some(std::time::Duration::from_secs(600))
    );
    let merged = merge(on, empty);
    assert_eq!(merged.experimental.idle_compact_after_secs, Some(600));
}

#[test]
fn compaction_auto_compact_defaults_true_and_parses() {
    let empty: Config = toml::from_str("").unwrap();
    assert_eq!(empty.compaction.auto_compact, None);
    assert!(empty.auto_compact());
    let off: Config = toml::from_str("[compaction]\nauto_compact = false").unwrap();
    assert!(!off.auto_compact());
    let on: Config = toml::from_str("[compaction]\nauto_compact = true").unwrap();
    assert!(on.auto_compact());
}

#[test]
fn compaction_auto_compact_merges_by_key_presence() {
    let parse = |t: &str| -> Config { toml::from_str(t).unwrap() };
    let global_off = parse("[compaction]\nauto_compact = false");
    // Project silent: global wins.
    assert!(!merge(global_off.clone(), parse("")).auto_compact());
    // Project explicitly re-enables, even though true is the default.
    assert!(merge(global_off, parse("[compaction]\nauto_compact = true")).auto_compact());
    // Project disables a default global.
    assert!(!merge(parse(""), parse("[compaction]\nauto_compact = false")).auto_compact());
}

#[test]
fn compaction_resume_min_tokens_defaults_parses_and_merges() {
    let parse = |t: &str| -> Config { toml::from_str(t).unwrap() };
    let empty = parse("");
    assert_eq!(empty.compaction.resume_min_tokens, None);
    assert_eq!(empty.resume_min_tokens(), 128_000);
    let low = parse("[compaction]\nresume_min_tokens = 50000");
    assert_eq!(low.resume_min_tokens(), 50_000);
    // Field-level merge: a project setting only auto_compact keeps the
    // global threshold; a project threshold wins.
    let merged = merge(low.clone(), parse("[compaction]\nauto_compact = true"));
    assert_eq!(merged.resume_min_tokens(), 50_000);
    assert!(merged.auto_compact());
    let merged = merge(low, parse("[compaction]\nresume_min_tokens = 0"));
    assert_eq!(merged.resume_min_tokens(), 0);
}

#[test]
fn no_edit_calls_defaults_to_40_and_zero_is_kept() {
    let unset: Config = toml::from_str("").unwrap();
    assert_eq!(unset.watchdog_config().no_edit_calls, 40);
    let off: Config = toml::from_str("[watchdog]\nno_edit_calls = 0\n").unwrap();
    assert_eq!(off.watchdog_config().no_edit_calls, 0);
}
