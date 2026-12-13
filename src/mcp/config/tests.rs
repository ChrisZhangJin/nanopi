use super::*;

/// A directory per test: these cases turn on whether a file exists,
/// so they must not share one.
fn tmp() -> crate::ScratchPath {
    crate::ScratchPath::file("nanopi-mcp-", "mcp.json")
}

/// The stdio fields of a server these tests expect to be stdio.
fn stdio(c: &ServerConfig) -> (&str, &[String], &BTreeMap<String, String>) {
    match &c.spec {
        ServerSpec::Stdio { command, args, env } => (command, args, env),
        other => panic!("expected a stdio server, got {other:?}"),
    }
}

fn write(body: &str) -> crate::ScratchPath {
    let p = tmp();
    std::fs::write(&p, body).unwrap();
    p
}

/// Having no MCP servers is the common case, so it must be silent —
/// a startup warning on every run for every user who never
/// configured one would train people to ignore the channel.
#[test]
fn absent_file_is_a_silent_no_op() {
    let res = load(&tmp());
    assert!(res.servers.is_empty());
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
}

#[test]
fn empty_object_is_a_silent_no_op() {
    let res = load(&write("{}"));
    assert!(res.servers.is_empty());
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
}

#[test]
fn empty_mcp_servers_is_a_silent_no_op() {
    let res = load(&write(r#"{ "mcpServers": {} }"#));
    assert!(res.servers.is_empty());
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
}

/// The paste-from-another-client case, verbatim from `docs/mcp.md`.
#[test]
fn a_valid_entry_loads_with_args_and_env() {
    let res = load(&write(
        r#"{ "mcpServers": {
                 "github": {
                   "command": "npx",
                   "args": ["-y", "@modelcontextprotocol/server-github"],
                   "env": { "GITHUB_TOKEN": "t0ken" }
                 }
               } }"#,
    ));
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    assert_eq!(
        res.servers,
        vec![ServerConfig::stdio(
            "github",
            "npx",
            vec!["-y".into(), "@modelcontextprotocol/server-github".into()],
            BTreeMap::from([("GITHUB_TOKEN".to_string(), "t0ken".to_string())]),
        )]
    );
}

#[test]
fn args_and_env_default_to_empty() {
    let res = load(&write(
        r#"{ "mcpServers": { "x": { "command": "run-me" } } }"#,
    ));
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    assert_eq!(res.servers.len(), 1);
    assert!(stdio(&res.servers[0]).1.is_empty());
    assert!(stdio(&res.servers[0]).2.is_empty());
}

/// Loading must not fail on keys this version has no use for, or a
/// shared file breaks on the older client. (`headers` means nothing
/// on a stdio entry.)
#[test]
fn unknown_keys_are_ignored() {
    let res = load(&write(
        r#"{ "schema": 1, "mcpServers": {
                 "x": { "command": "run-me", "headers": { "A": "b" }, "future": [1,2] }
               } }"#,
    ));
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    assert_eq!(res.servers.len(), 1);
}

#[test]
fn entry_without_command_is_dropped_with_a_diagnostic() {
    let res = load(&write(
        r#"{ "mcpServers": {
                 "broken": { "args": ["-y"] },
                 "fine":   { "command": "run-me" }
               } }"#,
    ));
    assert_eq!(
        res.servers.len(),
        1,
        "one bad entry must not cost the others"
    );
    assert_eq!(res.servers[0].name, "fine");
    assert_eq!(res.diagnostics.len(), 1);
    assert!(
        res.diagnostics[0].message.contains("broken"),
        "{:?}",
        res.diagnostics
    );
    assert!(
        res.diagnostics[0].message.contains("command"),
        "{:?}",
        res.diagnostics
    );
}

