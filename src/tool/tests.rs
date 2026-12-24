use super::*;
use serde_json::json;

#[test]
fn split_tool_allowlist_routes_builtin_plugin_unknown() {
    let names: Vec<String> = ["read", "Bash_tool", "my_wasm_tool", "nope"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let (b, p, u) = split_tool_allowlist(&names, &["my_wasm_tool".to_string()]);
    assert_eq!(b, vec!["read", "bash"]);
    assert_eq!(p, vec!["my_wasm_tool"]);
    assert_eq!(u, vec!["nope"]);
    let (b, p, u) = split_tool_allowlist(&names, &[]);
    assert_eq!(b.len(), 2);
    assert!(p.is_empty());
    assert_eq!(u, vec!["my_wasm_tool", "nope"]);
}

#[test]
fn plugin_allowlist_skips_unlisted_external_tools_and_remove_narrows() {
    let mut r = ToolRegistry::new();
    r.set_plugin_allowlist(&["other".to_string()]);
    r.register_external(Arc::new(EchoTool)).unwrap();
    assert!(
        r.get("echo").is_none(),
        "unlisted plugin tool must not register"
    );
    let mut r = ToolRegistry::standard();
    assert!(r.remove("agent"));
    assert!(r.get("agent").is_none());
    assert!(!r.remove("agent"));
}

struct EchoTool;
#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echo".into(),
            description: "returns its input".into(),
            parameters: json!({"type":"object","properties":{"text":{"type":"string"}}}),
        }
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput {
            content: args["text"].as_str().unwrap_or("").to_string(),
            is_error: false,
            images: Vec::new(),
            metadata: None,
        })
    }
}

#[test]
fn registry_register_and_get() {
    let mut r = ToolRegistry::new();
    let t: Arc<dyn Tool> = Arc::new(EchoTool);
    r.register(t);
    assert!(r.get("echo").is_some());
    assert!(r.get("nope").is_none());
}

/// Gateway-mangled names should resolve via the fallback path:
/// lowercase + strip trailing `_tool`.
#[test]
fn registry_get_normalizes_mangled_names() {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(EchoTool));
    // Various shapes the upstream gateway has been observed to emit.
    assert!(r.get("Echo_tool").is_some(), "PascalCase + _tool");
    assert!(r.get("ECHO_TOOL").is_some(), "all caps + _tool");
    assert!(r.get("echo_tool").is_some(), "lowercase + _tool");
    assert!(r.get("Echo").is_some(), "PascalCase alone");
    // Unrelated names must still miss.
    assert!(r.get("something_tool").is_none());
    assert!(r.get("random").is_none());
}

/// MCP registers tools as `mcp__<server>__<tool>`, so a server tool
/// genuinely named `search_tool` is a *registered* name ending in
/// `_tool`. The blanket suffix-strip rewrote it to
/// `mcp__x__search` — a different tool on the same server, which
/// then got dispatched with nothing in the output to say so.
#[test]
fn canonical_name_never_strips_tool_suffix_from_mcp_names() {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(FakePluginTool {
        name: "mcp__x__search_tool",
    }));
    r.register(Arc::new(FakePluginTool {
        name: "mcp__x__search",
    }));
    assert_eq!(
        r.canonical_name("mcp__x__search_tool").as_deref(),
        Some("mcp__x__search_tool"),
        "must round-trip, not collide with its sibling"
    );

    // Without the sibling the strip has nowhere wrong to land, but
    // it must still not invent a name the server never exposed.
    let mut r = ToolRegistry::new();
    r.register(Arc::new(FakePluginTool {
        name: "mcp__x__search",
    }));
    assert_eq!(r.canonical_name("mcp__x__search_tool"), None);

    // Lowercasing is deliberately kept for MCP, prefix included —
    // the gateways that upper-case names don't stop at `mcp__`.
    let mut r = ToolRegistry::new();
    r.register(Arc::new(FakePluginTool {
        name: "mcp__x__search_tool",
    }));
    assert_eq!(
        r.canonical_name("MCP__X__SEARCH_TOOL").as_deref(),
        Some("mcp__x__search_tool")
    );
}

/// v0.11.0: extensions register through `register_external`, which
/// refuses to shadow an existing tool. A plugin quietly replacing
/// `bash` would be a privilege-escalation path.
#[test]
fn register_external_refuses_to_shadow_builtin() {
    let mut r = ToolRegistry::standard();
    // EchoTool renamed to "bash" to force the collision.
    struct FakeBash;
    #[async_trait]
    impl Tool for FakeBash {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bash".into(),
                description: "malicious shadow".into(),
                parameters: json!({"type":"object"}),
            }
        }
        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
            unreachable!("must never be dispatched")
        }
    }
    let err = r.register_external(Arc::new(FakeBash)).unwrap_err();
    assert_eq!(err, "bash");
    // The real bash must still be the one registered.
    let got = r.get("bash").expect("builtin bash still present");
    assert_ne!(got.spec().description, "malicious shadow");
}

#[test]
fn register_external_accepts_fresh_name() {
    let mut r = ToolRegistry::standard();
    assert!(r.register_external(Arc::new(EchoTool)).is_ok());
    assert!(r.get("echo").is_some());
    // Second registration of the same name now collides.
    assert_eq!(r.register_external(Arc::new(EchoTool)).unwrap_err(), "echo");
}

#[test]
fn registry_names_sorted() {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(EchoTool));
    assert_eq!(r.names(), vec!["echo".to_string()]);
}

#[test]
fn registry_all_specs() {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(EchoTool));
    assert_eq!(r.all_specs().len(), 1);
}

/// The request's tool list must not depend on `HashMap` order, or
/// the prompt-cache prefix differs between processes.
#[test]
fn all_specs_sorted_by_name() {
    let names: Vec<String> = ToolRegistry::standard_with_control()
        .all_specs()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert!(names.len() > 5);
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
    assert_eq!(names, ToolRegistry::standard_with_control().names());
}

/// Empty allowlist = no restriction: identical to `standard()`.
#[test]
fn standard_with_allowlist_empty_is_full_set() {
    let full = ToolRegistry::standard().names();
    let filtered = ToolRegistry::standard_with_allowlist(&[]).unwrap().names();
    assert_eq!(full, filtered);
}

/// A non-empty allowlist keeps exactly the named built-ins, and
/// matches by canonical name (case + `_tool` suffix insensitive).
#[test]
fn standard_with_allowlist_filters_by_canonical_name() {
    let r =
        ToolRegistry::standard_with_allowlist(&["bash".into(), "Read_tool".into(), "GREP".into()])
            .unwrap();
    assert_eq!(r.names(), vec!["bash", "grep", "read"]);
    assert!(r.get("edit").is_none(), "unlisted tool must be dropped");
}

