use super::*;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[test]
fn mcp_names_are_split_off_without_disturbing_the_rest() {
    let (mcp, rest) = split_mcp_names(&s(&[
        "read",
        "MCP__Demo__Echo",
        "my_plugin",
        "mcp__demo__echo",
        " mcp__a__b ",
    ]));
    assert_eq!(mcp, s(&["mcp__demo__echo", "mcp__a__b"]));
    assert_eq!(rest, s(&["read", "my_plugin"]));
    let (mcp, rest) = split_mcp_names(&s(&["bash"]));
    assert!(mcp.is_empty());
    assert_eq!(rest, s(&["bash"]));
}

/// What `print.rs` does with the two halves: the built-in/plugin
/// routing sees no MCP name (so none becomes an "unknown tool"), and
/// a list of only MCP names leaves no built-in behind.
#[test]
fn the_builtin_and_plugin_routing_never_sees_an_mcp_name() {
    let (mcp, rest) = split_mcp_names(&s(&["read", "mcp__a__b", "my_plugin"]));
    let (builtin, plugin, unknown) = crate::tool::split_tool_allowlist(&rest, &[]);
    assert_eq!(mcp, s(&["mcp__a__b"]));
    assert_eq!(builtin, s(&["read"]));
    assert!(plugin.is_empty());
    assert_eq!(
        unknown,
        s(&["my_plugin"]),
        "an unloaded plugin is still unknown"
    );

    let (mcp, rest) = split_mcp_names(&s(&["mcp__a__b"]));
    let (builtin, plugin, unknown) = crate::tool::split_tool_allowlist(&rest, &[]);
    assert_eq!(mcp.len(), 1);
    assert!(builtin.is_empty() && plugin.is_empty() && unknown.is_empty());
}

#[tokio::test]
async fn an_unreachable_parent_gives_tools_that_answer_in_band() {
    let link = Link::Down("no channel".to_string());
    let tools = build(&s(&["mcp__demo__echo"]), &link);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].spec().name, "mcp__demo__echo");
    let out = tools[0]
        .execute(
            json!({}),
            &ToolContext {
                cwd: std::env::temp_dir(),
            },
        )
        .await
        .expect("never an Err");
    assert!(out.is_error);
    assert!(out.content.contains("no channel"), "{}", out.content);
    assert!(matches!(tools[0].source(), ToolSource::Mcp { ref server, .. } if server == "demo"));
}

/// Real parent, real server, real socket: what a child's registry
/// does when the channel is up.
#[cfg(unix)]
mod live {
    use super::*;
    use crate::mcp::config::ServerConfig;
    use crate::mcp::ipc::IpcServer;
    use crate::mcp::manager::{testing::fake_server, ManagerOptions, McpManager};
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Parent {
        manager: McpManager,
        server: Arc<IpcServer>,
        dir: std::path::PathBuf,
    }

    impl Parent {
        async fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            // Short and unique: the directory is part of a `sun_path`.
            let dir = std::env::temp_dir().join(format!(
                "npx-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let cfg: ServerConfig = fake_server("fake", "", &["echo", "other"]);
            let manager = McpManager::connect(vec![cfg], ManagerOptions::default()).await;
            assert_eq!(manager.tool_count(), 2, "{:?}", manager.status());
            let server = IpcServer::start_in(&dir, &manager).expect("start");
            Self {
                manager,
                server,
                dir,
            }
        }

        /// The child's side of the handshake, as `register_proxies`
        /// does it but without the environment.
        async fn link(&self, agent: &str) -> Link {
            let client = IpcClient::connect(self.server.socket_path(), agent)
                .await
                .expect("connect");
            let granted = client.list_tools().await.expect("list");
            Link::Up {
                client: Arc::new(client),
                granted,
            }
        }

        async fn finish(self) {
            self.server.shutdown();
            self.manager.shutdown().await;
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn ctx() -> ToolContext {
        ToolContext {
            cwd: std::env::temp_dir(),
        }
    }

    /// The child with only MCP tools: no built-in anywhere, and the
    /// tool still works end to end. This is the registry `print.rs`
    /// builds for `--tools mcp__fake__echo`.
    #[tokio::test]
    async fn a_child_with_only_mcp_tools_gets_a_working_registry() {
        let p = Parent::new().await;
        p.server.grant("a1", ["mcp__fake__echo"]);
        let names = s(&["mcp__fake__echo"]);

        let mut registry = ToolRegistry::new();
        registry.set_plugin_allowlist(&names);
        register_with(&mut registry, &names, &p.link("a1").await);

        assert_eq!(
            registry.names(),
            names,
            "exactly the requested tools, nothing else"
        );
        let tool = registry.get("mcp__fake__echo").unwrap();
        let out = tool.execute(json!({"text": "hi"}), &ctx()).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "called echo");
        p.finish().await;
    }

    /// The parent, not this module, is what refuses. The child asks
    /// for two tools; only one was granted.
    #[tokio::test]
    async fn a_tool_the_parent_did_not_grant_is_refused_by_the_parent() {
        let p = Parent::new().await;
        p.server.grant("a1", ["mcp__fake__echo"]);
        let names = s(&["mcp__fake__echo", "mcp__fake__other"]);

        let mut registry = ToolRegistry::new();
        registry.set_plugin_allowlist(&names);
        register_with(&mut registry, &names, &p.link("a1").await);

        let granted = registry.get("mcp__fake__echo").unwrap();
        assert!(!granted.execute(json!({}), &ctx()).await.unwrap().is_error);

        let refused = registry.get("mcp__fake__other").unwrap();
        let out = refused
            .execute(json!({}), &ctx())
            .await
            .expect("in-band, never an Err");
        assert!(out.is_error);
        assert!(out.content.contains("was not granted"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["mcp_error"], "denied");
        p.finish().await;
    }

    #[tokio::test]
    async fn a_non_object_argument_is_refused_in_band() {
        let p = Parent::new().await;
        p.server.grant("a1", ["mcp__fake__echo"]);
        let names = s(&["mcp__fake__echo"]);
        let tool = build(&names, &p.link("a1").await).remove(0);
        let out = tool.execute(json!([1]), &ctx()).await.unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("an array"), "{}", out.content);
        p.finish().await;
    }

    /// A parent that goes away mid-run costs one tool call, not the
    /// turn.
    #[tokio::test]
    async fn a_vanished_parent_is_an_in_band_error() {
        let p = Parent::new().await;
        p.server.grant("a1", ["mcp__fake__echo"]);
        let names = s(&["mcp__fake__echo"]);
        let mut registry = ToolRegistry::new();
        registry.set_plugin_allowlist(&names);
        register_with(&mut registry, &names, &p.link("a1").await);

        p.server.shutdown();
        let tool = registry.get("mcp__fake__echo").unwrap();
        let out = tool
            .execute(json!({}), &ctx())
            .await
            .expect("in-band, never an Err");
        assert!(out.is_error, "{}", out.content);
        p.finish().await;
    }
}