/// A blank command is the same mistake with a space in it.
#[test]
fn blank_command_is_treated_as_missing() {
    let res = load(&write(r#"{ "mcpServers": { "x": { "command": "   " } } }"#));
    assert!(res.servers.is_empty());
    assert_eq!(res.diagnostics.len(), 1);
}

fn load_one(entry: &str) -> LoadResult {
    load(&write(&format!(
        r#"{{ "mcpServers": {{ "x": {entry} }} }}"#
    )))
}

/// The single diagnostic of a load that must have produced no server.
fn only_diagnostic(res: &LoadResult) -> &str {
    assert!(res.servers.is_empty(), "{:?}", res.servers);
    assert_eq!(res.diagnostics.len(), 1, "{:?}", res.diagnostics);
    &res.diagnostics[0].message
}

#[test]
fn an_http_entry_parses_to_an_http_spec_with_headers() {
    let res = load_one(
        r#"{ "type": "http", "url": "https://example.com/mcp",
                  "headers": { "Authorization": "Bearer t0ken" } }"#,
    );
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    assert_eq!(
        res.servers,
        vec![ServerConfig::http(
            "x",
            "https://example.com/mcp",
            BTreeMap::from([("Authorization".to_string(), "Bearer t0ken".to_string())]),
        )]
    );
}

/// A pasted block rarely carries `type`; a `url` alone is the
/// common spelling of an HTTP server.
#[test]
fn type_is_optional_when_url_is_present() {
    let res = load_one(r#"{ "url": "http://127.0.0.1:8931/mcp" }"#);
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    assert_eq!(
        res.servers,
        vec![ServerConfig::http(
            "x",
            "http://127.0.0.1:8931/mcp",
            BTreeMap::new()
        )]
    );
}

/// The diagnostics name what was asked for, so the user can tell
/// "not yet" (SSE) from "not at all" (WebSocket).
#[test]
fn sse_and_ws_are_diagnosed_by_name() {
    let sse = load_one(r#"{ "type": "sse", "url": "https://example.com/sse" }"#);
    let m = only_diagnostic(&sse);
    assert!(
        m.contains("SSE (legacy HTTP+SSE) is not supported yet"),
        "{m}"
    );
    assert!(m.contains("\"x\""), "names the server: {m}");

    let ws = load_one(r#"{ "type": "ws", "url": "wss://example.com/mcp" }"#);
    let m = only_diagnostic(&ws);
    assert!(m.contains("WebSocket is not supported"), "{m}");
    assert!(m.contains("\"x\""), "names the server: {m}");
}

/// Ambiguous, so neither is guessed: running the command or sending
/// headers to the url would each be a surprise. `type` does not
/// break the tie either — see `validate`.
#[test]
fn command_together_with_url_is_rejected_even_with_a_type() {
    for entry in [
        r#"{ "command": "run-me", "url": "https://example.com/mcp" }"#,
        r#"{ "type": "http", "command": "run-me", "url": "https://example.com/mcp" }"#,
        r#"{ "type": "stdio", "command": "run-me", "url": "https://example.com/mcp" }"#,
    ] {
        let res = load_one(entry);
        let m = only_diagnostic(&res);
        assert!(
            m.contains("both") && m.contains("command") && m.contains("url"),
            "{m}"
        );
    }
}

#[test]
fn malformed_remote_entries_are_diagnosed_not_guessed() {
    let m = only_diagnostic(&load_one(r#"{ "type": "http" }"#)).to_string();
    assert!(m.contains("no \"url\""), "{m}");
    let m = only_diagnostic(&load_one(
        r#"{ "type": "carrier-pigeon", "url": "http://h" }"#,
    ))
    .to_string();
    assert!(m.contains("carrier-pigeon"), "{m}");
    let m = only_diagnostic(&load_one(r#"{ "url": "example.com/mcp" }"#)).to_string();
    assert!(m.contains("http://"), "{m}");
    let m = only_diagnostic(&load_one(r#"{ "type": "stdio", "url": "http://h" }"#)).to_string();
    assert!(m.contains("stdio"), "{m}");
}

/// Header values are secrets and diagnostics are printed at startup
/// and pasted into bug reports.
#[test]
fn diagnostics_never_contain_header_values() {
    let res = load_one(
        r#"{ "type": "sse", "url": "https://example.com/sse",
                  "headers": { "Authorization": "Bearer s3cret" } }"#,
    );
    assert!(!only_diagnostic(&res).contains("s3cret"));
    let res = load_one(
        r#"{ "command": "c", "url": "https://example.com/mcp",
                  "headers": { "Authorization": "Bearer s3cret" } }"#,
    );
    assert!(!only_diagnostic(&res).contains("s3cret"));
}

/// JSON allows a repeated key and every parser resolves it
/// last-wins, so the only real risk is the user not being told half
/// their edit was discarded.
#[test]
fn duplicate_server_name_keeps_the_last_and_says_so() {
    let res = load(&write(
        r#"{ "mcpServers": {
                 "dup": { "command": "first" },
                 "dup": { "command": "second" }
               } }"#,
    ));
    assert_eq!(res.servers.len(), 1);
    assert_eq!(stdio(&res.servers[0]).0, "second", "last definition wins");
    assert_eq!(res.diagnostics.len(), 1);
    assert!(
        res.diagnostics[0].message.contains("more than once"),
        "{:?}",
        res.diagnostics
    );
}

/// Order is the user's, not the map's: `/mcp` and connection order
/// should match the file they edited.
#[test]
fn servers_keep_file_order() {
    let res = load(&write(
        r#"{ "mcpServers": {
                 "zebra": { "command": "a" },
                 "alpha": { "command": "b" }
               } }"#,
    ));
    let names: Vec<&str> = res.servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["zebra", "alpha"]);
}

#[test]
fn rejected_entries_are_data_with_their_reason_and_file_problems_are_not() {
    let path = tmp();
    std::fs::write(
        &path,
        r#"{"mcpServers": {
                "good": {"command": "x"},
                "ws": {"type": "ws", "url": "wss://h.example/mcp"},
                "empty": {}
            }}"#,
    )
    .unwrap();
    let res = load(&path);
    assert_eq!(res.servers.len(), 1);
    let names: Vec<_> = res.skipped.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["ws", "empty"]);
    assert!(
        res.skipped[0].reason.contains("WebSocket"),
        "{:?}",
        res.skipped
    );
    // Every rejection is also the printed diagnostic, word for word.
    for s in &res.skipped {
        assert!(res.diagnostics.iter().any(|d| d.message == s.reason));
    }
    assert!(res.file_notes().is_empty(), "{:?}", res.file_notes());

    // A malformed file is a file-level note and has no rows.
    std::fs::write(&path, "{ not json").unwrap();
    let bad = load(&path);
    assert!(bad.servers.is_empty() && bad.skipped.is_empty());
    let notes = bad.file_notes();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("invalid JSON at line 1"), "{notes:?}");
    assert!(
        notes[0].contains("mcp.json"),
        "the path is included: {notes:?}"
    );
}

