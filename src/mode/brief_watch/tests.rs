use super::*;
use std::io::Write;

const TICK: Duration = Duration::from_millis(20);

fn tmp_brief(tag: &str) -> crate::ScratchPath {
    let p = crate::ScratchPath::file(&format!("nanopi-brief-watch-{tag}-"), "brief.md");
    let spec = brief::BriefSpec {
        task: "task".into(),
        ..Default::default()
    };
    std::fs::write(&p, brief::render_brief(&spec)).unwrap();
    p
}

fn texts(rx: &mut mpsc::Receiver<SteerMessage>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(SteerMessage::Steering { text }) = rx.try_recv() {
        out.push(text);
    }
    out
}

async fn settle() {
    tokio::time::sleep(TICK * 8).await;
}

/// Wait until `n` messages have arrived (or a generous deadline), then
/// give the watcher a few more ticks to send anything extra. A fixed
/// `settle()` alone is a race on a loaded machine: the watcher needs a
/// size change plus a stable poll, and a delayed tick makes it miss
/// the window. Waiting for the expected message instead of for a
/// duration keeps the "exactly n" assertions meaningful.
async fn collect(rx: &mut mpsc::Receiver<SteerMessage>, n: usize) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut out = Vec::new();
    while out.len() < n && tokio::time::Instant::now() < deadline {
        out.extend(texts(rx));
        if out.len() < n {
            tokio::time::sleep(TICK).await;
        }
    }
    settle().await;
    out.extend(texts(rx));
    out
}

#[tokio::test]
async fn initial_amendments_are_not_resent() {
    let p = tmp_brief("initial");
    brief::append_amendment(&p, 1, "old one").unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let h = spawn_brief_watcher(p.clone(), 1, tx, TICK);
    settle().await;
    assert!(texts(&mut rx).is_empty());
    drop(rx);
    h.await.unwrap();
}

#[tokio::test]
async fn appended_amendment_is_sent_exactly_once() {
    let p = tmp_brief("once");
    let (tx, mut rx) = mpsc::channel(8);
    let h = spawn_brief_watcher(p.clone(), 0, tx, TICK);
    settle().await;
    brief::append_amendment(&p, 1, "Also do X").unwrap();
    let got = collect(&mut rx, 1).await;
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].starts_with("Amendment 1 to your brief:"));
    assert!(got[0].contains("Also do X"));
    drop(rx);
    h.await.unwrap();
}

#[tokio::test]
async fn half_written_append_waits_until_complete() {
    let p = tmp_brief("torn");
    let (tx, mut rx) = mpsc::channel(8);
    let h = spawn_brief_watcher(p.clone(), 0, tx, TICK);
    settle().await;
    let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
    f.write_all(b"\n## Amendment 1\n\npartial").unwrap();
    settle().await;
    assert!(texts(&mut rx).is_empty(), "torn section must not be sent");
    f.write_all(b" rest\n").unwrap();
    let got = collect(&mut rx, 1).await;
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].contains("partial rest"));
    drop(rx);
    h.await.unwrap();
}

#[tokio::test]
async fn duplicates_ignored_and_order_ascending() {
    let p = tmp_brief("dups");
    let (tx, mut rx) = mpsc::channel(8);
    let h = spawn_brief_watcher(p.clone(), 0, tx, TICK);
    settle().await;
    brief::append_amendment(&p, 1, "one").unwrap();
    brief::append_amendment(&p, 2, "two").unwrap();
    let mut got = collect(&mut rx, 2).await;
    brief::append_amendment(&p, 2, "two again").unwrap();
    settle().await;
    settle().await;
    got.extend(texts(&mut rx));
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].contains("one") && got[1].contains("two"));
    drop(rx);
    h.await.unwrap();
}

#[tokio::test]
async fn watcher_stops_when_receiver_dropped() {
    let p = tmp_brief("stop");
    let (tx, rx) = mpsc::channel(8);
    let h = spawn_brief_watcher(p.to_path_buf(), 0, tx, TICK);
    drop(rx);
    tokio::time::timeout(Duration::from_secs(2), h)
        .await
        .expect("watcher must exit")
        .unwrap();
}