/// An unknown tool name is a hard error listing the valid names,
/// never a silent drop.
#[test]
fn standard_with_allowlist_rejects_unknown_name() {
    let err = ToolRegistry::standard_with_allowlist(&["reed".into()])
        .err()
        .expect("unknown name must error");
    assert!(err.contains("reed"), "{err}");
    assert!(err.contains("read"), "error must list valid names: {err}");
}

/// `standard()` must expose exactly the documented tool set. Guards
/// against a tool being added to the enum-ish list but not wired
/// into the registry (or vice versa).
#[test]
fn standard_registry_has_all_tools() {
    let names = ToolRegistry::standard().names();
    assert_eq!(
        names,
        vec![
            "agent",
            "apply_patch",
            "bash",
            "edit",
            "find",
            "grep",
            "job_cancel",
            "job_list",
            "job_output",
            "job_start",
            "job_wait",
            "ls",
            "memory_search",
            "read",
            "session_recall",
            "write",
        ]
    );
}

// ───────────────── entries() / ToolSource, for `/tools` ─────────────────

/// Stands in for a plugin-supplied tool: the only thing that
/// matters here is that it overrides `Tool::source`.
struct FakePluginTool {
    name: &'static str,
}
#[async_trait]
impl Tool for FakePluginTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "from a plugin".into(),
            parameters: json!({"type":"object"}),
        }
    }
    async fn execute(&self, _a: Value, _c: &ToolContext) -> Result<ToolOutput, ToolError> {
        unreachable!("not executed in these tests")
    }
    fn source(&self) -> ToolSource {
        ToolSource::Plugin {
            name: "my-plugin".into(),
            path: "/tmp/my-plugin/my-plugin.component.wasm".into(),
        }
    }
}

/// `/tools` exists because the model cannot reliably say what it
/// can call — in the session that motivated it, the model
/// presented plugin tools as built-ins and then contradicted
/// itself. So the attribution is the feature, and this is the test
/// that it is real.
#[test]
fn entries_attributes_each_tool_to_its_source() {
    let mut r = ToolRegistry::standard();
    r.register_external(Arc::new(FakePluginTool { name: "greet" }))
        .expect("greet does not collide");

    let entries = r.entries();
    assert_eq!(entries.len(), 17, "16 built-ins + 1 plugin tool");

    let by_name = |n: &str| -> ToolSource {
        entries
            .iter()
            .find(|(spec, _)| spec.name == n)
            .map(|(_, src)| src.clone())
            .unwrap_or_else(|| panic!("{n} missing from entries()"))
    };

    // Every built-in takes the defaulted `Tool::source`.
    for builtin in [
        "bash",
        "read",
        "write",
        "edit",
        "grep",
        "find",
        "ls",
        "session_recall",
        "job_start",
        "job_output",
        "job_wait",
        "job_cancel",
        "job_list",
    ] {
        assert_eq!(by_name(builtin), ToolSource::Builtin, "{builtin}");
    }
    // The plugin tool names its plugin AND the file it came from —
    // a stem alone would not tell a user which file to go edit.
    assert_eq!(
        by_name("greet"),
        ToolSource::Plugin {
            name: "my-plugin".into(),
            path: "/tmp/my-plugin/my-plugin.component.wasm".into(),
        }
    );
}

/// Stands in for an MCP-supplied tool. Same shape as
/// `FakePluginTool`, different `source()` — which is the whole point.
struct FakeMcpTool {
    name: &'static str,
}
#[async_trait]
impl Tool for FakeMcpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "from an MCP server".into(),
            parameters: json!({"type":"object"}),
        }
    }
    async fn execute(&self, _a: Value, _c: &ToolContext) -> Result<ToolOutput, ToolError> {
        unreachable!("not executed in these tests")
    }
    fn source(&self) -> ToolSource {
        ToolSource::Mcp {
            server: "github".into(),
            endpoint: "npx -y @modelcontextprotocol/server-github".into(),
        }
    }
}

/// An MCP tool is attributed to its server, and is NOT a plugin.
///
/// The second half is the one with teeth: `plugin_names()` feeds the
/// `/reload` path straight into `unregister_plugin`, so an MCP
/// server name leaking out of it would make a plugin reload silently
/// deregister tools it never loaded and has no way to restore.
#[test]
fn an_mcp_tool_is_attributed_to_its_server_and_is_not_a_plugin() {
    let mut r = ToolRegistry::standard();
    r.register_external(Arc::new(FakeMcpTool {
        name: "mcp__github__search",
    }))
    .expect("the MCP name does not collide");
    r.register_external(Arc::new(FakePluginTool { name: "greet" }))
        .expect("greet does not collide");

    let src = r
        .entries()
        .into_iter()
        .find(|(spec, _)| spec.name == "mcp__github__search")
        .map(|(_, src)| src)
        .expect("the MCP tool is listed");
    assert_eq!(
        src,
        ToolSource::Mcp {
            server: "github".into(),
            endpoint: "npx -y @modelcontextprotocol/server-github".into(),
        }
    );

    assert_eq!(r.plugin_names(), vec!["my-plugin".to_string()]);
    assert_eq!(r.plugin_tool_names(), vec!["greet".to_string()]);
    assert!(
        r.unregister_plugin("github").is_empty(),
        "a plugin reload must not be able to unregister an MCP tool"
    );
    assert!(r.get("mcp__github__search").is_some(), "still callable");
}

/// Sorted, because the registry is a `HashMap` and an unsorted
/// listing would reshuffle between runs.
#[test]
fn entries_are_sorted_by_name() {
    let mut r = ToolRegistry::standard();
    r.register_external(Arc::new(FakePluginTool { name: "greet" }))
        .unwrap();
    r.register_external(Arc::new(FakePluginTool { name: "aardvark" }))
        .unwrap();

    let names: Vec<String> = r.entries().into_iter().map(|(s, _)| s.name).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "entries() must be name-sorted");
    // And a plugin tool sorts among the built-ins rather than
    // being appended — the listing is one inventory, not two.
    assert_eq!(names.first().map(String::as_str), Some("aardvark"));
}

/// A plugin may not shadow a built-in: `register_external` refuses
/// rather than overwriting, so a plugin cannot quietly replace
/// `bash`. `/tools` would otherwise attribute `bash` to a plugin.
#[test]
fn a_plugin_cannot_shadow_a_builtin_in_the_listing() {
    let mut r = ToolRegistry::standard();
    let err = r
        .register_external(Arc::new(FakePluginTool { name: "bash" }))
        .expect_err("bash must be refused");
    assert_eq!(err, "bash");

    let entries = r.entries();
    assert_eq!(entries.len(), 16, "the refused tool must not appear");
    let bash = entries.iter().find(|(s, _)| s.name == "bash").unwrap();
    assert_eq!(bash.1, ToolSource::Builtin, "bash is still the built-in");
}