#[test]
fn a_repeated_name_leaves_one_skipped_row_and_a_file_note() {
    let path = tmp();
    std::fs::write(&path, r#"{"mcpServers": {"a": {}, "a": {"type": "ws"}}}"#).unwrap();
    let res = load(&path);
    assert_eq!(res.skipped.len(), 1, "{:?}", res.skipped);
    assert_eq!(res.file_notes().len(), 1, "{:?}", res.file_notes());
    assert!(res.file_notes()[0].contains("more than once"));
}

/// A typo must never cost the user their config, and the message
/// must point at the line so it can be fixed without bisecting.
#[test]
fn malformed_json_is_left_byte_identical_and_names_the_line() {
    const BODY: &str = "{\n  \"mcpServers\": {\n    \"x\": { \"command\": }\n  }\n}\n";
    let p = write(BODY);
    let res = load(&p);
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        BODY,
        "must not rewrite"
    );
    assert!(res.servers.is_empty(), "startup continues with no servers");
    assert_eq!(res.diagnostics.len(), 1);
    let m = &res.diagnostics[0].message;
    assert!(m.contains("invalid JSON at line 3"), "{m}");
}

/// Recorded decision, not a feature: values reach the child exactly
/// as written. If expansion ever lands it must be a deliberate
/// change with its own tests, not something this test quietly
/// stopped noticing.
#[test]
fn env_values_are_not_expanded() {
    let res = load(&write(
        r#"{ "mcpServers": { "x": { "command": "run-me", "env": { "T": "${HOME}" } } } }"#,
    ));
    assert_eq!(stdio(&res.servers[0]).2["T"], "${HOME}");
}

