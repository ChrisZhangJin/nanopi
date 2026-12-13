//! Offline CLI contract: diagnostics are opt-in and summaries need no model.
use std::process::Command;

#[test]
fn diagnostics_summary_works_without_model_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .args(["--diagnostics-summary", dir.path().to_str().unwrap()])
        .env("NANOPI_HOME", dir.path())
        .env_remove("OPENAI_API_KEY")
        .env_remove("NANOPI_DIAGNOSTICS_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(summary["schema_version"], 1);
    assert_eq!(summary["records"], 0);
    assert!(summary["groups"].as_array().unwrap().is_empty());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn help_without_diagnostics_does_not_create_a_log() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .arg("--help")
        .env("NANOPI_HOME", home.path())
        .env_remove("NANOPI_DIAGNOSTICS_DIR")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn environment_variable_enables_diagnostics_without_the_flag() {
    let home = tempfile::tempdir().unwrap();
    let diagnostics = home.path().join("environment-diagnostics");
    let output = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .args(["--dream-schedule", "status"])
        .env("NANOPI_HOME", home.path())
        .env("NANOPI_DIAGNOSTICS_DIR", &diagnostics)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = std::fs::read_dir(&diagnostics)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(run.join("completed").is_file());
    let summary = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .args(["--diagnostics-summary", diagnostics.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(summary.status.success());
    let value: serde_json::Value = serde_json::from_slice(&summary.stdout).unwrap();
    assert_eq!(value["runs"].as_array().unwrap().len(), 1);
    assert_eq!(value["incomplete"], false);
}

#[cfg(unix)]
#[test]
fn opt_in_run_writes_private_records_and_summarizes_for_comparison() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let diagnostics = home.path().join("diagnostics");
    let output = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .args([
            "--diagnostics",
            diagnostics.to_str().unwrap(),
            "--dream-schedule",
            "status",
        ])
        .env("NANOPI_HOME", home.path())
        .env_remove("NANOPI_DIAGNOSTICS_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = std::fs::read_dir(&diagnostics)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        std::fs::metadata(&diagnostics)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(run.join("events.jsonl"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!run.join("active").exists());
    assert!(run.join("completed").is_file());
    let summary = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .args(["--diagnostics-summary", diagnostics.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(summary.status.success());
    let value: serde_json::Value = serde_json::from_slice(&summary.stdout).unwrap();
    assert_eq!(value["records"], 2);
    assert_eq!(value["summary_records"], 2);
    assert_eq!(value["runs"][0]["ended"], true);
    assert!(!value["incomplete"].as_bool().unwrap());
    assert_eq!(value["run_summaries"].as_array().unwrap().len(), 1);
    assert_eq!(value["run_summaries"][0]["complete"], true);
    assert!(value["groups"]
        .as_array()
        .unwrap()
        .iter()
        .all(|g| g["build"].is_string()));
}

#[cfg(unix)]
#[test]
fn insecure_diagnostics_directory_does_not_fail_the_primary_command() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let diagnostics = home.path().join("diagnostics");
    std::fs::create_dir(&diagnostics).unwrap();
    std::fs::set_permissions(&diagnostics, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .args([
            "--diagnostics",
            diagnostics.to_str().unwrap(),
            "--dream-schedule",
            "status",
        ])
        .env("NANOPI_HOME", home.path())
        .env_remove("NANOPI_DIAGNOSTICS_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("diagnostics disabled"));
    assert_eq!(std::fs::read_dir(&diagnostics).unwrap().count(), 0);
}

#[test]
fn concurrent_runs_get_separate_logs_and_are_both_summarized() {
    let home = tempfile::tempdir().unwrap();
    let diagnostics = home.path().join("diagnostics");
    let binary = env!("CARGO_BIN_EXE_nanopi").to_owned();
    let runs: Vec<_> = (0..2)
        .map(|i| {
            let binary = binary.clone();
            let directory = diagnostics.clone();
            let data = home.path().join(format!("home-{i}"));
            std::thread::spawn(move || {
                Command::new(binary)
                    .args([
                        "--diagnostics",
                        directory.to_str().unwrap(),
                        "--dream-schedule",
                        "status",
                    ])
                    .env("NANOPI_HOME", data)
                    .env_remove("NANOPI_DIAGNOSTICS_DIR")
                    .output()
                    .unwrap()
            })
        })
        .collect();
    for run in runs {
        let result = run.join().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert_eq!(std::fs::read_dir(&diagnostics).unwrap().count(), 2);
    let summary = Command::new(binary)
        .args(["--diagnostics-summary", diagnostics.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        summary.status.success(),
        "{}",
        String::from_utf8_lossy(&summary.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&summary.stdout).unwrap();
    assert_eq!(value["runs"].as_array().unwrap().len(), 2);
    assert_eq!(value["summary_records"], 4);
    assert_eq!(value["incomplete"], false);
}

/// Serve scripted SSE responses on loopback: request `n` gets `bodies[n]`
/// (the last one repeats). Never joined; lives as long as the test process.
fn spawn_sse_server(bodies: Vec<Vec<String>>) -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies: Vec<String> = bodies
        .into_iter()
        .map(|chunks| {
            let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
            body.push_str("data: [DONE]\n\n");
            body
        })
        .collect();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { continue };
            let mut seen = Vec::new();
            let mut byte = [0u8; 1];
            while !seen.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => seen.push(byte[0]),
                }
            }
            let length = String::from_utf8_lossy(&seen)
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            let mut body = vec![0u8; length];
            let _ = stream.read_exact(&mut body);
            let reply = &bodies[n.min(bodies.len() - 1)];
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    port
}

fn tool_call_chunk(name: &str, arguments: &str) -> String {
    format!(
        r#"{{"id":"x","choices":[{{"index":0,"delta":{{"tool_calls":[{{"index":0,"id":"call_1","type":"function","function":{{"name":"{name}","arguments":{}}}}}]}},"finish_reason":null}}]}}"#,
        serde_json::Value::String(arguments.into())
    )
}

fn finish_chunk(reason: &str) -> String {
    format!(r#"{{"id":"x","choices":[{{"index":0,"delta":{{}},"finish_reason":"{reason}"}}]}}"#)
}

fn text_chunk(text: &str) -> String {
    format!(
        r#"{{"id":"x","choices":[{{"index":0,"delta":{{"content":{}}},"finish_reason":null}}]}}"#,
        serde_json::Value::String(text.into())
    )
}

const API_KEY: &str = "sk-diagSENTINELkey0123456789abcdef";

/// Run one `-p` turn (one round per tool call, then an answer) with
/// diagnostics on, in a cwd holding `secret.txt` with a sentinel line.
/// Returns the concatenated raw event log and the summary JSON.
fn print_turn_with_diagnostics(
    extra_args: &[&str],
    env: &[(&str, &str)],
    prompt: &str,
    calls: &[(&str, serde_json::Value)],
) -> (String, serde_json::Value) {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(
        cwd.path().join("secret.txt"),
        "FILE-CONTENT-SENTINEL line\n",
    )
    .unwrap();
    let diagnostics = home.path().join("diagnostics");
    let mut rounds: Vec<Vec<String>> = calls
        .iter()
        .map(|(name, args)| {
            vec![
                tool_call_chunk(name, &args.to_string()),
                finish_chunk("tool_calls"),
            ]
        })
        .collect();
    rounds.push(vec![
        text_chunk("diagnostics-turn-done"),
        finish_chunk("stop"),
    ]);
    let port = spawn_sse_server(rounds);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nanopi"));
    cmd.current_dir(cwd.path())
        .args(["-p", "--base-url"])
        .arg(format!("http://127.0.0.1:{port}/v1"))
        .args(["--model", "fake-model", "--api-key", API_KEY])
        .args(["--no-hooks", "--no-skills", "--no-context-files"])
        .arg("--diagnostics")
        .arg(&diagnostics)
        .args(extra_args)
        .arg(prompt)
        .env("NANOPI_HOME", home.path().join("home"))
        .env_remove("NANOPI_DIAGNOSTICS_DIR")
        .env_remove("NANOPI_DIAGNOSTICS_LEVEL");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("diagnostics-turn-done"),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = std::fs::read_dir(&diagnostics)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(
        run.join("completed").is_file(),
        "run not completed: {:?}\nstderr: {}",
        std::fs::read_dir(&run)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect::<Vec<_>>(),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut log = String::new();
    for name in [
        "events.2.jsonl",
        "events.1.jsonl",
        "events.jsonl",
        "summary.json",
    ] {
        log.push_str(&std::fs::read_to_string(run.join(name)).unwrap_or_default());
    }
    let summary = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .args(["--diagnostics-summary", diagnostics.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(summary.status.success());
    (log, serde_json::from_slice(&summary.stdout).unwrap())
}

fn operations(summary: &serde_json::Value) -> Vec<String> {
    summary["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            format!(
                "{}/{}",
                g["operation"].as_str().unwrap(),
                g["label"].as_str().unwrap()
            )
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn a_print_turn_records_provider_and_tool_timings_without_content() {
    let (log, summary) = print_turn_with_diagnostics(
        &[],
        &[],
        "PROMPT-SENTINEL please list things",
        &[
            (
                "bash",
                serde_json::json!({"command": "echo OUTPUT-SENTINEL"}),
            ),
            ("read", serde_json::json!({"path": "secret.txt"})),
        ],
    );
    let ops = operations(&summary);
    for want in [
        "turn/none",
        "provider_request/openai",
        "http_headers/openai",
        "first_byte/openai",
        "response_body/openai",
        "first_content/openai",
        "tool_call/bash",
        "tool_execute/bash",
        "bash_output/bash",
        "read_input/read",
    ] {
        assert!(ops.iter().any(|o| o == want), "missing {want} in {ops:?}");
    }
    for secret in [
        "PROMPT-SENTINEL",
        "OUTPUT-SENTINEL",
        "FILE-CONTENT-SENTINEL",
        "SENTINELkey",
        "127.0.0.1",
        "fake-model",
        "diagnostics-turn-done",
        "echo",
        "secret.txt",
        "\"detail\"",
    ] {
        assert!(
            !log.contains(secret),
            "{secret} leaked into basic diagnostics"
        );
    }
    assert!(
        summary.get("details").is_none(),
        "basic summary has no details"
    );
}

/// `detailed` adds the tool name, command prefix, model and file basename,
/// and still none of: API key, Bearer token, URL host, prompt, tool output,
/// file contents or env values.
#[cfg(unix)]
#[test]
fn detailed_level_records_context_but_no_secrets() {
    // `:` keeps the secrets in the command without any network access;
    // the output sentinel is assembled by printf so it never appears
    // literally in the command text.
    let command = ": -H 'Authorization: Bearer BEARERsentinel0123456789' https://diag-host.example.net/path?api_key=QUERYsentinel; TOKEN_VALUE=ENV-SENTINEL printf 'OUT%s' PUT-SENTINEL";
    let calls = [
        ("bash", serde_json::json!({ "command": command })),
        ("read", serde_json::json!({"path": "secret.txt"})),
    ];
    for (args, env) in [
        (&["--diagnostics-level", "detailed"][..], &[][..]),
        (&[][..], &[("NANOPI_DIAGNOSTICS_LEVEL", "detailed")][..]),
    ] {
        let (log, summary) =
            print_turn_with_diagnostics(args, env, "PROMPT-SENTINEL do it", &calls);
        assert!(log.contains("\"detail\""), "no detail fields: {log}");
        assert!(log.contains("\"tool\":\"bash\""), "tool name missing");
        assert!(log.contains("\"tool\":\"read\""), "read tool name missing");
        assert!(log.contains("\"model\":\"fake-model\""), "model missing");
        assert!(log.contains("\"file\":\"secret.txt\""), "basename missing");
        assert!(log.contains("\"command\":\": -H"), "command prefix missing");
        assert!(log.contains("\"session\":\""), "session id missing");
        assert!(
            !log.contains("\"session\":\"***\""),
            "session id was masked"
        );
        for secret in [
            API_KEY,
            "SENTINELkey",
            "BEARERsentinel",
            "diag-host",
            "example.net",
            "QUERYsentinel",
            "ENV-SENTINEL",
            "127.0.0.1",
            "PROMPT-SENTINEL",
            "OUTPUT-SENTINEL",
            "FILE-CONTENT-SENTINEL",
            "diagnostics-turn-done",
        ] {
            assert!(
                !log.contains(secret),
                "{secret} leaked into detailed diagnostics"
            );
        }
        let details = &summary["details"];
        let values = |field: &str| -> Vec<String> {
            details[field]["values"]
                .as_array()
                .unwrap_or_else(|| panic!("summary lacks {field}: {details}"))
                .iter()
                .map(|v| v["value"].as_str().unwrap().to_owned())
                .collect()
        };
        assert!(values("tool").contains(&"bash".to_owned()));
        assert!(values("model").contains(&"fake-model".to_owned()));
        assert!(values("file").contains(&"secret.txt".to_owned()));
    }
}

#[test]
fn an_unknown_level_is_refused_by_the_flag() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .args([
            "--diagnostics-level",
            "verbose",
            "--dream-schedule",
            "status",
        ])
        .env("NANOPI_HOME", home.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
}
