use super::*;

#[test]
fn finds_sh_on_any_unix() {
    // Not asserting *which* shell: CI has bash, a minimal container
    // may not. Asserting only that we never hand back nothing.
    assert!(!shell().is_empty());
}

#[test]
fn absolute_path_is_probed_directly_not_via_path() {
    // `None` PATH proves the `/`-containing branch never consults it.
    assert!(find_in("/definitely/not/here/bash", &None).is_none());
    #[cfg(unix)]
    assert!(find_in("/bin/sh", &None).is_some());
}

/// The whole reason this module exists: a host with `sh` and no
/// `bash` — a bare Android shell, alpine, distroless. Before the
/// fallback this resolved to `bash` and every spawn hit ENOENT.
#[test]
#[cfg(unix)]
fn bashless_host_falls_back_to_sh() {
    let dir = crate::util::which::fake_path_dir(&["sh"]);
    let path = Some(dir.path().as_os_str().to_os_string());
    // The DISCOVERED path, not the bare "sh" default. Asserting the
    // literal would also pass when the PATH scan found nothing, which
    // is how the first version of this test had no teeth.
    assert_eq!(
        resolve(None, &path),
        dir.path().join("sh").to_string_lossy()
    );
}

/// And the ordering actually prefers bash when both exist — a
/// fallback that always picked `sh` would silently downgrade every
/// normal Linux box, which is the failure this pins against.
#[test]
#[cfg(unix)]
fn prefers_bash_when_both_exist() {
    let dir = crate::util::which::fake_path_dir(&["sh", "bash"]);
    let path = Some(dir.path().as_os_str().to_os_string());
    assert_eq!(
        resolve(None, &path),
        dir.path().join("bash").to_string_lossy()
    );
}

/// Nothing on PATH at all: still answers, so the caller's spawn
/// error names a missing `sh` instead of this returning no shell.
#[test]
fn empty_path_still_answers_sh() {
    let dir = tempfile::tempdir().unwrap();
    let path = Some(dir.path().as_os_str().to_os_string());
    assert_eq!(resolve(None, &path), "sh");
    assert_eq!(resolve(None, &None), "sh");
}

/// `$NANOPI_SHELL` wins over PATH — the escape hatch for a static
/// busybox pushed onto a device.
#[test]
#[cfg(unix)]
fn env_override_beats_path() {
    let dir = crate::util::which::fake_path_dir(&["sh", "bash"]);
    let path = Some(dir.path().as_os_str().to_os_string());
    let busybox = dir.path().join("busybox").as_os_str().to_os_string();
    assert_eq!(
        resolve(Some(busybox.clone()), &path),
        busybox.to_string_lossy()
    );
    // Blank / whitespace-only is treated as unset, not as a shell
    // named "  " — an exported-but-empty NANOPI_SHELL is common.
    let bash = dir.path().join("bash").to_string_lossy().to_string();
    assert_eq!(resolve(Some("   ".into()), &path), bash);
    assert_eq!(resolve(Some("".into()), &path), bash);
}

/// A non-executable `bash` on PATH must not win. This is the Android
/// `/system/bin` case the mode check in `is_executable` guards.
#[test]
#[cfg(unix)]
fn non_executable_bash_is_skipped_for_sh() {
    let dir = crate::util::which::fake_path_dir(&["sh"]);
    std::fs::write(dir.path().join("bash"), b"not runnable\n").unwrap();
    let path = Some(dir.path().as_os_str().to_os_string());
    assert_eq!(
        resolve(None, &path),
        dir.path().join("sh").to_string_lossy()
    );
}

#[test]
fn posix_fallback_tracks_the_resolved_shell() {
    // bash resolves to a name ending in "bash"; anything else (sh,
    // mksh via sh, an explicit busybox path) counts as the fallback.
    assert_eq!(is_posix_fallback(), !shell_display().starts_with("bash"));
}