/// A `{:?}` of a config lands in logs and panic messages, so a
/// derived `Debug` would print every token. Keys stay: which
/// variables or headers are set is what a debugger needs.
#[test]
fn debug_hides_env_and_header_values_but_keeps_the_keys() {
    let stdio = ServerConfig::stdio(
        "db",
        "npx",
        vec!["-y".into()],
        BTreeMap::from([("API_KEY".to_string(), "sk-live-xyz".to_string())]),
    );
    let http = ServerConfig::http(
        "gw",
        "https://user:hunter2@example.com/mcp?api_key=abc123",
        BTreeMap::from([("Authorization".to_string(), "Bearer s3cret".to_string())]),
    );
    for (cfg, secrets, key) in [
        (&stdio, ["sk-live-xyz", "", ""], "API_KEY"),
        (&http, ["s3cret", "hunter2", "abc123"], "Authorization"),
    ] {
        for text in [
            format!("{cfg:?}"),
            format!("{cfg:#?}"),
            format!("{:?}", cfg.spec),
        ] {
            for secret in secrets.iter().filter(|s| !s.is_empty()) {
                assert!(!text.contains(secret), "{secret} leaked: {text}");
            }
            assert!(text.contains(key), "{text}");
        }
    }
}

#[test]
fn redact_url_masks_userinfo_and_query_and_leaves_the_rest() {
    assert_eq!(
        redact_url("http://127.0.0.1:8931/mcp"),
        "http://127.0.0.1:8931/mcp"
    );
    assert_eq!(
        redact_url("https://u:p@h.example/mcp"),
        "https://***@h.example/mcp"
    );
    assert_eq!(
        redact_url("https://h.example/mcp?token=abc#frag"),
        "https://h.example/mcp?***"
    );
}

// ── H4: credentials ─────────────────────────────────────────────

/// A lookup over a fixed map: `load_with` takes the environment as a
/// parameter, so no test here touches the process's.
fn vars(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |name| {
        pairs
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_string())
    }
}

fn http_of(c: &ServerConfig) -> (&str, &BTreeMap<String, String>) {
    match &c.spec {
        ServerSpec::Http { url, headers } => (url, headers),
        other => panic!("expected an http server, got {other:?}"),
    }
}

/// The config keeps what was written. The expansion exists only
/// where a request is built, so nothing that prints a config — a
/// `Debug`, `/mcp`, a diagnostic — can show it.
#[test]
fn a_set_variable_loads_and_the_config_keeps_the_template() {
    let res = load_with(
        &write(
            r#"{ "mcpServers": { "gw": { "url": "https://${HOST}/mcp",
                     "headers": { "Authorization": "Bearer ${GW_TOKEN}" } } } }"#,
        ),
        &vars(&[("HOST", "mcp.example.com"), ("GW_TOKEN", "s3cr3t-value")]),
    );
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    let (url, headers) = http_of(&res.servers[0]);
    assert_eq!(url, "https://${HOST}/mcp");
    assert_eq!(headers["Authorization"], "Bearer ${GW_TOKEN}");
    for text in [
        format!("{:?}", res.servers[0]),
        format!("{:#?}", res.servers),
    ] {
        assert!(
            !text.contains("s3cr3t-value") && !text.contains("mcp.example.com"),
            "{text}"
        );
    }
}

