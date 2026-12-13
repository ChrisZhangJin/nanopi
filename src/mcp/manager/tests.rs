use super::*;
use std::collections::BTreeMap;

#[test]
fn a_child_agent_never_connects_whatever_the_config_says() {
    assert!(skip_reason(SessionKind::ChildAgent, &[]).is_some());
    assert!(skip_reason(SessionKind::Print, &[]).is_none());
    assert!(skip_reason(SessionKind::Tui, &[]).is_none());
}

#[test]
fn a_tools_allowlist_excludes_mcp_in_every_session_kind() {
    let allow = vec!["read".to_string(), "grep".to_string()];
    assert!(skip_reason(SessionKind::Print, &allow).is_some());
    assert!(skip_reason(SessionKind::Tui, &allow).is_some());
}

#[test]
fn the_endpoint_never_contains_env_and_masks_credentials_in_arguments() {
    let cfg = ServerConfig::stdio(
        "db",
        "npx",
        vec![
            "-y".into(),
            "@scope/server-postgres".into(),
            "postgresql://admin:hunter2@db.internal:5432/app".into(),
            "-e".into(),
            "GITHUB_TOKEN=ghp_abc123".into(),
            "--root=/srv".into(),
        ],
        BTreeMap::from([("API_KEY".to_string(), "sk-live-xyz".to_string())]),
    );
    let e = endpoint_of(&cfg);
    assert!(!e.contains("hunter2"), "{e}");
    assert!(!e.contains("ghp_abc123"), "{e}");
    assert!(!e.contains("sk-live-xyz"), "{e}");
    assert!(
        e.contains("db.internal:5432/app"),
        "host survives so the line stays useful: {e}"
    );
    assert!(e.contains("--root=/srv"), "{e}");
    assert!(e.starts_with("npx -y @scope/server-postgres"), "{e}");
}

#[test]
fn an_http_endpoint_is_the_masked_url_and_never_a_header() {
    let cfg = ServerConfig::http(
        "gw",
        "https://admin:hunter2@mcp.example.com/mcp?api_key=abc123",
        BTreeMap::from([("Authorization".to_string(), "Bearer s3cret".to_string())]),
    );
    let e = endpoint_of(&cfg);
    for secret in ["hunter2", "abc123", "s3cret", "Authorization"] {
        assert!(!e.contains(secret), "{secret} leaked: {e}");
    }
    assert_eq!(e, "https://***@mcp.example.com/mcp?***");
}

/// The raw template is what `/tools` and `/mcp` show: a `${VAR}` is
/// never replaced by what it expands to, and a header never appears.
#[test]
fn an_http_endpoint_shows_the_template_and_masks_what_it_cannot_judge() {
    let cfg = ServerConfig::http(
        "gw",
        "https://${GW_HOST}/${GW_PATH}/mcp?access_token=${GW_TOKEN}&x=1",
        BTreeMap::from([(
            "Authorization".to_string(),
            "Bearer ${GW_TOKEN}".to_string(),
        )]),
    );
    let e = endpoint_of(&cfg);
    assert_eq!(e, "https://${GW_HOST}/${GW_PATH}/mcp?***");
    for leaked in ["GW_TOKEN", "Authorization", "Bearer", "access_token"] {
        assert!(!e.contains(leaked), "{leaked} leaked: {e}");
    }
}

/// One rule for URLs wherever they appear: the same helper masks an
/// HTTP server's `url` and a URL passed as a stdio argument.
#[test]
fn a_url_argument_and_an_http_url_are_masked_the_same_way() {
    let url = "https://u:hunter2@h.example/mcp?token=abc123";
    let http = endpoint_of(&ServerConfig::http("a", url, BTreeMap::new()));
    let stdio = endpoint_of(&ServerConfig::stdio(
        "b",
        "run",
        vec![url.into()],
        BTreeMap::new(),
    ));
    assert_eq!(http, "https://***@h.example/mcp?***");
    assert_eq!(stdio, format!("run {http}"));
    for e in [&http, &stdio] {
        assert!(!e.contains("hunter2") && !e.contains("abc123"), "{e}");
    }
}

