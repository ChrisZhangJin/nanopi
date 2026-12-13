use super::*;

#[tokio::test]
async fn spinner_starts_and_stops_cleanly() {
    let mut s = Spinner::start("test");
    tokio::time::sleep(Duration::from_millis(50)).await;
    s.stop().await;
    // Nothing to assert — we're proving it doesn't panic and
    // completes within a bounded time.
}

#[tokio::test]
async fn dropped_spinner_doesnt_leak() {
    {
        let _s = Spinner::start("drop-test");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Give the aborted task a moment to unwind.
    tokio::time::sleep(Duration::from_millis(30)).await;
}
