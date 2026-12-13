//! Shared worker timeline: event model, writer, reader and reducer (design §1).
//!
//! One `timeline.jsonl` per worker archive directory, always on for workers
//! (a non-worker process pays one `OnceLock` check per call and allocates
//! nothing). Lines carry **fixed enums, numbers and random ids only** — no
//! prompt, reply, command, path, provider text, host or upstream call id can
//! be expressed by these types, so none can reach disk through this module
//! (design §1.2, §7).
//!
//! # API for hook points
//!
//! Producers in the worker process use the module-level functions; they are
//! no-ops outside a worker (`NANOPI_WORKER_DIR` unset).
//!
//! | Function | Hook point |
//! |---|---|
//! | [`boot()`] | once per worker process start, after the prompts are built |
//! | [`span()`] + [`SpanGuard::end`] | any begin/end pair below |
//! | [`complete()`] | a span that is only known afterwards (`from_mono`) |
//! | [`progress()`] | long spans: bash output growth, body bytes, job output |
//! | [`span_tool()`] | the same, for `tool` / `exec` / `job` spans (tool enum) |
//! | [`recovered()`] | adapter, when a retried request finally succeeded |
//! | [`RequestIds`] (`next`, `ids`, `retry`) | the adapter's per-request / per-attempt keys |
//! | [`next_req()`] / [`next_turn()`] / [`next_batch()`] / [`next_call()`] | id allocation for the hooks below |
//! | [`set_call_base()`] | a child that resumes an existing transcript (`call` continues above it) |
//!
//! Span hook points (`Phase` in parentheses):
//!
//! | Hook location | Call |
//! |---|---|
//! | `agent::loop_::Agent::run_turn` / `run_turn_inner` | `span(Phase::Turn, ids)` |
//! | `provider::{anthropic,openai}` request loop, after the `HttpHeaders` child span opens | `span(Phase::Headers, ids{req, try_, ..})` |
//! | same, after headers are handed to the body reader | `span(Phase::Body, ids)` + `progress()` on bytes |
//! | same, inside `provider::retry::backoff` sleep | `span(Phase::RetryWait, ids)` with `wait_ms` |
//! | same, when a retried request succeeds | `recovered(req, try_)` |
//! | `agent::loop_::run_one_tool` (`ToolExecute` inner) | `span(Phase::Tool, ids{call, batch, ..})`, `span(Phase::Exec, ..)` inside |
//! | `agent::loop_::Agent::maybe_compact` (only when it actually compacts) | `span(Phase::Compact, ids)` |
//! | `tool::agent` supervisor lifecycle (`WorkerClock`, spawn, wait, merge) | [`TimelineWriter::for_dir`] + `span(Phase::{Queue,Startup,Merge,Verify})`, [`TimelineWriter::begin_run`], [`TimelineWriter::proc_start`], [`TimelineWriter::proc_exit`], [`TimelineWriter::end_run`] |
//! | `mode::worker_pause` (from `pause.ack` to resume/exit) | `span(Phase::Pause, ..)` on the child writer, or `for_dir` writer |
//! | `JobManager` (design §6.7) | `span(Phase::Job, ids{job, corr, ..})`, `job_*` tool spans share `corr` |
//!
//! Readers/reducers (supervisor, TUI) use [`TimelineReader`], [`aggregate`],
//! [`live_view`] and [`summary`]. Nothing here calls into the UI and nothing
//! in the UI is required for the writer to work.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::agent::worker_events::DIR_ENV;
use crate::provider::Cause;

/// Schema version of `TimelineLine`. A breaking change bumps it; readers
/// skip lines from unknown versions instead of failing.
pub const VERSION: u8 = 1;
/// Appended journal inside the worker directory.
pub const FILE: &str = "timeline.jsonl";
/// Short-lived live snapshot (replaced, never a history).
pub const LIVE_FILE: &str = "timeline.live";
/// Terminal summary cache, rebuilt when its source stamp does not match.
pub const SUMMARY_FILE: &str = "timeline-summary.json";
/// Sidecar used to serialise appends from several writers.
pub const LOCK: &str = ".timeline.lock";
/// Identity hand-off: the child process adopts the `proc` id the supervisor
/// recorded as `proc_start.target_proc`, so its lines are attributed to the
/// dispatch (design §1.2). Set on the child's command, never inherited from a
/// grandparent (the supervisor always overwrites it).
pub const PROC_ENV: &str = "NANOPI_TIMELINE_PROC";
/// Identity hand-off: the child adopts the supervisor's `dispatch` id, so its
/// lines carry the same execution id. Same rules as [`PROC_ENV`].
pub const DISPATCH_ENV: &str = "NANOPI_TIMELINE_DISPATCH";

/// Bounded producer queue: producers `try_send` and never block.
const QUEUE: usize = 1024;
/// Hard per-line limit; longer lines are dropped, never truncated mid-JSON.
pub const MAX_LINE: usize = 2048;
/// Soft budget: past this the writer stops `progress` samples and low
/// priority `begin` lines (design §1.4).
pub const SOFT_CAP: u64 = 18 * 1024 * 1024;
/// Hard budget for one worker's journal.
pub const HARD_CAP: u64 = 20 * 1024 * 1024;
/// Tail space kept for `cap_reached`, terminal records and the summary.
const RESERVE: u64 = 64 * 1024;

/// Journal budgets. The defaults are the design's 18/20 MiB; tests use small
/// values so the cap behaviour is exercised without writing 18 MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub soft: u64,
    pub hard: u64,
    pub reserve: u64,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            soft: SOFT_CAP,
            hard: HARD_CAP,
            reserve: RESERVE,
        }
    }
}
/// Minimum spacing between two `progress` lines of the same span.
pub const PROGRESS_INTERVAL_MS: u64 = 30_000;
/// `timeline.live` is republished at most this often.
const LIVE_INTERVAL: Duration = Duration::from_millis(1000);
/// Heartbeat refresh even when nothing changed.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// Active spans kept in the live snapshot.
const LIVE_SPANS: usize = 32;
/// Serialised live snapshot budget.
const LIVE_BYTES: usize = 4096;
/// Summary cache budget.
pub const SUMMARY_MAX: usize = 16 * 1024;

mod aggregate;
mod cache;
mod live;
mod model;
mod producer;
mod reader;
mod spans;
#[cfg(test)]
mod tests;
mod types;
mod writer;
mod writer_loop;

pub use aggregate::*;
pub use cache::*;
pub use live::*;
pub use model::*;
pub use producer::*;
pub use reader::*;
pub use spans::*;
pub use types::*;
pub use writer::*;
pub use writer_loop::*;