#[test]
fn skipped_entries_are_rows_after_the_live_ones_and_carry_their_reason() {
    let skipped = vec![
        SkippedServer {
            name: "gw".into(),
            reason: "server \"gw\": unset ${NOPE}\nsecond line".into(),
        },
        SkippedServer {
            name: "ws".into(),
            reason: "server \"ws\": WebSocket is not supported".into(),
        },
    ];
    let m = McpManager::empty().with_config_problems(skipped, vec!["note (/p)".into()]);
    assert!(m.is_empty(), "skipped entries hold no connection");
    let st = m.status();
    assert_eq!(st.len(), 2);
    assert_eq!(st[0].name, "gw");
    assert_eq!(st[0].state, ServerState::Skipped);
    assert!(!st[0].connected && st[0].transport.is_none() && st[0].endpoint.is_empty());
    assert_eq!(
        st[0].reason_full.as_deref(),
        Some("server \"gw\": unset ${NOPE}")
    );
    assert_eq!(m.config_notes(), ["note (/p)"]);
    assert!(m.disabled_reason().is_none());
}

#[test]
fn a_session_that_may_not_connect_remembers_why() {
    let m = McpManager::disabled(skip_reason(SessionKind::Tui, &["read".into()]).unwrap());
    assert!(m.disabled_reason().unwrap().contains("--tools"));
    assert!(m.status().is_empty());
    assert!(McpManager::empty().disabled_reason().is_none());
}

#[test]
fn an_empty_manager_registers_nothing_and_shuts_down_instantly() {
    let m = McpManager::empty();
    let mut r = ToolRegistry::standard();
    let before = r.names();
    assert!(m.register_into(&mut r).is_empty());
    assert_eq!(r.names(), before);
    assert!(m.status().is_empty());
    assert!(m.is_empty());
}

#[cfg(unix)]
mod live {
    use super::*;
    use crate::mcp::manager::testing::fake_server as cfg;
    use crate::tool::ToolSource;
    use std::time::Instant as StdInstant;

    fn quick(ms: u64) -> ManagerOptions {
        ManagerOptions {
            startup_deadline: Duration::from_millis(ms),
        }
    }

    fn tmp_file(tag: &str) -> crate::ScratchPath {
        crate::ScratchPath::file(&format!("nanopi-mgr-{tag}-"), "pid")
    }

    /// Alive means a process that is not a zombie: a killed
    /// grandchild is reparented to whatever init the container has,
    /// which may never reap it.
    fn alive(pid: u32) -> bool {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        let stat = String::from_utf8_lossy(&out.stdout);
        let stat = stat.trim();
        !stat.is_empty() && !stat.starts_with('Z')
    }

    fn read_pid(path: &std::path::Path) -> u32 {
        std::fs::read_to_string(path)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid")
    }

    #[tokio::test]
    async fn tools_are_registered_under_their_server_with_an_mcp_source() {
        let m = McpManager::connect(
            vec![
                cfg("alpha", "", &["one", "two"]),
                cfg("beta", "", &["three"]),
            ],
            ManagerOptions::default(),
        )
        .await;
        let mut r = ToolRegistry::standard();
        assert!(m.register_into(&mut r).is_empty());
        for name in ["mcp__alpha__one", "mcp__alpha__two", "mcp__beta__three"] {
            assert!(r.get(name).is_some(), "{name} missing: {:?}", r.names());
        }
        let sources: Vec<_> = r
            .entries()
            .into_iter()
            .filter_map(|(_, s)| match s {
                ToolSource::Mcp { server, .. } => Some(server),
                _ => None,
            })
            .collect();
        assert_eq!(sources.len(), 3);
        let st = m.status();
        assert_eq!(st.len(), 2);
        assert!(st[0].connected && st[0].tool_count == 2 && st[0].reason.is_none());
        assert!(st[1].connected && st[1].tool_count == 1);
        m.shutdown().await;
    }