/// The owner decision: that one server is skipped, naming the
/// variable; the rest load. The literal never becomes a header.
#[test]
fn an_unset_variable_skips_only_that_server() {
    let res = load_with(
        &write(
            r#"{ "mcpServers": {
                     "before": { "command": "run-me" },
                     "gw":     { "url": "https://h.example/mcp",
                                 "headers": { "Authorization": "Bearer ${GW_TOKEN}" } },
                     "after":  { "url": "https://ok.example/mcp",
                                 "headers": { "X-Key": "${HAVE}" } }
                   } }"#,
        ),
        &vars(&[("HAVE", "v"), ("UNRELATED", "unrelated-secret")]),
    );
    let names: Vec<&str> = res.servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["before", "after"], "{:?}", res.diagnostics);
    assert_eq!(res.diagnostics.len(), 1, "{:?}", res.diagnostics);
    let m = &res.diagnostics[0].message;
    assert!(
        m.contains("\"gw\"") && m.contains("GW_TOKEN") && m.contains("Authorization"),
        "{m}"
    );
    assert!(m.contains("skipped"), "{m}");
    assert!(
        !m.contains("unrelated-secret") && !m.contains("Bearer"),
        "{m}"
    );
}

#[test]
fn an_unset_variable_in_the_url_skips_that_server_too() {
    let res = load_with(
        &write(r#"{ "mcpServers": { "gw": { "url": "https://${GW_HOST}/mcp" } } }"#),
        &vars(&[]),
    );
    let m = only_diagnostic(&res);
    assert!(m.contains("\"gw\"") && m.contains("GW_HOST"), "{m}");
}

#[test]
fn an_empty_variable_loads_and_an_unset_one_does_not() {
    let body = r#"{ "mcpServers": { "gw": { "url": "https://h.example/mcp",
                          "headers": { "X-Opt": "${V}" } } } }"#;
    assert_eq!(
        load_with(&write(body), &vars(&[("V", "")])).servers.len(),
        1
    );
    assert!(load_with(&write(body), &vars(&[])).servers.is_empty());
}

#[test]
fn escapes_and_dollar_names_load_as_text() {
    let res = load_with(
        &write(
            r#"{ "mcpServers": { "gw": { "url": "https://h.example/mcp",
                     "headers": { "X-A": "$${NOT_A_VAR}", "X-B": "$HOME", "X-C": "pa$$word" } } } }"#,
        ),
        &vars(&[]),
    );
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
}

#[test]
fn malformed_references_skip_the_server_without_quoting_them() {
    for header in ["Bearer ${GW_TOKEN", "${}", "${A${B}}", "${A:-d}"] {
        let res = load_with(
            &write(&format!(
                r#"{{ "mcpServers": {{ "gw": {{ "url": "https://h.example/mcp",
                         "headers": {{ "Authorization": "{header}" }} }} }} }}"#
            )),
            &vars(&[("A", "x"), ("B", "y")]),
        );
        let m = only_diagnostic(&res);
        assert!(m.contains("\"gw\"") && m.contains("Authorization"), "{m}");
        assert!(!m.contains("Bearer") && !m.contains("GW_TOKEN"), "{m}");
    }
}

/// `${…}` is for `headers` and `url`. Everything else is verbatim —
/// M4 decided that for `env`, and `command` and `args` are no
/// different.
#[test]
fn expansion_applies_to_headers_and_url_only() {
    let res = load_with(
        &write(
            r#"{ "mcpServers": { "s": { "command": "${CMD}", "args": ["--t", "${TOK}"],
                     "env": { "T": "${TOK}" } } } }"#,
        ),
        &vars(&[("CMD", "expanded"), ("TOK", "expanded")]),
    );
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    let (command, args, env) = stdio(&res.servers[0]);
    assert_eq!(command, "${CMD}");
    assert_eq!(args, ["--t", "${TOK}"]);
    assert_eq!(env["T"], "${TOK}");
    // And an unset variable there is not an error: nothing is expanded.
    let res = load_with(
        &write(r#"{ "mcpServers": { "s": { "command": "c", "env": { "T": "${NOPE}" } } } }"#),
        &vars(&[]),
    );
    assert!(res.diagnostics.is_empty() && res.servers.len() == 1);
}

