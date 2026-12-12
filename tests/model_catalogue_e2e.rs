//! Startup contract for the global model catalogue: a broken file must be
//! reported before print mode can contact a provider or the TUI enters raw mode.

use std::process::{Command, Output};

const BROKEN: &str = r#"{"custom":[{"id":"Qwen3.8-Flash-Next","vendor":"qwen","context_window":131072} {"id":"qwen4-35b-a3b-hlb","vendor":"qwen","context_window":131072}]}"#;

fn run_with_invalid_catalogue(print_mode: bool) -> (tempfile::TempDir, Output) {
    let home = tempfile::tempdir().expect("temp home");
    std::fs::write(home.path().join("models.json"), BROKEN).expect("write malformed models.json");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let mut command = Command::new(env!("CARGO_BIN_EXE_nanopi"));
    command
        .current_dir(home.path())
        .env("NANOPI_HOME", home.path())
        .args([
            "--base-url",
            &endpoint,
            "--model",
            "qwen4-35b-a3b-hlb",
            "--api-key",
            "test",
        ])
        .args(["--no-hooks", "--no-skills", "--no-context-files"]);
    #[cfg(unix)]
    let _pty_master;
    if print_mode {
        command.args(["-p", "-m", "must-not-send"]);
    } else {
        #[cfg(unix)]
        {
            use std::os::fd::{FromRawFd, OwnedFd};
            let (mut master, mut slave) = (0, 0);
            // SAFETY: valid out pointers; openpty initializes both owned fds.
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        std::ptr::null(),
                    )
                },
                0
            );
            // SAFETY: these are newly created descriptors, owned only here.
            _pty_master = unsafe { OwnedFd::from_raw_fd(master) };
            let slave = unsafe { OwnedFd::from_raw_fd(slave) };
            command.stdin(std::process::Stdio::from(slave));
        }
    }
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("launch nanopi");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("invalid catalogue did not stop startup within 10 seconds");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "a bad catalogue must not contact the model endpoint"
    );
    (home, output)
}

#[test]
fn malformed_catalogue_fails_before_print_mode_sends_a_request() {
    let (home, output) = run_with_invalid_catalogue(true);
    assert!(
        !output.status.success(),
        "invalid models.json must fail startup"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("models.json"),
        "missing config path: {stderr}"
    );
    assert!(
        stderr.contains("line 1") && stderr.contains("column") && stderr.contains("expected `,`"),
        "missing comma diagnosis: {stderr}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("must-not-send"));
    assert_eq!(
        std::fs::read_to_string(home.path().join("models.json")).unwrap(),
        BROKEN,
        "failed parsing must leave the file untouched"
    );
}

#[test]
#[cfg(unix)]
fn malformed_catalogue_fails_before_tui_initializes_the_terminal() {
    let (_home, output) = run_with_invalid_catalogue(false);
    assert!(
        !output.status.success(),
        "invalid models.json must fail startup"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("models.json"),
        "missing config path: {stderr}"
    );
    assert!(
        stderr.contains("line 1") && stderr.contains("column") && stderr.contains("expected `,`"),
        "missing comma diagnosis: {stderr}"
    );
}

#[test]
fn installed_custom_and_default_windows_reach_display_and_compaction() {
    // Only this test installs a process-global catalogue; CLI tests run in children.
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("models.json");
    std::fs::write(
        &path,
        r#"{
        "default_context_window": 65536,
        "custom": [
            {"id":"qwen3-27b","vendor":"qwen","context_window":131072},
            {"id":"Qwen3.8-Flash-Next","vendor":"qwen","context_window":131072},
            {"id":"qwen4-35b-a3b-hlb","vendor":"qwen","context_window":131072}
        ]
    }"#,
    )
    .unwrap();
    let before = std::fs::read(&path).unwrap();
    let previous = std::env::var_os("NANOPI_HOME");
    std::env::set_var("NANOPI_HOME", home.path());
    nanopi::model_catalogue::init(false).unwrap();
    match previous {
        Some(value) => std::env::set_var("NANOPI_HOME", value),
        None => std::env::remove_var("NANOPI_HOME"),
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);
    for model in ["qwen3-27b", "Qwen3.8-Flash-Next", "qwen4-35b-a3b-hlb"] {
        let window = nanopi::models::context_window(model);
        assert_eq!(window, Some(131_072));
        let (percent, status) = nanopi::render::status_line::context_status(model, 40_000);
        assert!(percent.is_some());
        assert!(status.ends_with("/131.1k"), "{status}");
        assert!(!nanopi::agent::compact::should_auto_compact(
            114_687 * 4,
            window
        ));
        assert!(nanopi::agent::compact::should_auto_compact(
            114_688 * 4,
            window
        ));
    }
    assert_eq!(nanopi::models::default_context_window(), 65_536);
    assert_eq!(
        nanopi::render::status_line::context_status("unlisted-model", 0).1,
        "?/65.5k"
    );
    assert!(!nanopi::agent::compact::should_auto_compact(
        49_151 * 4,
        None
    ));
    assert!(nanopi::agent::compact::should_auto_compact(
        49_152 * 4,
        None
    ));
}
