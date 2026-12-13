//! Stderr notices that survive raw mode.
//!
//! While the TUI is up the terminal is in raw mode, where `\n` is a
//! LINE FEED and nothing else: the cursor drops one row and keeps its
//! column. A plain `eprintln!` from anywhere in the program therefore
//! staircases, each line starting where the previous one ended:
//!
//! ```text
//! [wasm:trace] events-plugin: observed input
//!                                           [wasm:trace] events-plugin: observed turn_start
//! ```
//!
//! Writing `\r\n` instead puts every line back at column 0. That is all
//! this module does, and it does it in one place because the writers
//! are scattered — plugin `host-log`, provider retry notices, hook
//! diagnostics, extension load warnings on `/new` — and each of them is
//! reachable both before the TUI starts (where `\n` is correct and a
//! stray `\r` is harmless) and while it is running.
//!
//! **And where the line goes** (T4.7). Writing a legible line into the
//! region ratatui manages only buys the user a flash: the next redraw
//! wipes it. So while the TUI owns the screen, `note` does not write to
//! stderr at all — it pushes onto a process-wide queue that the TUI
//! loop drains into scrollback via `insert_before`, which is the only
//! way anything reaches scrollback permanently.
//!
//! The queue is what makes this reachable from writers that have no
//! `Term` and no channel: `host-log` is a synchronous `func_wrap`
//! closure holding only `PluginState`, and a provider's retry notice
//! fires deep inside a spawned turn. Neither can be handed the
//! terminal. `wasm::notify` answered the same wall the same way, and
//! this is deliberately its twin — one sink, drained by whoever owns
//! the screen.
//!
//! Two cases the queue has to survive, both handled rather than
//! assumed away:
//!
//! - notices written between `setup_terminal` and the first tick, or
//!   after the loop exits — `teardown_terminal` flushes whatever is
//!   still queued to stderr once raw mode is off, so nothing is lost
//!   to a crash on the way up or down;
//! - a loop that stops draining (a turn that blocks the runtime) —
//!   the queue is capped at [`MAX_PENDING`] and drops the OLDEST, so a
//!   plugin logging in a loop cannot grow it without bound and the
//!   newest line, the one describing what is happening now, is the one
//!   kept.
//!
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

/// True while the terminal is in raw mode (the TUI owns the screen).
static RAW: AtomicBool = AtomicBool::new(false);

/// Called by the TUI on setup and teardown. Anything else reading this
/// is asking "will a bare \n staircase right now?".
pub fn set_raw_mode(on: bool) {
    RAW.store(on, Ordering::Relaxed);
}

pub fn is_raw_mode() -> bool {
    RAW.load(Ordering::Relaxed)
}

/// Write one notice to stderr, line-terminated correctly for whichever
/// mode the terminal is in. Embedded newlines are translated too — a
/// multi-line hook warning staircases just as readily as two separate
/// ones.
///
/// Failures are ignored, deliberately: this is a diagnostic path, and a
/// closed stderr (`nanopi … 2>&-`, or a pipe whose reader exited) must
/// not take down the run that was working. That is the same reason the
/// hook layer stopped propagating EPIPE.
pub fn note(msg: &str) {
    match destination(is_raw_mode()) {
        Destination::Queue => push(msg),
        Destination::Stderr => write_stderr(msg),
    }
}

/// Where one notice goes. Two variants, not a pair of flags: a notice
/// written to BOTH would be visible twice for the ~120ms between the
/// stderr write and the redraw that wipes it, and an enum makes that
/// state unrepresentable rather than merely discouraged. (It is also
/// the part of T4.7 a test cannot observe — libtest does not capture
/// a child-of-`std::io::stderr` write, so the type is the guard.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    /// The TUI owns the screen: queue for the loop to put in
    /// scrollback, which is the only way a line survives a redraw.
    Queue,
    /// Nobody is drawing; stderr is the user's screen.
    Stderr,
}

fn destination(raw: bool) -> Destination {
    if raw {
        Destination::Queue
    } else {
        Destination::Stderr
    }
}

/// The actual stderr write, still raw-mode aware because the teardown
/// flush runs with the flag already cleared while the terminal may not
/// have finished restoring.
fn write_stderr(msg: &str) {
    let mut err = std::io::stderr().lock();
    let _ = if is_raw_mode() {
        write!(err, "{}\r\n", crlf(msg))
    } else {
        writeln!(err, "{msg}")
    };
    let _ = err.flush();
}

/// Queued notices, oldest first, waiting for whoever owns the screen.
static PENDING: LazyLock<Mutex<VecDeque<String>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

/// How many notices may wait for a drain.
///
/// Generous, because the normal depth is one or two and the cap only
/// matters when the loop has stopped ticking — at which point the
/// question is not "how much history" but "does an unattended plugin
/// eat memory". 512 short lines is tens of kilobytes.
pub const MAX_PENDING: usize = 512;

fn push(msg: &str) {
    // A poisoned lock must not take down the run: a diagnostic path
    // that panics is worse than one that drops a line, which is the
    // same call `note` makes about a closed stderr.
    let Ok(mut q) = PENDING.lock() else { return };
    // Multi-line notices become multiple scrollback lines — the
    // drainer inserts one row per entry, and a `\n` inside one would
    // land in ratatui's buffer as a control char.
    for line in crlf(msg).replace("\r\n", "\n").split('\n') {
        if q.len() >= MAX_PENDING {
            q.pop_front();
            crate::diagnostics::emit(
                crate::diagnostics::Metric::NoticeDropped,
                crate::diagnostics::Label::None,
                crate::diagnostics::Numbers {
                    items: Some(1),
                    ..Default::default()
                },
            );
        }
        q.push_back(line.to_string());
    }
}

/// Take every queued notice. Called by the TUI loop each tick; empty
/// is the overwhelmingly common answer.
pub fn drain() -> Vec<String> {
    let Ok(mut q) = PENDING.lock() else {
        return Vec::new();
    };
    q.drain(..).collect()
}

/// Flush anything still queued straight to stderr.
///
/// Called at teardown, after raw mode is off: notices written before
/// the first tick or after the loop exits have no drainer, and losing
/// the last diagnostic before an exit is exactly when it matters.
pub fn flush_pending_to_stderr() {
    for line in drain() {
        write_stderr(&line);
    }
}

/// Every line break in `msg` as CRLF, whatever it started as. Normalize
/// existing CRLFs down to LF first — otherwise a caller that already
/// hand-wrote `\r\n` gets `\r\r\n`, which some terminals render as a
/// blank row.
fn crlf(msg: &str) -> String {
    msg.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// `eprintln!`, but raw-mode aware. Same formatting arguments.
#[macro_export]
macro_rules! note {
    ($($arg:tt)*) => {
        $crate::render::raw_tty::note(&format!($($arg)*))
    };
}

#[cfg(test)]
mod tests;