    /// The `/new` regression, at the unit that fixes it: a second,
    /// freshly built registry gets the same tools without a second
    /// connection.
    #[tokio::test]
    async fn every_rebuilt_registry_gets_the_tools_from_the_one_connection() {
        let m =
            McpManager::connect(vec![cfg("alpha", "", &["one"])], ManagerOptions::default()).await;
        let pids = m.pids();
        for _ in 0..3 {
            let mut r = ToolRegistry::standard_with_control();
            m.register_into(&mut r);
            assert!(r.get("mcp__alpha__one").is_some());
        }
        assert_eq!(m.pids(), pids, "rebuilding must not respawn anything");
        m.shutdown().await;
    }

    #[tokio::test]
    async fn servers_connect_concurrently_not_one_after_another() {
        let slow = |n: &str| cfg(n, "sleep 1", &["t"]);
        let start = StdInstant::now();
        let m = McpManager::connect(
            vec![slow("a"), slow("b"), slow("c"), slow("d")],
            ManagerOptions::default(),
        )
        .await;
        let took = start.elapsed();
        assert!(m.status().iter().all(|s| s.connected), "{:?}", m.status());
        // Four 1s starts in series would be >= 4s.
        assert!(
            took < Duration::from_millis(3000),
            "serial startup: {took:?}"
        );
        m.shutdown().await;
    }

