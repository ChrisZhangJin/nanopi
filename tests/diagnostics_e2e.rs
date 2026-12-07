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
        .all(|g| g["source_fingerprint"].is_string()));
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