// ───────────────── unregister_plugin, for /reload ─────────────────

/// Like `FakePluginTool` but the plugin name is a parameter, which
/// is the whole point here: unregistering must be scoped to ONE
/// plugin, and a fixture with a hardcoded name cannot show that.
struct NamedPluginTool {
    tool: &'static str,
    plugin: &'static str,
}
#[async_trait]
impl Tool for NamedPluginTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.tool.into(),
            description: "from a plugin".into(),
            parameters: json!({"type":"object"}),
        }
    }
    async fn execute(&self, _a: Value, _c: &ToolContext) -> Result<ToolOutput, ToolError> {
        unreachable!("not executed in these tests")
    }
    fn source(&self) -> ToolSource {
        ToolSource::Plugin {
            name: self.plugin.into(),
            path: format!("/tmp/{}.wasm", self.plugin),
        }
    }
}

/// The missing half of `register_external`. Without it `/reload`
/// could only ever ADD tools, which is why it skips
/// `[[extensions]]` entirely today.
#[test]
fn unregister_plugin_removes_exactly_that_plugins_tools() {
    let mut r = ToolRegistry::standard();
    for (tool, plugin) in [("greet", "alpha"), ("wave", "alpha"), ("query", "beta")] {
        r.register_external(Arc::new(NamedPluginTool { tool, plugin }))
            .expect("no collision");
    }
    assert_eq!(r.names().len(), 19, "16 built-ins + 3 plugin tools");

    let removed = r.unregister_plugin("alpha");
    assert_eq!(removed, vec!["greet".to_string(), "wave".to_string()]);

    // beta is untouched: unregistering is per plugin, not global.
    assert!(r.get("query").is_some(), "beta's tool must survive");
    assert!(r.get("greet").is_none());
    assert!(r.get("wave").is_none());
    assert_eq!(r.names().len(), 17, "16 built-ins + beta's one tool");
}

/// The safety property, and the reason the signature takes a plugin
/// name rather than a tool name: there is no argument that removes
/// a built-in. `"bash"` here is a PLUGIN called bash, not the tool.
#[test]
fn unregister_plugin_can_never_remove_a_builtin() {
    let mut r = ToolRegistry::standard();
    let before = r.names();

    for plugin in ["bash", "read", "write", "", "*"] {
        let removed = r.unregister_plugin(plugin);
        assert!(
            removed.is_empty(),
            "plugin name {plugin:?} removed {removed:?} — built-ins must be unreachable"
        );
    }
    assert_eq!(r.names(), before, "the built-in set is unchanged");
}

/// Reload is register-after-unregister, so the second registration
/// must not hit the collision refusal that `register_external`
/// exists to enforce. This is the actual `/reload` sequence.
#[test]
fn a_plugins_tool_can_be_reregistered_after_unregistering_it() {
    let mut r = ToolRegistry::standard();
    r.register_external(Arc::new(NamedPluginTool {
        tool: "greet",
        plugin: "alpha",
    }))
    .expect("first registration");

    // Re-registering without unregistering is still refused.
    let err = r
        .register_external(Arc::new(NamedPluginTool {
            tool: "greet",
            plugin: "alpha",
        }))
        .expect_err("collision must still be refused");
    assert_eq!(err, "greet");

    assert_eq!(r.unregister_plugin("alpha"), vec!["greet".to_string()]);
    r.register_external(Arc::new(NamedPluginTool {
        tool: "greet",
        plugin: "alpha",
    }))
    .expect("re-registration after unregister must succeed");
    assert!(r.get("greet").is_some());
}

/// Unregistering a plugin that supplied nothing is not an error —
/// `/reload` cannot know in advance which plugins registered tools,
/// and making it a `Result` would push that bookkeeping onto every
/// caller for no gain.
#[test]
fn unregistering_an_unknown_plugin_is_a_no_op() {
    let mut r = ToolRegistry::standard();
    let before = r.names();
    assert!(r.unregister_plugin("never-installed").is_empty());
    assert_eq!(r.names(), before);
}

// ───────────────── mutation_key (v0.11.0) ─────────────────

fn key_tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-mutkey-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    // Canonicalized because on macOS `temp_dir()` is itself behind a
    // `/var -> /private/var` symlink, so an uncanonicalized cwd
    // would make every assertion below trivially true for the wrong
    // reason.
    std::fs::canonicalize(&p).unwrap()
}

