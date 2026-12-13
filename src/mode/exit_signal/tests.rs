use super::*;

fn raise(sig: libc::c_int) {
    // SAFETY: a plain syscall on our own pid; a handler is installed.
    assert_eq!(unsafe { libc::kill(libc::getpid(), sig) }, 0);
}

/// One test, because the handlers are process-wide: a second test
/// raising a signal would wake this one's listeners too.
#[tokio::test]
async fn sigterm_and_sighup_map_to_shell_exit_codes() {
    let mut sigs = ExitSignals::install();
    assert_eq!(sigs.try_recv(), None, "nothing pending yet");

    raise(libc::SIGTERM);
    assert_eq!(sigs.recv().await, 143);
    assert_eq!(sigs.try_recv(), None, "one signal is delivered once");

    raise(libc::SIGHUP);
    assert_eq!(sigs.recv().await, 129);

    // Signals that arrive while the first is being acted on queue up:
    // this is what a second signal during shutdown looks like.
    raise(libc::SIGTERM);
    assert_eq!(sigs.recv().await, 143);
    raise(libc::SIGTERM);
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), sigs.recv())
            .await
            .ok(),
        Some(143)
    );
}