    /// The acceptance case: a hung server delays startup by the
    /// deadline and no more, costs the others nothing, yields one
    /// first-line notice, and is not left running.
    #[tokio::test]
    async fn a_hung_server_costs_the_deadline_once_and_is_reaped() {
        let pidfile = tmp_file("hung");
        let hung = ServerConfig::stdio(
            "hung",
            "sh",
            vec![
                "-c".into(),
                format!("echo $$ > {}; exec sleep 60", pidfile.display()),
            ],
            BTreeMap::new(),
        );
        let start = StdInstant::now();
        let m = McpManager::connect(vec![hung, cfg("good", "", &["t"])], quick(800)).await;
        let took = start.elapsed();
        assert!(took < Duration::from_secs(4), "{took:?}");

        let st = m.status();
        assert!(!st[0].connected && st[1].connected, "{st:?}");
        assert_eq!(
            st[1].tool_count, 1,
            "the fast server must survive the slow one"
        );
        assert_eq!(m.notices().len(), 1, "{:?}", m.notices());
        assert!(m.notices()[0].contains("hung"), "{:?}", m.notices());
        assert!(!m.notices()[0].contains('\n'));

        // Wait on the signal, not a sleep: the process was killed
        // when its connect future was dropped.
        let pid = read_pid(&pidfile);
        let until = StdInstant::now() + Duration::from_secs(10);
        while alive(pid) {
            assert!(
                StdInstant::now() < until,
                "timed-out server {pid} is still running"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        m.shutdown().await;
    }

    /// A failing server's ~12 KB stderr must reach nobody: the
    /// status row and the notice carry its first line only.
    #[tokio::test]
    async fn a_failed_server_reports_one_clean_first_line() {
        let script = r#"
                printf '\033[31mnpm ERR! 404 Not Found - GET https://registry/nope\033[0m\n' >&2
                i=0; while [ $i -lt 300 ]; do echo "    at stack frame $i (some/very/long/path/to/a/module.js:1:1)" >&2; i=$((i+1)); done
                exit 1
            "#;
        let dead = ServerConfig::stdio(
            "dead",
            "sh",
            vec!["-c".into(), script.into()],
            BTreeMap::new(),
        );
        let m = McpManager::connect(vec![dead], ManagerOptions::default()).await;
        let st = &m.status()[0];
        assert!(!st.connected);
        let reason = st.reason.as_deref().expect("reason");
        assert!(
            !reason.contains('\n') && !reason.contains('\x1b'),
            "{reason:?}"
        );
        assert!(
            reason.chars().count() <= DETAIL_CHARS + 1,
            "{} chars",
            reason.chars().count()
        );
        assert_eq!(m.notices().len(), 1);
        assert!(
            !m.notices()[0].contains("stack frame"),
            "{}",
            m.notices()[0]
        );
        assert!(!m.notices()[0].contains('\x1b'));
        m.shutdown().await;
    }

    /// `/mcp` shows the whole first line (up to its own, larger cap)
    /// where the status row and the startup notice show 160
    /// characters: the reason is the thing the user came to read.
    #[tokio::test]
    async fn status_keeps_the_full_first_line_beside_the_capped_one() {
        let long = format!("/definitely/not/installed/{}", "x".repeat(300));
        let ghost = ServerConfig::stdio("ghost", long.clone(), Vec::new(), BTreeMap::new());
        let m = McpManager::connect(vec![ghost], ManagerOptions::default()).await;
        let st = &m.status()[0];
        assert_eq!(st.state, ServerState::Failed);
        let short = st.reason.as_deref().unwrap();
        let full = st.reason_full.as_deref().unwrap();
        assert!(short.chars().count() <= DETAIL_CHARS + 1, "{short}");
        assert!(
            full.contains(&long),
            "the whole first line, not the cap: {full}"
        );
        assert!(!full.contains('\n'));
        assert!(full.chars().count() <= REASON_FULL_CHARS + 1);
        m.shutdown().await;
    }

    #[tokio::test]
    async fn status_lists_registered_tool_names_transport_and_state() {
        let m = McpManager::connect(
            vec![cfg("alpha", "", &["one", "two"]), cfg("beta", "", &[])],
            ManagerOptions::default(),
        )
        .await;
        let st = m.status();
        assert_eq!(st[0].state, ServerState::Connected);
        assert_eq!(st[0].transport, Some(TransportKind::Stdio));
        assert_eq!(st[0].tool_names, ["mcp__alpha__one", "mcp__alpha__two"]);
        assert_eq!(st[1].tool_count, 0);
        assert!(st[1].tool_names.is_empty());
        m.shutdown().await;
    }

    #[tokio::test]
    async fn a_server_that_timed_out_is_failed_with_the_whole_hint() {
        let hung = ServerConfig::stdio(
            "hung",
            "sh",
            vec!["-c".into(), "sleep 30".into()],
            BTreeMap::new(),
        );
        let m = McpManager::connect(vec![hung], quick(200)).await;
        let st = &m.status()[0];
        assert_eq!(st.state, ServerState::Failed);
        assert!(
            st.reason_full
                .as_deref()
                .unwrap()
                .contains("warm its cache"),
            "{st:?}"
        );
    }

    #[tokio::test]
    async fn a_server_that_cannot_be_spawned_is_a_row_not_an_error() {
        let ghost = ServerConfig::stdio(
            "ghost",
            "/definitely/not/installed",
            Vec::new(),
            BTreeMap::new(),
        );
        let m = McpManager::connect(
            vec![ghost, cfg("ok", "", &["t"])],
            ManagerOptions::default(),
        )
        .await;
        let st = m.status();
        assert!(!st[0].connected && st[1].connected, "{st:?}");
        assert_eq!(m.notices().len(), 1);
        m.shutdown().await;
    }

    /// An HTTP server has no pid: it is a failed row beside the
    /// working stdio one, and nothing about it (header values
    /// included) reaches the status or the notices. The address is a
    /// closed local port so the test stays off the network.
    #[tokio::test]
    async fn an_http_server_is_a_failed_row_and_leaks_nothing() {
        let remote = ServerConfig::http(
            "remote",
            "http://user:hunter2@127.0.0.1:1/mcp?api_key=abc123",
            BTreeMap::from([("Authorization".to_string(), "Bearer s3cret".to_string())]),
        );
        let m = McpManager::connect(
            vec![remote, cfg("ok", "", &["t"])],
            ManagerOptions::default(),
        )
        .await;
        let st = m.status();
        assert!(!st[0].connected && st[1].connected, "{st:?}");
        assert!(
            st[0].reason.as_deref().unwrap().contains("cannot connect"),
            "{st:?}"
        );
        assert_eq!(m.pids().len(), 1, "only the stdio server has a pid");
        let shown = format!("{st:?} {:?}", m.notices());
        for secret in ["s3cret", "hunter2", "abc123"] {
            assert!(!shown.contains(secret), "{secret} leaked: {shown}");
        }
        m.kill_now();
        m.shutdown().await;
    }

    /// Sanitising merges `a.b` and `a_b`; the second must be
    /// skipped with a notice, never replace the first and never
    /// abort startup.
    #[tokio::test]
    async fn colliding_tools_keep_the_first_and_report_the_rest() {
        let m = McpManager::connect(
            vec![cfg("s", "", &["a.b", "a_b", "A_B", "ok", "ok"])],
            ManagerOptions::default(),
        )
        .await;
        let mut r = ToolRegistry::new();
        assert!(m.register_into(&mut r).is_empty());
        assert_eq!(r.names(), vec!["mcp__s__a_b", "mcp__s__ok"]);
        assert_eq!(m.status()[0].tool_count, 2);
        assert_eq!(m.notices().len(), 1, "{:?}", m.notices());
        assert!(m.notices()[0].contains("skipped 3"), "{:?}", m.notices());
        m.shutdown().await;
    }

    #[tokio::test]
    async fn collisions_across_servers_are_caught_too() {
        // `mcp__a__b__c` from server a / tool b__c and from server
        // `a__b` / tool c.
        let m = McpManager::connect(
            vec![cfg("a", "", &["b__c"]), cfg("a__b", "", &["c"])],
            ManagerOptions::default(),
        )
        .await;
        assert_eq!(m.tool_count(), 1);
        assert_eq!(m.notices().len(), 1);
        m.shutdown().await;
    }

    /// The synchronous last resort, for exits that cannot await:
    /// the whole group goes, including what the server backgrounded.
    #[tokio::test]
    async fn kill_now_reaps_the_server_and_its_helper_without_awaiting() {
        let server_pid = tmp_file("ksrv");
        let helper_pid = tmp_file("khelper");
        let preamble = format!(
            "echo $$ > {}; sleep 300 & echo $! > {}",
            server_pid.display(),
            helper_pid.display()
        );
        let m =
            McpManager::connect(vec![cfg("s", &preamble, &["t"])], ManagerOptions::default()).await;
        let (sp, hp) = (read_pid(&server_pid), read_pid(&helper_pid));

        // Dropping the guard is the whole call.
        drop(Arc::new(m).kill_on_drop());

        let until = StdInstant::now() + Duration::from_secs(10);
        while alive(sp) || alive(hp) {
            assert!(
                StdInstant::now() < until,
                "server {sp} / helper {hp} survived kill_now"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[tokio::test]
    async fn shutdown_kills_the_server_and_what_it_backgrounded() {
        let server_pid = tmp_file("srv");
        let helper_pid = tmp_file("helper");
        let preamble = format!(
            "echo $$ > {}; sleep 300 & echo $! > {}",
            server_pid.display(),
            helper_pid.display()
        );
        let m =
            McpManager::connect(vec![cfg("s", &preamble, &["t"])], ManagerOptions::default()).await;
        let (sp, hp) = (read_pid(&server_pid), read_pid(&helper_pid));
        assert!(alive(sp) && alive(hp));
        assert_eq!(m.pids(), vec![sp]);

        m.shutdown().await;
        // `shutdown` reaps before returning; no waiting needed
        // beyond the zombie being collected by init.
        let until = StdInstant::now() + Duration::from_secs(5);
        while alive(sp) || alive(hp) {
            assert!(
                StdInstant::now() < until,
                "server {sp} / helper {hp} survived shutdown"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // Idempotent, and status reflects it.
        m.shutdown().await;
        assert!(!m.status()[0].connected);
    }
}