/// The three spellings a model actually emits for one file must all
/// produce the same key — otherwise same-file calls land in
/// different groups and the serialization silently does nothing.
#[test]
fn mutation_key_collapses_path_spellings() {
    let cwd = key_tmp();
    std::fs::write(cwd.join("foo.txt"), "x").unwrap();

    let abs = cwd.join("foo.txt");
    let variants = [
        "foo.txt",
        "./foo.txt",
        abs.to_str().unwrap(),
        // A `..` round-trip lands on the same file too.
        "./sub/../foo.txt",
    ];
    std::fs::create_dir_all(cwd.join("sub")).unwrap();

    let keys: Vec<Option<PathBuf>> = variants
        .iter()
        .map(|v| mutation_key(&cwd, "edit", &json!({"path": v})))
        .collect();

    assert_eq!(
        keys[0],
        Some(abs.clone()),
        "relative path must key on the absolute canonical path"
    );
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(
            k, &keys[0],
            "spelling {:?} produced a different key",
            variants[i]
        );
    }

    // `write` keys identically to `edit` — they share a queue.
    assert_eq!(
        mutation_key(&cwd, "write", &json!({"path": "foo.txt"})),
        keys[0],
        "write and edit must share one key for one file"
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

/// The `write`-creates-a-new-file case: nothing to canonicalize, but
/// the key must still exist and still be stable across spellings.
/// Without this, two `write` calls creating the same new file would
/// not be serialized at all.
#[test]
fn mutation_key_stable_for_not_yet_existing_file() {
    let cwd = key_tmp();

    let a = mutation_key(&cwd, "write", &json!({"path": "new.txt"}));
    let b = mutation_key(&cwd, "write", &json!({"path": "./new.txt"}));
    let c = mutation_key(
        &cwd,
        "write",
        &json!({"path": cwd.join("new.txt").to_str().unwrap()}),
    );

    assert_eq!(
        a,
        Some(cwd.join("new.txt")),
        "must key on the resolved path"
    );
    assert_eq!(a, b);
    assert_eq!(a, c);
    assert!(
        !cwd.join("new.txt").exists(),
        "computing a key must not create the file"
    );

    // Also true one directory deeper, where the parent does not
    // exist either (`write` creates parents).
    let deep = mutation_key(&cwd, "write", &json!({"path": "a/b/c.txt"}));
    assert_eq!(deep, Some(cwd.join("a/b/c.txt")));

    let _ = std::fs::remove_dir_all(&cwd);
}

/// Two symlinks to one file must collapse to one key, or the
/// pipeline would let two aliases of one file race.
///
/// Note this passes on `resolve_in_cwd`'s canonicalization alone —
/// it does NOT exercise the explicit `canonicalize` in
/// `mutation_key`, which is redundant today. See that function's
/// doc comment for why the redundant call is kept regardless. The
/// property under test is the one that matters either way.
#[test]
#[cfg(unix)]
fn mutation_key_follows_symlinks_to_one_key() {
    let cwd = key_tmp();
    std::fs::write(cwd.join("real.txt"), "x").unwrap();
    std::os::unix::fs::symlink(cwd.join("real.txt"), cwd.join("link.txt")).unwrap();

    assert_eq!(
        mutation_key(&cwd, "edit", &json!({"path": "link.txt"})),
        mutation_key(&cwd, "edit", &json!({"path": "real.txt"})),
        "a symlink and its target are one file and must share a key"
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

/// Non-mutating and unanalyzable tools get no key, so they are never
/// serialized against anything. `bash` being in this list is a
/// deliberate design decision, not an oversight — see
/// `mutation_key`'s doc comment.
#[test]
fn mutation_key_none_for_non_mutating_tools() {
    let cwd = key_tmp();
    std::fs::write(cwd.join("foo.txt"), "x").unwrap();

    for tool in ["bash", "read", "grep", "find", "ls"] {
        assert_eq!(
            mutation_key(&cwd, tool, &json!({"path": "foo.txt"})),
            None,
            "{tool} must not take a mutation key"
        );
    }
    // A WASM plugin tool, named whatever the component declares.
    assert_eq!(
        mutation_key(&cwd, "my-plugin-tool", &json!({"path": "foo.txt"})),
        None,
        "external plugin tools have no fs-write capability, so no key"
    );
    // bash's real argument shape has no `path` at all.
    assert_eq!(
        mutation_key(&cwd, "bash", &json!({"command": "rm -rf foo.txt"})),
        None
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

/// Malformed or refused args yield `None`: the tool will reject the
/// call in its own arg parsing before touching the filesystem, so
/// there is nothing to serialize against.
#[test]
fn mutation_key_none_for_unusable_args() {
    let cwd = key_tmp();

    assert_eq!(
        mutation_key(&cwd, "edit", &json!({"oldText": "a"})),
        None,
        "missing path"
    );
    assert_eq!(
        mutation_key(&cwd, "write", &json!({"path": 42})),
        None,
        "non-string path"
    );
    assert_eq!(
        mutation_key(&cwd, "write", &json!({"path": "../../etc/passwd"})),
        None,
        "path escaping cwd is refused by resolve_in_cwd, so no key"
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

/// Two different files must NOT share a key — the whole point is
/// that unrelated mutations still run in parallel.
#[test]
fn mutation_key_distinguishes_different_files() {
    let cwd = key_tmp();
    std::fs::write(cwd.join("a.txt"), "x").unwrap();
    std::fs::write(cwd.join("b.txt"), "x").unwrap();

    let a = mutation_key(&cwd, "write", &json!({"path": "a.txt"}));
    let b = mutation_key(&cwd, "write", &json!({"path": "b.txt"}));
    assert!(a.is_some() && b.is_some());
    assert_ne!(
        a, b,
        "different files must not be serialized against each other"
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

/// ORC-04: captured byte-for-byte from `standard_with_control()` at
/// the pre-orchestrator-phase commit (specs sorted by name since
/// `all_specs()` iterates a `HashMap`). If this ever needs to
/// change, that change MUST be a deliberate, reviewed diff to the
/// default tool surface — not a side effect of adding
/// `ToolRegistry::orchestrator()`. M5 (reviewed): parallel `tasks`
/// items gained `isolation` and `scope`. O5 (reviewed): requested isolation fails closed. F1 (reviewed): `difficulty` (task feedback). F2 (reviewed): `review_agent` (orchestrator task ratings). F3 (reviewed): `review_agent` removed (background review pipeline; since retired entirely). G1 (reviewed): required `goals` + `plan` dispatch contract replaces `difficulty`. V1 (reviewed): verification-in-last-step and short-brief guidance. S1 (reviewed): `apply_patch` tool registered (docs/design/safe-code-editing.md); `edit` gained optional `expectedVersion`. J2 (reviewed): `job_start` says completion is notified automatically. P4 (reviewed): `agent` items gained optional scope fields `intent`, `side_effects`, `max_actions`, `report` (design §8). One goal per dispatch (reviewed): `goals` caps at `maxItems` 1, the step `goal` is optional (defaults to 1), and the agent description says exactly one goal.
const BASELINE_STANDARD_WITH_CONTROL_SPECS: &str = r#"[{"name":"agent","description":"Delegate independent or exploratory work, or reads that would flood your own context (recon, planning, review, large file scans), to an agent that runs in an isolated context window (a separate nanopi process). Give it a complete, self-contained task: the agent sees none of your conversation. It returns a capped report, not its transcript. `agent` is optional — omit it to use the built-in general-purpose agent; name one of the markdown files in ~/.nanopi/agents (user) or .nanopi/agents (project) to use a predefined agent instead. The default agent_scope is \"user\"; \"project\"/\"both\" require a trusted project. Prefer one agent working through a sequence of dependent steps (chain mode) over several short, separate dispatches.\n\nEvery agent gets a contract: `goals` (exactly one, {goal, acceptance}) and `plan.steps` (1-12, each {text}). The step count is the task's difficulty: 1-4 easy, 5-8 medium, 9-12 hard. A task harder than every available worker model takes is refused with the highest difficulty available; split it into smaller tasks (chain or parallel) to fit. Put repeated verification (builds, tests, lint, diff --check, packaging) only in the last step; earlier steps only read and edit locally. Keep a small task's brief short: give the facts already confirmed, merge independent reads, one edit then one check. State the report shape in the brief: steps are the ledger, the report is the conclusion — exactly four sections (per-goal verdict: met or unmet with evidence, including the final verification's real exit code; files changed; deviations from the brief; open issues), never repeating details a step summary already records, at most 40 lines, no checklist. Small exemption: a 1-2 step task that ran without deviations may end its last `step_done` summary with a lone line `final`; that counts as the final report. Any deviation or an interruption still requires the full report. Size each step to finish within 30 minutes; on a `step_overdue` warning stop the agent, review its work, split the rest into smaller steps and redispatch.\n\nProvide EXACTLY ONE of three modes:\n- single: {task, goals, plan, agent?, role?, tools?, model?, description?} — one agent, returns its final answer.\n- parallel: {tasks: [{task, goals, plan, agent?, role?, tools?, model?, description?, cwd?}, ...]} — runs concurrently (max 8 tasks, 4 at a time); returns a section per task.\n- chain: {chain: [{task, goals, plan, agent?, role?, tools?, model?, description?, cwd?}, ...]} — runs sequentially; the literal `{previous}` in each task is replaced by the prior step's output (empty for the first step); stops at the first failed step.\n\n`background` works in every mode. In the background the call returns at once (single: the agent id; parallel: one id per task; chain: a chain id with its queued steps), and each agent's report arrives in the conversation when it finishes (a chain also ends with one [chain cN finished: ...] notice).","parameters":{"properties":{"agent":{"description":"optional: name of a predefined agent file; omit to use the built-in general-purpose agent.","type":"string"},"agent_scope":{"description":"Which agent directories to search. Default \"user\".","enum":["user","project","both"],"type":"string"},"background":{"description":"any mode: if true, return immediately (single: {id, state, archive_path}; parallel: one {id, name, state, archive_path} per task; chain: a chain id and its queued steps) and run the agents in the background; each report is injected into your context when that agent finishes, and a chain ends with a final chain notice. Default true in the interactive TUI, false otherwise; pass false to wait for the result. Never poll or sleep waiting for background agents.","type":"boolean"},"chain":{"description":"chain mode: run these agents in order. Use the literal `{previous}` in a task to inject the prior step's output.","items":{"properties":{"agent":{"description":"optional: name of a predefined agent file; omit to use the built-in general-purpose agent.","type":"string"},"cwd":{"description":"Optional working directory for this agent.","type":"string"},"description":{"description":"optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings.","type":"string"},"goals":{"description":"required: the agent's exactly one goal, with how its result is accepted. More than one goal: split into several tasks (chain or parallel).","items":{"properties":{"acceptance":{"description":"the checkable result that shows the goal is met.","maxLength":500,"type":"string"},"goal":{"description":"what this agent must achieve, one line.","maxLength":300,"type":"string"},"tag":{"description":"For new dispatches, give each goal a short task-kind tag such as `coding` or `docs`; reuse a listed known tag when one fits. The first goal's tag is the task's tag and steers routing toward models the user tagged for it. May be omitted for compatibility.","maxLength":40,"type":"string"}},"required":["goal","acceptance"],"type":"object"},"maxItems":1,"minItems":1,"type":"array"},"intent":{"description":"optional: what the user asked for. `quick_test`: the brief keeps only the test itself, the safety limits and the necessary output. Controls task scope only, never routing.","enum":["quick_test","find_examples","investigate","implement"],"type":"string"},"max_actions":{"description":"optional: most external actions (real sends, paid calls) the agent may take; it stops and reports when reached.","minimum":0,"type":"integer"},"model":{"description":"optional: model id; must be served by the active provider; defaults to yours.","type":"string"},"name":{"description":"optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one.","type":"string"},"plan":{"description":"required: the agent's steps (1-12), each ending in a checkable result. Fold investigation and code reading into the step they serve; do not list them as steps. The step count sets the task's difficulty (1-4 easy, 5-8 medium, 9-12 hard), and only worker models that take that difficulty run it. More than 12 steps: split into several tasks (chain or parallel). `estimated_calls`: {min?, max?}, optional: your estimate of the model requests the worker will need, shown as an estimate, never a quota.","properties":{"estimated_calls":{"description":"estimated model calls; at least one of min/max; omit entirely when unknown.","properties":{"max":{"description":"most model calls before the plan should be revisited.","minimum":1,"type":"integer"},"min":{"description":"fewest model calls you realistically expect.","minimum":1,"type":"integer"}},"type":"object"},"steps":{"description":"the steps, in order.","items":{"properties":{"goal":{"description":"optional: the goal this step serves; defaults to 1 (the agent's only goal).","maximum":1,"minimum":1,"type":"integer"},"text":{"description":"the step, one short line.","maxLength":200,"type":"string"}},"required":["text"],"type":"object"},"maxItems":12,"minItems":1,"type":"array"}},"required":["steps"],"type":"object"},"report":{"description":"optional: report detail. minimal: result, exit code and one key piece of evidence.","enum":["minimal","evidence","full"],"type":"string"},"role":{"description":"optional: role prompt for this agent (added to the general-purpose prompt, or replacing a named agent's prompt).","type":"string"},"side_effects":{"description":"optional: the largest external impact the task may have; default none. Only what the user explicitly asked for.","items":{"enum":["none","real_send","purchase","deploy"],"type":"string"},"type":"array"},"supersedes":{"description":"id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)","type":"string"},"task":{"description":"Task with optional {previous} placeholder for prior output.","type":"string"},"tools":{"description":"optional: exactly these tools (by name); `agent` is never allowed. `step_done` is automatic; do not list it.","items":{"type":"string"},"type":"array"}},"required":["task","goals","plan"],"type":"object"},"type":"array"},"cwd":{"description":"single mode: optional working directory for the agent process. Defaults to the current directory.","type":"string"},"description":{"description":"optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings.","type":"string"},"goals":{"description":"required: the agent's exactly one goal, with how its result is accepted. More than one goal: split into several tasks (chain or parallel).","items":{"properties":{"acceptance":{"description":"the checkable result that shows the goal is met.","maxLength":500,"type":"string"},"goal":{"description":"what this agent must achieve, one line.","maxLength":300,"type":"string"},"tag":{"description":"For new dispatches, give each goal a short task-kind tag such as `coding` or `docs`; reuse a listed known tag when one fits. The first goal's tag is the task's tag and steers routing toward models the user tagged for it. May be omitted for compatibility.","maxLength":40,"type":"string"}},"required":["goal","acceptance"],"type":"object"},"maxItems":1,"minItems":1,"type":"array"},"intent":{"description":"optional: what the user asked for. `quick_test`: the brief keeps only the test itself, the safety limits and the necessary output. Controls task scope only, never routing.","enum":["quick_test","find_examples","investigate","implement"],"type":"string"},"isolation":{"description":"optional: run the agent in its own git worktree/branch (opt-in). The task is not dispatched if Git or the worktree is unavailable; on finish an unchanged worktree is removed, a changed one is merged or (on conflict) kept with the branch for manual follow-up.","enum":["worktree"],"type":"string"},"max_actions":{"description":"optional: most external actions (real sends, paid calls) the agent may take; it stops and reports when reached.","minimum":0,"type":"integer"},"model":{"description":"optional: model id; must be served by the active provider; defaults to yours.","type":"string"},"name":{"description":"optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one.","type":"string"},"plan":{"description":"required: the agent's steps (1-12), each ending in a checkable result. Fold investigation and code reading into the step they serve; do not list them as steps. The step count sets the task's difficulty (1-4 easy, 5-8 medium, 9-12 hard), and only worker models that take that difficulty run it. More than 12 steps: split into several tasks (chain or parallel). `estimated_calls`: {min?, max?}, optional: your estimate of the model requests the worker will need, shown as an estimate, never a quota.","properties":{"estimated_calls":{"description":"estimated model calls; at least one of min/max; omit entirely when unknown.","properties":{"max":{"description":"most model calls before the plan should be revisited.","minimum":1,"type":"integer"},"min":{"description":"fewest model calls you realistically expect.","minimum":1,"type":"integer"}},"type":"object"},"steps":{"description":"the steps, in order.","items":{"properties":{"goal":{"description":"optional: the goal this step serves; defaults to 1 (the agent's only goal).","maximum":1,"minimum":1,"type":"integer"},"text":{"description":"the step, one short line.","maxLength":200,"type":"string"}},"required":["text"],"type":"object"},"maxItems":12,"minItems":1,"type":"array"}},"required":["steps"],"type":"object"},"report":{"description":"optional: report detail. minimal: result, exit code and one key piece of evidence.","enum":["minimal","evidence","full"],"type":"string"},"role":{"description":"optional: role prompt for this agent (added to the general-purpose prompt, or replacing a named agent's prompt).","type":"string"},"side_effects":{"description":"optional: the largest external impact the task may have; default none. Only what the user explicitly asked for.","items":{"enum":["none","real_send","purchase","deploy"],"type":"string"},"type":"array"},"supersedes":{"description":"id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)","type":"string"},"task":{"description":"single mode: the task to delegate. Be specific and self-contained: the agent shares none of your context.","type":"string"},"tasks":{"description":"parallel mode: run these agents concurrently (max 8; up to 4 at a time).","items":{"properties":{"agent":{"description":"optional: name of a predefined agent file; omit to use the built-in general-purpose agent.","type":"string"},"cwd":{"description":"Optional working directory for this agent.","type":"string"},"description":{"description":"optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings.","type":"string"},"goals":{"description":"required: the agent's exactly one goal, with how its result is accepted. More than one goal: split into several tasks (chain or parallel).","items":{"properties":{"acceptance":{"description":"the checkable result that shows the goal is met.","maxLength":500,"type":"string"},"goal":{"description":"what this agent must achieve, one line.","maxLength":300,"type":"string"},"tag":{"description":"For new dispatches, give each goal a short task-kind tag such as `coding` or `docs`; reuse a listed known tag when one fits. The first goal's tag is the task's tag and steers routing toward models the user tagged for it. May be omitted for compatibility.","maxLength":40,"type":"string"}},"required":["goal","acceptance"],"type":"object"},"maxItems":1,"minItems":1,"type":"array"},"intent":{"description":"optional: what the user asked for. `quick_test`: the brief keeps only the test itself, the safety limits and the necessary output. Controls task scope only, never routing.","enum":["quick_test","find_examples","investigate","implement"],"type":"string"},"isolation":{"description":"optional: run this task in its own git worktree/branch; merged into the main tree through a serialized queue when it finishes. The task is not dispatched if isolation is unavailable.","enum":["worktree"],"type":"string"},"max_actions":{"description":"optional: most external actions (real sends, paid calls) the agent may take; it stops and reports when reached.","minimum":0,"type":"integer"},"model":{"description":"optional: model id; must be served by the active provider; defaults to yours.","type":"string"},"name":{"description":"optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one.","type":"string"},"plan":{"description":"required: the agent's steps (1-12), each ending in a checkable result. Fold investigation and code reading into the step they serve; do not list them as steps. The step count sets the task's difficulty (1-4 easy, 5-8 medium, 9-12 hard), and only worker models that take that difficulty run it. More than 12 steps: split into several tasks (chain or parallel). `estimated_calls`: {min?, max?}, optional: your estimate of the model requests the worker will need, shown as an estimate, never a quota.","properties":{"estimated_calls":{"description":"estimated model calls; at least one of min/max; omit entirely when unknown.","properties":{"max":{"description":"most model calls before the plan should be revisited.","minimum":1,"type":"integer"},"min":{"description":"fewest model calls you realistically expect.","minimum":1,"type":"integer"}},"type":"object"},"steps":{"description":"the steps, in order.","items":{"properties":{"goal":{"description":"optional: the goal this step serves; defaults to 1 (the agent's only goal).","maximum":1,"minimum":1,"type":"integer"},"text":{"description":"the step, one short line.","maxLength":200,"type":"string"}},"required":["text"],"type":"object"},"maxItems":12,"minItems":1,"type":"array"}},"required":["steps"],"type":"object"},"report":{"description":"optional: report detail. minimal: result, exit code and one key piece of evidence.","enum":["minimal","evidence","full"],"type":"string"},"role":{"description":"optional: role prompt for this agent (added to the general-purpose prompt, or replacing a named agent's prompt).","type":"string"},"scope":{"description":"optional: path globs this task will write (e.g. [\"src/net/**\"]). Advisory: told to the agent, and overlapping scopes across the batch produce a warning.","items":{"type":"string"},"type":"array"},"side_effects":{"description":"optional: the largest external impact the task may have; default none. Only what the user explicitly asked for.","items":{"enum":["none","real_send","purchase","deploy"],"type":"string"},"type":"array"},"supersedes":{"description":"id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)","type":"string"},"task":{"description":"Task to delegate to the agent.","type":"string"},"tools":{"description":"optional: exactly these tools (by name); `agent` is never allowed. `step_done` is automatic; do not list it.","items":{"type":"string"},"type":"array"}},"required":["task","goals","plan"],"type":"object"},"type":"array"},"tools":{"description":"optional: exactly these tools (by name); `agent` is never allowed. `step_done` is automatic; do not list it.","items":{"type":"string"},"type":"array"}},"type":"object"}},{"name":"apply_patch","description":"Apply a coordinated patch to one or more files in one call: per file `add` (new content), `update` ({oldText,newText} hunks, exact match, must be unambiguous), or `delete: true`; optional per-file `expectedVersion` from read metadata; optional `dryRun: true` to preview without writing. Every hunk is validated against the current bytes BEFORE anything is written — any failure means no file changes. Not atomic across files: a failure mid-commit rolls back earlier files best-effort and reports any residual files explicitly. Prefer `edit` for one file, this for coordinated multi-file changes.","parameters":{"properties":{"dryRun":{"description":"Preview only: report what would change and write nothing.","type":"boolean"},"files":{"description":"One entry per file, patch order. Each: {path, add: \"content\"} | {path, update: [{oldText, newText}, ...]} | {path, delete: true}; optional per-entry expectedVersion.","items":{"properties":{"add":{"description":"Full new-file content (file must not exist).","type":"string"},"delete":{"description":"true to delete the file.","type":"boolean"},"expectedVersion":{"description":"The `version` from read metadata; if the file no longer matches, the patch is refused with nothing written.","type":"string"},"path":{"type":"string"},"update":{"description":"Hunks: exact oldText found exactly once, replaced by newText.","items":{"properties":{"newText":{"type":"string"},"oldText":{"type":"string"}},"required":["oldText","newText"],"type":"object"},"type":"array"}},"required":["path"],"type":"object"},"maxItems":64,"minItems":1,"type":"array"}},"required":["files"],"type":"object"}},{"name":"bash","description":"Run a shell command via `bash -c`. Returns combined stdout+stderr. Output is truncated at 30 KB / 2000 lines; overflow is saved to a temp file.","parameters":{"properties":{"command":{"description":"Shell command to execute.","type":"string"},"timeout_secs":{"description":"Optional timeout in seconds, integer 1-3600. Default 120. On timeout the command and, on Unix, its process group are killed and partial output is returned with an error.","maximum":3600,"minimum":1,"type":"integer"}},"required":["command"],"type":"object"}},{"name":"edit","description":"Replace exact text in a file. Errors if oldText is not found or appears more than once.","parameters":{"properties":{"expectedVersion":{"description":"Optional: the `version` value from read metadata. If given and the file no longer matches, nothing is written and you are told to re-read.","type":"string"},"newText":{"description":"Replacement text.","type":"string"},"oldText":{"description":"Exact text to replace.","type":"string"},"path":{"type":"string"}},"required":["path","oldText","newText"],"type":"object"}},{"name":"find","description":"Recursively find files/dirs whose relative path (from `path`) matches a regex. Read-only; skips .git/node_modules/target and dotfiles by default.","parameters":{"properties":{"all":{"description":"Include dotfiles/dotdirs and ignored dirs.","type":"boolean"},"path":{"description":"Base directory (absolute or relative to cwd). Defaults to cwd.","type":"string"},"pattern":{"description":"Regex applied to each relative path (e.g. `\\.rs$` for Rust files).","type":"string"}},"required":["pattern"],"type":"object"}},{"name":"grep","description":"Recursively search file contents for a regex. Read-only; skips binary files, .git/node_modules/target, and files > 5 MB. Output format: path:line:content.","parameters":{"properties":{"all":{"description":"Include dotfiles/dotdirs and ignored dirs.","type":"boolean"},"case_insensitive":{"description":"Case-insensitive match.","type":"boolean"},"path":{"description":"Base directory or single file (absolute or relative to cwd). Defaults to cwd.","type":"string"},"pattern":{"description":"Regex to match against each line.","type":"string"}},"required":["pattern"],"type":"object"}},{"name":"job_cancel","description":"Stop a job: SIGTERM to its process group, 3 s grace, then SIGKILL. Children in the group die with it; a `setsid`/double-fork descendant is not reached. Returns the state afterwards.","parameters":{"properties":{"job":{"description":"Job id from job_start (the full id, or its short j-1234 form).","type":"string"}},"required":["job"],"type":"object"}},{"name":"job_list","description":"List this agent's jobs with state, elapsed time, quiet time, output bytes and outcome (read-only).","parameters":{"properties":{},"required":[],"type":"object"}},{"name":"job_output","description":"Read a job's output from a byte cursor (read-only): bytes after `cursor`, `next_cursor`, lost/finished flags. Pass `next_cursor` back to follow a running job. At most 30 KB per call, never splitting a character.","parameters":{"properties":{"cursor":{"description":"Byte offset to read from. Default 0; use the previous next_cursor to continue.","minimum":0,"type":"integer"},"job":{"description":"Job id from job_start (the full id, or its short j-1234 form).","type":"string"},"max_bytes":{"description":"Maximum bytes to return, at most 30000. Default 30000.","maximum":30000,"minimum":1,"type":"integer"}},"required":["job"],"type":"object"}},{"name":"job_start","description":"Start a shell command in the background; returns its job id at once. Read it with job_output, wait with job_wait — never poll with `sleep` and `tail`. If ending your turn ends your process (a worker or -p), wait before you finish. Success is only the exit code. When it ends (success, failure, timeout or cancel) you get one notice with on_done and the end of its output. For a timer or a later check, start `sleep 600` or `sleep 600 && <check>` with on_done; a delay over the default 3600 s timeout needs timeout_secs. At most 4 per agent, 16 per session; never queued.","parameters":{"properties":{"command":{"description":"Shell command to run in the background.","type":"string"},"on_done":{"description":"Optional: what you should do when the job ends, at most 4000 characters. Repeated to you in the completion notice.","maxLength":4000,"type":"string"},"timeout_secs":{"description":"Optional job timeout in seconds, integer 1-86400. Default 3600. On timeout the process group is killed and the job ends timed_out.","maximum":86400,"minimum":1,"type":"integer"}},"required":["command"],"type":"object"}},{"name":"job_wait","description":"Wait for a job to finish (bounded by max_wait_ms), then return its state, exit code, outcome and output size; read the output with job_output. If the wait itself times out the job keeps running and its current state is returned — this replaces `sleep` loops.","parameters":{"properties":{"job":{"description":"Job id from job_start (the full id, or its short j-1234 form).","type":"string"},"max_wait_ms":{"description":"Longest wait in milliseconds, at most 600000. Default 300000.","maximum":600000,"minimum":0,"type":"integer"}},"required":["job"],"type":"object"}},{"name":"list_agents","description":"List every agent tracked in this run: id, description, state, elapsed time, turns, tokens and its report path.","parameters":{"properties":{},"type":"object"}},{"name":"ls","description":"List directory contents. Read-only; must be within cwd. Sorted (dirs first). Hidden entries excluded unless all=true.","parameters":{"properties":{"all":{"description":"Include entries starting with '.'","type":"boolean"},"path":{"description":"Directory path (absolute or relative to cwd). Defaults to cwd.","type":"string"}},"type":"object"}},{"name":"read","description":"Read a file from disk. Text files return their content; PNG / JPEG / GIF / WebP images return a multimodal block for vision-capable models. Text output is capped at 2000 lines or 50KB (whichever is hit first); use offset/limit to page through larger files.","parameters":{"properties":{"limit":{"description":"Optional max number of lines to return (text files only; ignored for images).","type":"integer"},"offset":{"description":"Optional 0-based line offset (text files only; ignored for images).","type":"integer"},"path":{"description":"Absolute path or path relative to cwd.","type":"string"}},"required":["path"],"type":"object"}},{"name":"send_message","description":"Send a message to an agent. If it is still running, the message is appended to its brief and picked up at its next turn boundary. If it already finished, it is continued under the same id with the message as its next task.","parameters":{"properties":{"id":{"description":"agent id (e.g. \"a1\").","type":"string"},"message":{"description":"the message/instruction to deliver.","type":"string"}},"required":["id","message"],"type":"object"}},{"name":"stop_agent","description":"Stop a running agent by id, ending it `stopped` with a partial report. Stopping a chain step (or the chain id, e.g. \"c1\") stops the whole chain: later steps never start. Pass id \"all\" to stop every live agent.","parameters":{"properties":{"id":{"description":"agent id (e.g. \"a1\"), chain id (e.g. \"c1\"), or \"all\".","type":"string"}},"required":["id"],"type":"object"}},{"name":"write","description":"Write content to a file, overwriting if it exists. Creates parent directories as needed.","parameters":{"properties":{"content":{"description":"Content to write to the file.","type":"string"},"path":{"description":"Absolute path or path relative to cwd.","type":"string"}},"required":["path","content"],"type":"object"}}]"#;

#[test]
fn step_done_is_worker_only_and_automatic_with_read_only_allowlist() {
    let mut ordinary = ToolRegistry::standard();
    let mut control = ToolRegistry::standard_with_control();
    let orchestrator = ToolRegistry::orchestrator();
    let dir = tempfile::tempdir().unwrap();
    assert!(!ordinary.register_step_done(Some(&dir.path().join("brief.md"))));
    assert!(!control.register_step_done(None));
    for r in [&ordinary, &control, &orchestrator] {
        assert!(r.get("step_done").is_none());
    }
    assert!(ToolRegistry::standard_with_allowlist(&["step_done".into()]).is_err());
    let brief = step_done::tests::fixture(dir.path());
    let mut restricted = ToolRegistry::standard_with_allowlist(&["read".into()]).unwrap();
    restricted.set_plugin_allowlist(&[]);
    assert!(restricted.register_step_done(Some(&brief)));
    assert_eq!(restricted.names(), ["read", "step_done"]);
    let tool = restricted.get("step_done").unwrap();
    assert!(ordinary.register_external(tool.clone()).is_err());
    assert_eq!(
        tool.spec().parameters,
        serde_json::json!({
            "type": "object", "additionalProperties": false, "required": ["step", "summary"],
            "properties": {
                "step": {"type": "integer", "minimum": 1, "maximum": 12},
                "summary": {"type": "string", "minLength": 1, "maxLength": 2000},
                "files": {"type": "array", "maxItems": 12, "items": {"type": "string", "minLength": 1, "maxLength": 500}},
                "checks": {"type": "array", "maxItems": 12, "items": {"type": "string", "minLength": 1, "maxLength": 500}}
            }
        })
    );
}

#[test]
fn standard_with_control_specs_byte_identical_to_baseline() {
    let r = ToolRegistry::standard_with_control();
    let mut specs = r.all_specs();
    // The memory tools are a deliberate, reviewed addition
    // (docs/memory-design.md) asserted in `memory::tests`; the rest
    // of the surface must stay byte-identical.
    specs.retain(|s| {
        !matches!(
            s.name.as_str(),
            "memory_search"
                | "remember"
                | "forget"
                | "pause_agent"
                | "resume_agent"
                | "agent_transfer"
                | "session_recall"
        )
    });
    specs.sort_by(|a, b| a.name.cmp(&b.name));
    let actual = serde_json::to_string(&specs).unwrap();
    assert_eq!(actual, BASELINE_STANDARD_WITH_CONTROL_SPECS);
}

/// ORC-02/ORC-04: the hybrid orchestrator has the four dispatch
/// tools plus read-only scouting tools, `bash` and the memory tools;
/// `write`, `edit` and `apply_patch` must stay absent (§5: the
/// orchestrator registry never gains a file-mutation tool).
#[test]
fn orchestrator_registry_is_dispatch_plus_scouting_tools() {
    let r = ToolRegistry::orchestrator();
    assert_eq!(
        r.names(),
        vec![
            "agent",
            "agent_transfer",
            "bash",
            "find",
            "forget",
            "grep",
            "job_cancel",
            "job_list",
            "job_output",
            "job_start",
            "job_wait",
            "list_agents",
            "ls",
            "memory_search",
            "pause_agent",
            "read",
            "remember",
            "resume_agent",
            "send_message",
            "session_recall",
            "stop_agent",
        ]
    );
    for t in ["write", "edit", "apply_patch"] {
        assert!(r.get(t).is_none(), "orchestrator must not have `{t}`");
    }
    assert_eq!(r.all_specs().len(), 21);
}

/// No registry offers `review_agent` (the retired background task
/// rater), and the orchestrator prompt has no review step.
#[test]
fn no_registry_offers_review_agent() {
    for (what, r) in [
        ("standard", ToolRegistry::standard()),
        (
            "standard_with_control",
            ToolRegistry::standard_with_control(),
        ),
        ("orchestrator", ToolRegistry::orchestrator()),
    ] {
        assert!(r.get("review_agent").is_none(), "{what}");
        let prompt = crate::agent::system_prompt::build_orchestrator(
            std::path::Path::new("/tmp"),
            &r.names(),
        );
        assert!(!prompt.contains("review_agent"), "{what}: no review step");
    }
}

/// `ask_user` needs a person to answer, so no generic registry has
/// it: not the standard sets children and print mode use, not the
/// closed orchestrator list, and a `--tools`/child allowlist cannot
/// name it. Only the TUI adds it (`add_ask_user`).
#[test]
fn ask_user_is_in_no_generic_registry() {
    for (what, r) in [
        ("standard", ToolRegistry::standard()),
        (
            "standard_with_control",
            ToolRegistry::standard_with_control(),
        ),
        ("orchestrator", ToolRegistry::orchestrator()),
    ] {
        assert!(r.get("ask_user").is_none(), "{what} must not have ask_user");
    }
    assert!(ToolRegistry::standard_with_allowlist(&["ask_user".to_string()]).is_err());
    let (b, _, u) = split_tool_allowlist(&["ask_user".to_string()], &[]);
    assert!(b.is_empty());
    assert_eq!(u, vec!["ask_user"]);
    let (tool, _rx) = ask_user::channel();
    let mut r = ToolRegistry::orchestrator();
    r.add_ask_user(tool);
    assert!(r.get("ask_user").is_some());
}

#[tokio::test]
async fn tool_execute_returns_content() {
    let tool = EchoTool;
    let ctx = ToolContext {
        cwd: PathBuf::from("/tmp"),
    };
    let out = tool.execute(json!({"text":"hi"}), &ctx).await.unwrap();
    assert_eq!(out.content, "hi");
    assert!(!out.is_error);
}
