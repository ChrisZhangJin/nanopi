//! Brief amendment watcher (RT-09, D-10).
//!
//! Polls a child's brief file and forwards each new `## Amendment N`
//! section as a [`SteerMessage::Steering`]. The agent loop drains the
//! steer channel only at iteration boundaries, so an amendment is never
//! injected in the middle of a tool call.
//!
//! Torn-read guard (T-01-15): the file is only parsed once its size is
//! unchanged across two consecutive polls, and an unterminated final
//! section is dropped (`parse_amendments_with(.., false)`).

use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::agent::brief;
use crate::event::SteerMessage;

/// Spawn the watcher. `initial_last` is the highest amendment number
/// already folded into the initial task; those are never re-sent.
/// The task exits when the receiving side of `tx` is dropped.
pub fn spawn_brief_watcher(
    path: PathBuf,
    initial_last: u32,
    tx: mpsc::Sender<SteerMessage>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last = initial_last;
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut prev_size: Option<u64> = None;
        let mut processed_size: Option<u64> = None;
        loop {
            ticker.tick().await;
            if tx.is_closed() {
                return;
            }
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                prev_size = None;
                continue;
            };
            let size = meta.len();
            if prev_size != Some(size) {
                // Changed (or first sighting): wait for a stable poll.
                prev_size = Some(size);
                continue;
            }
            if processed_size == Some(size) {
                continue;
            }
            let Ok(content) = tokio::fs::read_to_string(&path).await else {
                continue;
            };
            processed_size = Some(size);
            let mut items = brief::parse_amendments_with(&content, false);
            items.sort_by_key(|(n, _)| *n);
            for (n, text) in items {
                if n <= last {
                    continue;
                }
                last = n;
                let msg = SteerMessage::Steering {
                    text: format!("Amendment {n} to your brief:\n\n{text}"),
                };
                if tx.send(msg).await.is_err() {
                    return;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests;