#[test]
fn a_url_that_only_exists_after_expansion_is_accepted() {
    // The scheme check is on the expanded text, so a template that
    // starts with a variable is not rejected for "not starting with http".
    let res = load_with(
        &write(r#"{ "mcpServers": { "s": { "url": "${BASE}/mcp" } } }"#),
        &vars(&[("BASE", "https://h.example")]),
    );
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    let res = load_with(
        &write(r#"{ "mcpServers": { "s": { "url": "${BASE}/mcp" } } }"#),
        &vars(&[("BASE", "h.example")]),
    );
    assert!(only_diagnostic(&res).contains("http://"));
}

#[test]
fn a_header_that_is_invalid_after_expansion_skips_the_server() {
    let res = load_with(
        &write(
            r#"{ "mcpServers": { "gw": { "url": "https://h.example/mcp",
                     "headers": { "Authorization": "Bearer ${TOK}" } } } }"#,
        ),
        &vars(&[("TOK", "line1\nline2-s3cr3t")]),
    );
    let m = only_diagnostic(&res);
    assert!(m.contains("Authorization") && m.contains("\"gw\""), "{m}");
    assert!(!m.contains("line1") && !m.contains("s3cr3t"), "{m}");
}

/// The refusal, at load: skipped with a diagnostic, others kept.
#[test]
fn cleartext_credentials_to_a_remote_host_skip_that_server() {
    let res = load_with(
        &write(
            r#"{ "mcpServers": {
                     "bad":   { "url": "http://mcp.example.com/mcp",
                                "headers": { "Authorization": "Bearer s3cr3t" } },
                     "trick": { "url": "http://127.0.0.1@evil.com/mcp" },
                     "local": { "url": "http://127.0.0.1:8931/mcp",
                                "headers": { "Authorization": "Bearer s3cr3t" } },
                     "tls":   { "url": "https://mcp.example.com/mcp",
                                "headers": { "Authorization": "Bearer s3cr3t" } },
                     "plain": { "url": "http://mcp.example.com/mcp" }
                   } }"#,
        ),
        &vars(&[]),
    );
    let names: Vec<&str> = res.servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["local", "tls", "plain"],
        "{:?}",
        res.diagnostics
    );
    assert_eq!(res.diagnostics.len(), 2, "{:?}", res.diagnostics);
    for (d, server) in res.diagnostics.iter().zip(["bad", "trick"]) {
        assert!(
            d.message.contains(&format!("\"{server}\"")),
            "{}",
            d.message
        );
        assert!(
            d.message.contains("https://") && d.message.contains("cleartext"),
            "{}",
            d.message
        );
        assert!(!d.message.contains("s3cr3t"), "{}", d.message);
    }
}

/// The raw template is what an echo shows; a secret in a literal
/// header never is.
#[test]
fn debug_of_a_templated_config_shows_the_template_not_a_value() {
    let http = ServerConfig::http(
        "gw",
        "https://${HOST}/mcp?token=${TOK}",
        BTreeMap::from([("Authorization".to_string(), "Bearer ${TOK}".to_string())]),
    );
    let shown = format!("{http:?}");
    assert!(shown.contains("${HOST}"), "{shown}");
    assert!(!shown.contains("Bearer"), "{shown}");
    assert!(!shown.contains("${TOK}"), "the query is masked: {shown}");
    assert!(shown.contains("Authorization"), "{shown}");
}
