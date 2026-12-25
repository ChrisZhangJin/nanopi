//! Watch sidecar core: background pollers that notice new work without
//! spending a single token (design: `docs/design/watch-sidecar.md`).
//!
//! Each `[[watch]]` entry is one shell command polled on an interval. A
//! successful poll prints the contract line `{"count":N,"keys":["id",..]}`
//! (the shape of `wb inbox --watch`; `keys` is optional, at most 1000
//! strings or integers matching `[A-Za-z0-9_.:-]{1,64}`). The sidecar
//! **never** acks or consumes anything and **never** puts remote content
//! in front of the model: a notice is the user's `notify` template with
//! only `{count}`, `{new}` and `{name}` filled in from integers we parsed
//! ourselves, behind a fixed `[watch <name>] ` prefix.
//!
//! This module is standalone: it knows nothing about the TUI. The TUI step
//! wires it in.
//!
//! # API
//!
//! ```text
//! let (set, mut rx) = WatchSet::start(&cfg.watch, &cwd);   // needs a tokio runtime
//! while let Ok(ev) = rx.try_recv() { ... }                 // drain in the ticker
//! set.pause("name") / set.resume("name") / set.run_now("name")   // "all" works for pause/resume
//! set.reset_dedup();                                       // /new, session switch
//! set.status() -> Vec<WatchStatus>                         // /watch list, status badge
//! set.shutdown();                                          // EVERY exit path
//! ```
//!
//! * [`WatchSet::start`] spawns one tokio task per enabled watch and polls
//!   once immediately, then every `interval` counted from the END of the
//!   previous poll (so polls never overlap). [`WatchSet::start_with`] takes
//!   already-resolved [`WatchSpec`]s and [`WatchOptions`] (tests, odd
//!   limits).
//! * Events arrive on an unbounded channel. Unbounded is safe: notices are
//!   capped per hour, failures stop at the auto-pause, throttling is
//!   reported once per transition.
//!   - [`WatchEvent::Notice`] `{name, text, new, count, template, command, keys, more}`: queue
//!     it; `text` is the ready-to-send turn text. Dedup state is already
//!     committed when this is emitted (design §6.5).
//!   - [`WatchEvent::Failed`]: one failed poll (dim line only, never the
//!     session). [`WatchEvent::Paused`]: auto-paused after repeated
//!     failures; `resume` brings it back. [`WatchEvent::Throttled`]: a
//!     notice was held back by cooldown / hourly cap / global cap; the
//!     keys stay un-notified and fire once the limit lifts.
//! * [`PendingNotices`] is the "at most one undelivered notice per watch"
//!   queue (design §6.4): `push` coalesces a new notice into the waiting
//!   one (counts add up, text is re-rendered), `pop` hands the next one to
//!   the turn starter.
//! * [`WatchStatus`] carries, among others, `notified_pending` (keys
//!   already notified that the command still lists, design §12.3) and
//!   `notices_last_hour`.
//! * [`WatchSet::shutdown`] is **mandatory** on every exit path: a spawned
//!   task is not dropped when the TUI exits and `process::exit` drops
//!   nothing, so `kill_on_drop` alone would leave the command (its own
//!   process group) running. It marks the set closed (no new spawns),
//!   SIGKILLs the process group of every running poll, then aborts every
//!   task. `Drop` calls it too. Not blocking; idempotent.
//!
//! Limits (user decision Q7, overriding the design's per-session total):
//! `cooldown` between notices, `max_notices_per_hour` per watch over a
//! rolling hour (default 20) and a global cap over all watches (default
//! 60/hour). Failures back off as `interval × 2^min(failures,4)` (never
//! past 10 minutes, but never below `interval`), auto-pause after 5
//! consecutive failures, 3 for spawn failures.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::config::WatchConfig;

/// Largest stdout accepted from a poll; more fails the poll.
pub const STDOUT_CAP: usize = 64 * 1024;
/// Only the end of stderr is kept (status display only, never the session).
pub const STDERR_KEEP: usize = 2 * 1024;
/// Most keys in one poll (`wb inbox --watch` truncates to the same).
pub const MAX_KEYS: usize = 1000;
const MAX_KEY_LEN: usize = 64;
/// SIGTERM → SIGKILL grace on timeout (same as `JobManager`).
pub const KILL_GRACE: Duration = Duration::from_secs(3);
/// Backoff never exceeds this (or `interval`, whichever is larger).
pub const BACKOFF_CAP: Duration = Duration::from_secs(600);
/// Consecutive failed polls that auto-pause a watch.
pub const PAUSE_AFTER_FAILURES: u32 = 5;
/// Consecutive spawn failures that auto-pause (a config-level error).
pub const PAUSE_AFTER_SPAWN_FAILURES: u32 = 3;
/// Global cap on notices across all watches per rolling hour.
pub const GLOBAL_MAX_PER_HOUR: usize = 60;
const WINDOW: Duration = Duration::from_secs(3600);
const LABEL_MAX_CHARS: usize = 60;
const ERROR_MAX_CHARS: usize = 200;
const STDERR_SETTLE: Duration = Duration::from_millis(200);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Output contract
// ---------------------------------------------------------------------------

/// One parsed poll result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Poll {
    pub count: u64,
    /// `None` when the command printed no `keys` (count-only dedup).
    pub keys: Option<Vec<String>>,
}

/// Why stdout did not satisfy the contract. Messages are fixed text:
/// remote content is never echoed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn perr(msg: &str) -> ParseError {
    ParseError(msg.to_owned())
}

fn key_ok(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= MAX_KEY_LEN
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

/// Parse a poll's stdout. Only `count` and `keys` are read; every other
/// field is ignored.
pub fn parse_output(stdout: &[u8]) -> Result<Poll, ParseError> {
    if stdout.len() > STDOUT_CAP {
        return Err(perr("stdout exceeds 64 KiB"));
    }
    let value: serde_json::Value =
        serde_json::from_slice(stdout).map_err(|_| perr("stdout is not valid JSON"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| perr("stdout is not a JSON object"))?;
    let count = obj
        .get("count")
        .ok_or_else(|| perr("missing `count`"))?
        .as_u64()
        .ok_or_else(|| perr("`count` must be a non-negative integer"))?;
    let keys = match obj.get("keys") {
        None => None,
        Some(serde_json::Value::Array(items)) => {
            if items.len() > MAX_KEYS {
                return Err(perr("more than 1000 keys"));
            }
            let mut seen = HashSet::new();
            let mut keys = Vec::with_capacity(items.len());
            for item in items {
                let key = match item {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) if n.is_u64() || n.is_i64() => n.to_string(),
                    _ => return Err(perr("a key is neither a string nor an integer")),
                };
                if !key_ok(&key) {
                    return Err(perr("a key is empty, too long or has forbidden characters"));
                }
                if seen.insert(key.clone()) {
                    keys.push(key);
                }
            }
            Some(keys)
        }
        Some(_) => return Err(perr("`keys` must be an array")),
    };
    Ok(Poll { count, keys })
}

// ---------------------------------------------------------------------------
// Notice rendering
// ---------------------------------------------------------------------------

const PLACEHOLDERS: [&str; 3] = ["{count}", "{new}", "{name}"];

/// Config-time template check: only `{count}`, `{new}`, `{name}`.
pub fn validate_template(template: &str) -> Result<(), String> {
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        let tail = &rest[i..];
        match PLACEHOLDERS.iter().find(|p| tail.starts_with(**p)) {
            Some(p) => rest = &tail[p.len()..],
            None => {
                let end = tail.find('}').map_or(tail.len().min(16), |e| e + 1);
                let shown: String = tail[..end].chars().take(24).collect();
                return Err(format!(
                    "unknown placeholder `{shown}` (only {{count}}, {{new}}, {{name}} are allowed)"
                ));
            }
        }
    }
    Ok(())
}

/// Notice guidance when the config has no `instructions` / `notify`.
pub const DEFAULT_GUIDANCE: &str = "The poll only counts items; it never claims or acknowledges them. Use the tool or CLI that manages this source to inspect and take the items, then handle them. If it is unclear how, stop and report what you found.";

/// Most keys a notice lists; the rest is a `(+N more)` total.
pub const NOTICE_MAX_KEYS: usize = 20;

/// Longest command text shown in a notice.
const COMMAND_SHOWN_MAX_CHARS: usize = 200;

/// The configured command as a notice shows it: whitespace collapsed,
/// control characters dropped, literal secrets redacted, backticks
/// replaced (the notice wraps it in backticks), cut to 200 chars.
pub fn command_shown(command: &str) -> String {
    clean(command, COMMAND_SHOWN_MAX_CHARS).replace('`', "'")
}

/// `template` with the three placeholders replaced in a single pass. The
/// inputs are the configured name and two integers.
pub fn render_guidance(name: &str, template: &str, count: u64, new: usize) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(p) = PLACEHOLDERS.iter().find(|p| tail.starts_with(**p)) {
            match *p {
                "{count}" => out.push_str(&count.to_string()),
                "{new}" => out.push_str(&new.to_string()),
                _ => out.push_str(name),
            }
            rest = &tail[p.len()..];
        } else {
            // Unreachable for validated templates; keep it literal.
            out.push('{');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Everything a notice is made of. Every field is either configuration
/// (trusted, `command` already through [`command_shown`]) or an integer /
/// validated key that [`parse_output`] produced; nothing else the polled
/// command printed can get in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeFacts<'a> {
    pub name: &'a str,
    pub command: &'a str,
    /// `instructions` / `notify` template; `None` = [`DEFAULT_GUIDANCE`].
    pub guidance: Option<&'a str>,
    pub count: u64,
    pub new: usize,
    /// First-seen order, at most [`NOTICE_MAX_KEYS`].
    pub keys: &'a [String],
    /// Keys beyond `keys`.
    pub more: usize,
}

/// The turn text for a notice:
///
/// ```text
/// [watch <name>] <new> new item(s), <count> pending, from `<command>`.
/// New keys: k1, k2 (+N more)          <- omitted in count-only mode
/// <guidance>
/// ```
pub fn build_notice(f: &NoticeFacts<'_>) -> String {
    let mut out = format!(
        "[watch {}] {} new item(s), {} pending, from `{}`.\n",
        f.name, f.new, f.count, f.command
    );
    if !f.keys.is_empty() {
        out.push_str("New keys: ");
        out.push_str(&f.keys.join(", "));
        if f.more > 0 {
            out.push_str(&format!(" (+{} more)", f.more));
        }
        out.push('\n');
    }
    match f.guidance {
        Some(t) => out.push_str(&render_guidance(f.name, t, f.count, f.new)),
        None => out.push_str(DEFAULT_GUIDANCE),
    }
    out
}

// ---------------------------------------------------------------------------
// Dedup
// ---------------------------------------------------------------------------

/// Per-session memory of what was already notified (design §5.2). Never
/// acks anything; only remembers.
#[derive(Debug, Default)]
pub(crate) struct Dedup {
    notified: HashSet<String>,
    last_count: u64,
    keys_mode: bool,
}

/// What a poll would notify, before it is committed. A notice held back by
/// a limit is simply not committed, so it re-appears on the next poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    pub new_keys: Vec<String>,
    pub new: usize,
}

impl Dedup {
    /// Keys no longer listed are forgotten (acked elsewhere), so an id that
    /// comes back counts as new work. Count-only mode lowers `last_count`
    /// when the count falls.
    pub fn plan(&mut self, poll: &Poll) -> Plan {
        match &poll.keys {
            Some(keys) => {
                self.keys_mode = true;
                let present: HashSet<&str> = keys.iter().map(String::as_str).collect();
                self.notified.retain(|k| present.contains(k.as_str()));
                let new_keys: Vec<String> = keys
                    .iter()
                    .filter(|k| !self.notified.contains(*k))
                    .cloned()
                    .collect();
                Plan {
                    new: new_keys.len(),
                    new_keys,
                }
            }
            None => {
                self.keys_mode = false;
                self.notified.clear();
                if poll.count < self.last_count {
                    self.last_count = poll.count;
                }
                Plan {
                    new_keys: Vec::new(),
                    new: usize::try_from(poll.count - self.last_count).unwrap_or(usize::MAX),
                }
            }
        }
    }

    pub fn commit(&mut self, plan: Plan, poll: &Poll) {
        if poll.keys.is_some() {
            self.notified.extend(plan.new_keys);
        } else {
            self.last_count = poll.count;
        }
    }

    /// Notified keys the command still lists (design §12.3).
    pub fn pending(&self) -> usize {
        if self.keys_mode {
            self.notified.len()
        } else {
            usize::try_from(self.last_count).unwrap_or(usize::MAX)
        }
    }

    pub fn reset(&mut self) {
        self.notified.clear();
        self.last_count = 0;
    }
}

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

/// Why a notice was held back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Throttle {
    Cooldown { retry_in: Duration },
    HourlyCap { retry_in: Duration },
    GlobalCap { retry_in: Duration },
}

impl Throttle {
    fn same_kind(&self, other: &Throttle) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl std::fmt::Display for Throttle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (what, d) = match self {
            Throttle::Cooldown { retry_in } => ("cooldown", retry_in),
            Throttle::HourlyCap { retry_in } => ("hourly notice cap", retry_in),
            Throttle::GlobalCap { retry_in } => ("global notice cap", retry_in),
        };
        write!(f, "{what}, next notice in {}s", d.as_secs().max(1))
    }
}

/// Rolling-window counter shared by the per-watch and global caps.
#[derive(Debug, Default)]
struct Window(VecDeque<Instant>);

impl Window {
    fn prune(&mut self, now: Instant) {
        while self
            .0
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= WINDOW)
        {
            self.0.pop_front();
        }
    }

    fn len(&mut self, now: Instant) -> usize {
        self.prune(now);
        self.0.len()
    }

    /// Time until the oldest entry leaves the window.
    fn retry_in(&self, now: Instant) -> Duration {
        self.0
            .front()
            .map(|t| (*t + WINDOW).saturating_duration_since(now))
            .unwrap_or_default()
    }
}

/// Per-watch cooldown + rolling hourly cap.
#[derive(Debug)]
pub(crate) struct NoticeLimiter {
    cooldown: Duration,
    max_per_hour: u32,
    window: Window,
    last: Option<Instant>,
}

impl NoticeLimiter {
    pub fn new(cooldown: Duration, max_per_hour: u32) -> Self {
        Self {
            cooldown,
            max_per_hour,
            window: Window::default(),
            last: None,
        }
    }

    pub fn check(&mut self, now: Instant) -> Result<(), Throttle> {
        if let Some(last) = self.last {
            let since = now.saturating_duration_since(last);
            if since < self.cooldown {
                return Err(Throttle::Cooldown {
                    retry_in: self.cooldown - since,
                });
            }
        }
        if self.window.len(now) >= self.max_per_hour as usize {
            return Err(Throttle::HourlyCap {
                retry_in: self.window.retry_in(now),
            });
        }
        Ok(())
    }

    pub fn record(&mut self, now: Instant) {
        self.last = Some(now);
        self.window.0.push_back(now);
    }

    pub fn in_window(&mut self, now: Instant) -> usize {
        self.window.len(now)
    }
}

/// Cap across all watches.
#[derive(Debug)]
pub(crate) struct GlobalCap {
    max: usize,
    window: Window,
}

impl GlobalCap {
    pub fn new(max: usize) -> Self {
        Self {
            max,
            window: Window::default(),
        }
    }

    pub fn check(&mut self, now: Instant) -> Result<(), Throttle> {
        if self.window.len(now) >= self.max {
            return Err(Throttle::GlobalCap {
                retry_in: self.window.retry_in(now),
            });
        }
        Ok(())
    }

    pub fn record(&mut self, now: Instant) {
        self.window.0.push_back(now);
    }
}

// ---------------------------------------------------------------------------
// Backoff
// ---------------------------------------------------------------------------

/// Delay before the next poll: `interval × 2^min(failures, 4)`, capped at
/// 10 minutes — but never below `interval` itself (an hourly watch must
/// not poll faster because it is failing).
pub fn backoff_delay(interval: Duration, failures: u32) -> Duration {
    let scaled = interval.saturating_mul(1u32 << failures.min(4));
    scaled.min(BACKOFF_CAP.max(interval))
}

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// One watch with every duration resolved. [`WatchConfig`] converts into
/// it; tests build it directly to use sub-second timings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchSpec {
    pub name: String,
    pub command: String,
    pub interval: Duration,
    pub timeout: Duration,
    /// Guidance template (`instructions`, else `notify`); `None` = default.
    pub guidance: Option<String>,
    pub cooldown: Duration,
    pub max_notices_per_hour: u32,
    pub enabled: bool,
}

impl From<&WatchConfig> for WatchSpec {
    fn from(c: &WatchConfig) -> Self {
        Self {
            name: c.name.clone(),
            command: c.command.clone(),
            interval: c.interval(),
            timeout: c.timeout(),
            guidance: c.guidance().map(str::to_owned),
            cooldown: c.cooldown(),
            max_notices_per_hour: c.max_notices_per_hour(),
            enabled: c.enabled(),
        }
    }
}

/// Knobs that are not per-watch.
#[derive(Debug, Clone)]
pub struct WatchOptions {
    /// Notices per rolling hour across all watches.
    pub global_max_per_hour: usize,
    /// SIGTERM → SIGKILL grace when a poll times out.
    pub kill_grace: Duration,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            global_max_per_hour: GLOBAL_MAX_PER_HOUR,
            kill_grace: KILL_GRACE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    Manual,
    /// 5 consecutive failed polls.
    Failures,
    /// 3 consecutive spawn failures.
    SpawnFailures,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// New work was noticed. `text` is ready to become a turn; the other
    /// fields let [`PendingNotices`] re-render a coalesced notice.
    Notice {
        name: String,
        text: String,
        new: usize,
        count: u64,
        /// Guidance template; `None` = the default line.
        template: Option<String>,
        /// Redacted command text ([`command_shown`]).
        command: String,
        /// New keys, first-seen order, at most [`NOTICE_MAX_KEYS`].
        keys: Vec<String>,
        /// New keys beyond `keys`.
        more: usize,
    },
    /// One poll failed. `error` is sanitized and shown to the user only.
    Failed {
        name: String,
        failures: u32,
        error: String,
        retry_in: Duration,
    },
    /// The watch paused itself; `/watch resume` restarts it.
    Paused {
        name: String,
        reason: PauseReason,
        failures: u32,
        detail: String,
    },
    /// A notice is being held back by a limit (sent once per transition).
    Throttled { name: String, throttle: Throttle },
}

impl WatchEvent {
    pub fn name(&self) -> &str {
        match self {
            WatchEvent::Notice { name, .. }
            | WatchEvent::Failed { name, .. }
            | WatchEvent::Paused { name, .. }
            | WatchEvent::Throttled { name, .. } => name,
        }
    }

    /// One dim line for the transcript chrome (never the model).
    pub fn describe(&self) -> String {
        match self {
            WatchEvent::Notice { name, new, .. } => format!("◉ watch {name}: {new} new"),
            WatchEvent::Failed {
                name,
                failures,
                error,
                ..
            } => format!("watch {name} poll failed ({failures}): {error}"),
            WatchEvent::Paused {
                name,
                failures,
                detail,
                reason,
            } => match reason {
                PauseReason::Manual => format!("watch {name} paused"),
                PauseReason::Failures => {
                    format!("watch {name} paused after {failures} failures: {detail}")
                }
                PauseReason::SpawnFailures => {
                    format!("watch {name} paused after {failures} spawn failures: {detail}")
                }
            },
            WatchEvent::Throttled { name, throttle } => {
                format!("watch {name} notice held: {throttle}")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Disabled,
    /// Waiting for the next interval.
    Idle,
    /// A command is running right now.
    Polling,
    /// Waiting out a failure backoff.
    Backoff,
    Paused(PauseReason),
}

/// Snapshot for `/watch` and the status badge.
#[derive(Debug, Clone)]
pub struct WatchStatus {
    pub name: String,
    /// Redacted, one line, ≤60 chars. Never shown to the model.
    pub command_label: String,
    pub state: RunState,
    pub interval: Duration,
    pub last_poll_ago: Option<Duration>,
    pub last_duration: Option<Duration>,
    /// `count` from the last successful poll.
    pub last_count: Option<u64>,
    /// Keys already notified that the command still lists (design §12.3).
    pub notified_pending: usize,
    pub notices_last_hour: usize,
    pub max_notices_per_hour: u32,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub throttled: Option<Throttle>,
}

/// At most one undelivered notice per watch (design §6.4). Notices that
/// arrive before the previous one is taken (a turn is running) are merged: `new`
/// adds up, `count` and the template are the latest, new keys are merged
/// without duplicates (cap 20, the rest counted in `more`), the text is
/// re-rendered.
#[derive(Debug, Default)]
pub struct PendingNotices {
    items: VecDeque<PendingNotice>,
    /// Notices [`pop`](Self::pop) handed out, until the turn each
    /// started claims it ([`take_staged_for`](Self::take_staged_for)). The
    /// pick only returns text; the turn starter needs the name and the
    /// count for the dim line and the unattended mark.
    staged: Vec<PendingNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingNotice {
    pub name: String,
    pub template: Option<String>,
    pub command: String,
    pub new: usize,
    pub count: u64,
    pub keys: Vec<String>,
    pub more: usize,
}

impl PendingNotice {
    pub fn text(&self) -> String {
        build_notice(&NoticeFacts {
            name: &self.name,
            command: &self.command,
            guidance: self.template.as_deref(),
            count: self.count,
            new: self.new,
            keys: &self.keys,
            more: self.more,
        })
    }
}

impl PendingNotices {
    /// Queue a [`WatchEvent::Notice`]; other events are ignored. Returns
    /// whether it was merged into an existing entry.
    pub fn push(&mut self, event: &WatchEvent) -> bool {
        let WatchEvent::Notice {
            name,
            new,
            count,
            template,
            command,
            keys,
            more,
            ..
        } = event
        else {
            return false;
        };
        if let Some(p) = self.items.iter_mut().find(|p| &p.name == name) {
            p.new = p.new.saturating_add(*new);
            p.count = *count;
            p.template.clone_from(template);
            p.command.clone_from(command);
            p.more = p.more.saturating_add(*more);
            for k in keys {
                if p.keys.contains(k) {
                    continue;
                }
                if p.keys.len() < NOTICE_MAX_KEYS {
                    p.keys.push(k.clone());
                } else {
                    p.more = p.more.saturating_add(1);
                }
            }
            return true;
        }
        self.items.push_back(PendingNotice {
            name: name.clone(),
            template: template.clone(),
            command: command.clone(),
            new: *new,
            count: *count,
            keys: keys.clone(),
            more: *more,
        });
        false
    }

    /// Next notice, in arrival order. Also stages it for
    /// [`take_staged_for`](Self::take_staged_for).
    pub fn pop(&mut self) -> Option<PendingNotice> {
        let n = self.items.pop_front()?;
        // Bounded: a notice whose turn never starts must not pile up.
        if self.staged.len() >= 32 {
            self.staged.remove(0);
        }
        self.staged.push(n.clone());
        Some(n)
    }

    /// Claim the staged notice when `turn_text` is exactly its text, i.e.
    /// the turn that is starting is the one this notice caused. Any other
    /// text leaves the stage alone (the notice may still be waiting out a
    /// compaction in the turn queue).
    pub fn take_staged_for(&mut self, turn_text: &str) -> Option<PendingNotice> {
        let i = self.staged.iter().position(|n| n.text() == turn_text)?;
        Some(self.staged.remove(i))
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Names of the watches with an undelivered notice (`/watch` list).
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.items.iter().map(|p| p.name.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.staged.clear();
    }
}

// ---------------------------------------------------------------------------
// Start-up selection (trust and switches)
// ---------------------------------------------------------------------------

/// Which `[[watch]]` entries a session runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchPlan {
    pub configs: Vec<WatchConfig>,
    /// Project-layer entries left out because the project is not trusted.
    pub ignored_project: usize,
}

/// Global entries always; project entries only when `project_trusted`
/// (design §4). `disabled` (`--no-watch`, `--no-hooks`, `-p`, worker
/// modes) selects nothing and reports nothing.
pub fn plan_configs(
    global: &[WatchConfig],
    project: &[WatchConfig],
    project_trusted: bool,
    disabled: bool,
) -> WatchPlan {
    if disabled {
        return WatchPlan::default();
    }
    let mut configs = global.to_vec();
    let mut ignored_project = 0;
    if project_trusted {
        configs.extend(project.iter().cloned());
    } else {
        ignored_project = project.len();
    }
    WatchPlan {
        configs,
        ignored_project,
    }
}

/// The one line printed when project watches are skipped.
pub fn ignored_project_message(n: usize) -> String {
    format!("ignored {n} project [[watch]] (project not trusted; run with -a)")
}

// ---------------------------------------------------------------------------
// Per-watch state machine (pure: no I/O, time is passed in)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailKind {
    Spawn,
    Other,
}

pub(crate) struct Core {
    spec: WatchSpec,
    dedup: Dedup,
    limiter: NoticeLimiter,
    failures: u32,
    spawn_failures: u32,
    paused: Option<PauseReason>,
    run_now: bool,
    polling: bool,
    last_poll: Option<Instant>,
    last_duration: Option<Duration>,
    last_count: Option<u64>,
    last_error: Option<String>,
    throttled: Option<Throttle>,
}

impl Core {
    pub fn new(spec: WatchSpec) -> Self {
        let limiter = NoticeLimiter::new(spec.cooldown, spec.max_notices_per_hour);
        Self {
            spec,
            dedup: Dedup::default(),
            limiter,
            failures: 0,
            spawn_failures: 0,
            paused: None,
            run_now: false,
            polling: false,
            last_poll: None,
            last_duration: None,
            last_count: None,
            last_error: None,
            throttled: None,
        }
    }

    /// A parsed, successful poll. `forced` = started by `run_now`.
    pub fn on_success(
        &mut self,
        poll: Poll,
        now: Instant,
        global: &mut GlobalCap,
        forced: bool,
    ) -> Vec<WatchEvent> {
        self.failures = 0;
        self.spawn_failures = 0;
        self.last_error = None;
        // Paused meanwhile: the answer is stale by intent; drop it.
        if self.paused.is_some() && !forced {
            return Vec::new();
        }
        self.last_count = Some(poll.count);
        let plan = self.dedup.plan(&poll);
        let mut events = Vec::new();
        if plan.new == 0 {
            self.throttled = None;
            return events;
        }
        let verdict = self.limiter.check(now).and_then(|()| global.check(now));
        match verdict {
            Ok(()) => {
                self.limiter.record(now);
                global.record(now);
                let new = plan.new;
                let keys: Vec<String> = plan
                    .new_keys
                    .iter()
                    .take(NOTICE_MAX_KEYS)
                    .cloned()
                    .collect();
                let more = plan.new_keys.len().saturating_sub(keys.len());
                self.dedup.commit(plan, &poll);
                self.throttled = None;
                let command = command_shown(&self.spec.command);
                let text = build_notice(&NoticeFacts {
                    name: &self.spec.name,
                    command: &command,
                    guidance: self.spec.guidance.as_deref(),
                    count: poll.count,
                    new,
                    keys: &keys,
                    more,
                });
                events.push(WatchEvent::Notice {
                    name: self.spec.name.clone(),
                    text,
                    new,
                    count: poll.count,
                    template: self.spec.guidance.clone(),
                    command,
                    keys,
                    more,
                });
            }
            Err(t) => {
                // Not committed: the keys are noticed again after the limit.
                let changed = self.throttled.is_none_or(|old| !old.same_kind(&t));
                self.throttled = Some(t);
                if changed {
                    events.push(WatchEvent::Throttled {
                        name: self.spec.name.clone(),
                        throttle: t,
                    });
                }
            }
        }
        events
    }

    /// A failed poll (command, timeout, overflow, parse or spawn).
    pub fn on_failure(&mut self, kind: FailKind, error: String) -> Vec<WatchEvent> {
        self.failures = self.failures.saturating_add(1);
        if kind == FailKind::Spawn {
            self.spawn_failures = self.spawn_failures.saturating_add(1);
        } else {
            self.spawn_failures = 0;
        }
        self.last_error = Some(error.clone());
        let mut events = vec![WatchEvent::Failed {
            name: self.spec.name.clone(),
            failures: self.failures,
            error: error.clone(),
            retry_in: self.next_delay(),
        }];
        let reason = if self.spawn_failures >= PAUSE_AFTER_SPAWN_FAILURES {
            Some((PauseReason::SpawnFailures, self.spawn_failures))
        } else if self.failures >= PAUSE_AFTER_FAILURES {
            Some((PauseReason::Failures, self.failures))
        } else {
            None
        };
        if let (Some((reason, n)), None) = (reason, self.paused) {
            self.paused = Some(reason);
            events.push(WatchEvent::Paused {
                name: self.spec.name.clone(),
                reason,
                failures: n,
                detail: error,
            });
        }
        events
    }

    /// Wait before the next poll (counted from the end of this one).
    pub fn next_delay(&self) -> Duration {
        backoff_delay(self.spec.interval, self.failures)
    }

    pub fn pause(&mut self) -> bool {
        if self.paused.is_some() {
            return false;
        }
        self.paused = Some(PauseReason::Manual);
        true
    }

    /// Clears failure counters and asks for an immediate poll.
    pub fn resume(&mut self) -> bool {
        if self.paused.take().is_none() {
            return false;
        }
        self.failures = 0;
        self.spawn_failures = 0;
        self.run_now = true;
        true
    }

    pub fn state(&self) -> RunState {
        if !self.spec.enabled {
            RunState::Disabled
        } else if let Some(r) = self.paused {
            RunState::Paused(r)
        } else if self.polling {
            RunState::Polling
        } else if self.failures > 0 {
            RunState::Backoff
        } else {
            RunState::Idle
        }
    }

    fn status(&mut self, now: Instant, label: &str) -> WatchStatus {
        WatchStatus {
            name: self.spec.name.clone(),
            command_label: label.to_owned(),
            state: self.state(),
            interval: self.spec.interval,
            last_poll_ago: self.last_poll.map(|t| now.saturating_duration_since(t)),
            last_duration: self.last_duration,
            last_count: self.last_count,
            notified_pending: self.dedup.pending(),
            notices_last_hour: self.limiter.in_window(now),
            max_notices_per_hour: self.spec.max_notices_per_hour,
            consecutive_failures: self.failures,
            last_error: self.last_error.clone(),
            throttled: self.throttled,
        }
    }
}

// ---------------------------------------------------------------------------
// Process handling
// ---------------------------------------------------------------------------

/// Where the live poll's process group is recorded so `shutdown()` can
/// kill it from outside the task, and the flag that stops new spawns.
#[derive(Default)]
struct Running {
    closed: bool,
    #[cfg(unix)]
    pgid: Option<i32>,
}

struct Shared {
    name: String,
    label: String,
    core: Mutex<Core>,
    running: Mutex<Running>,
    wake: Notify,
}

impl Shared {
    #[cfg(unix)]
    fn clear_pgid(&self) {
        lock(&self.running).pgid = None;
    }

    #[cfg(not(unix))]
    fn clear_pgid(&self) {}
}

enum RunError {
    /// The set was shut down; the task just ends.
    Closed,
    Spawn(String),
    Failed(String),
}

/// A signal to a process group; only addressed at a validated pgid (> 1).
#[cfg(unix)]
fn signal_group(pgid: i32, sig: i32) {
    if pgid > 1 {
        // SAFETY: plain syscall; a negative pid targets only that group.
        unsafe {
            libc::kill(-pgid, sig);
        }
    }
}

/// The group leader has exited but is not yet reaped (so its pid, which is
/// the pgid, cannot have been recycled). Same trick as `tool/job.rs`.
#[cfg(unix)]
fn leader_exited(child: &tokio::process::Child) -> bool {
    let Some(pid) = child.id().and_then(|p| i32::try_from(p).ok()) else {
        return true;
    };
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: valid zeroed siginfo_t; WNOWAIT only observes a child of ours.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // SAFETY: `si_pid` is the member the kernel fills in for WEXITED.
    rc == 0 && unsafe { info.si_pid() } == pid
}

/// Read until EOF or until more than [`STDOUT_CAP`] bytes arrived.
async fn read_capped<R: AsyncRead + Unpin>(mut r: R) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => return (buf, false),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > STDOUT_CAP {
                    return (buf, true);
                }
            }
        }
    }
}

/// Drain stderr to EOF, keeping only the last [`STDERR_KEEP`] bytes.
async fn read_tail<R: AsyncRead + Unpin>(mut r: R, tail: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let mut t = lock(&tail);
                t.extend_from_slice(&chunk[..n]);
                if t.len() > STDERR_KEEP {
                    let cut = t.len() - STDERR_KEEP;
                    t.drain(..cut);
                }
            }
        }
    }
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Last non-empty stderr line, control characters dropped, secrets
/// redacted, cut to a sane length.
fn last_line(tail: &[u8]) -> String {
    let text = String::from_utf8_lossy(tail);
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    clean(line, ERROR_MAX_CHARS)
}

fn clean(s: &str, max_chars: usize) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = crate::mode::agents_strip::redact(&crate::mode::agents_strip::sanitize(&one));
    if redacted.chars().count() <= max_chars {
        return redacted;
    }
    let mut out: String = redacted.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn with_stderr(msg: String, tail: &Mutex<Vec<u8>>) -> String {
    let line = last_line(&lock(tail));
    if line.is_empty() {
        msg
    } else {
        format!("{msg}: {line}")
    }
}

enum Phase {
    Exit(std::process::ExitStatus, Vec<u8>),
    Overflow,
    WaitErr(String),
}

/// Run one poll: own process group, stdin null, inherited environment,
/// stdout capped, timeout = SIGTERM → grace → SIGKILL on the group.
async fn run_command(
    shared: &Shared,
    cwd: &Path,
    spec: &WatchSpec,
    grace: Duration,
) -> Result<Vec<u8>, RunError> {
    let sh = crate::util::shell::shell();
    let mut command = Command::new(sh);
    command
        .arg("-c")
        .arg(&spec.command)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    crate::util::shell::scrub_worker_archive_env(&mut command);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut running = lock(&shared.running);
        if running.closed {
            return Err(RunError::Closed);
        }
        let child = command
            .spawn()
            .map_err(|e| RunError::Spawn(format!("failed to spawn {sh}: {e}")))?;
        #[cfg(unix)]
        {
            running.pgid = child
                .id()
                .and_then(|p| i32::try_from(p).ok())
                .filter(|p| *p > 1);
        }
        child
    };
    let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        terminate(&mut child, shared, Duration::ZERO).await;
        return Err(RunError::Spawn("stdio pipes unavailable".into()));
    };
    let tail = Arc::new(Mutex::new(Vec::new()));
    let mut err_task = AbortOnDrop(tokio::spawn(read_tail(stderr, tail.clone())));

    let phase = {
        let work = async {
            let (buf, over) = read_capped(&mut stdout).await;
            if over {
                return Phase::Overflow;
            }
            match child.wait().await {
                Ok(status) => Phase::Exit(status, buf),
                Err(e) => Phase::WaitErr(e.to_string()),
            }
        };
        tokio::select! {
            p = work => Some(p),
            () = tokio::time::sleep(spec.timeout) => None,
        }
    };
    let failure = match phase {
        Some(Phase::Exit(status, buf)) => {
            shared.clear_pgid();
            // Let the stderr reader see EOF so the tail is complete.
            let _ = tokio::time::timeout(STDERR_SETTLE, &mut err_task.0).await;
            if status.success() {
                return Ok(buf);
            }
            let what = match status.code() {
                Some(c) => format!("exit status {c}"),
                None => "killed by a signal".to_owned(),
            };
            return Err(RunError::Failed(with_stderr(what, &tail)));
        }
        Some(Phase::WaitErr(e)) => {
            shared.clear_pgid();
            format!("wait failed: {e}")
        }
        Some(Phase::Overflow) => {
            terminate(&mut child, shared, grace).await;
            "stdout exceeded 64 KiB".to_owned()
        }
        None => {
            terminate(&mut child, shared, grace).await;
            format!("timed out after {}s", spec.timeout.as_secs_f64().ceil())
        }
    };
    let _ = tokio::time::timeout(STDERR_SETTLE, &mut err_task.0).await;
    Err(RunError::Failed(with_stderr(failure, &tail)))
}

/// SIGTERM the group, give it `grace`, SIGKILL what is left, reap.
async fn terminate(child: &mut tokio::process::Child, shared: &Shared, grace: Duration) {
    #[cfg(unix)]
    {
        let pgid = lock(&shared.running).pgid;
        if let Some(pgid) = pgid {
            signal_group(pgid, libc::SIGTERM);
            let started = Instant::now();
            while started.elapsed() < grace && !leader_exited(child) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Leader still unreaped here, so the pgid is safe to signal.
            signal_group(pgid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = grace;
        let _ = child.start_kill();
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    shared.clear_pgid();
}

// ---------------------------------------------------------------------------
// The set
// ---------------------------------------------------------------------------

/// All configured watches of one session.
pub struct WatchSet {
    shared: Vec<Arc<Shared>>,
    handles: Mutex<Vec<JoinHandle<()>>>,
    down: AtomicBool,
}

impl WatchSet {
    /// Start every enabled watch from validated config. Needs a running
    /// tokio runtime. `cwd` is the session's working directory.
    pub fn start(configs: &[WatchConfig], cwd: &Path) -> (WatchSet, UnboundedReceiver<WatchEvent>) {
        let specs = configs.iter().map(WatchSpec::from).collect();
        Self::start_with(specs, cwd, WatchOptions::default())
    }

    /// [`start`](Self::start) with resolved specs and explicit options.
    pub fn start_with(
        specs: Vec<WatchSpec>,
        cwd: &Path,
        opts: WatchOptions,
    ) -> (WatchSet, UnboundedReceiver<WatchEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let global = Arc::new(Mutex::new(GlobalCap::new(opts.global_max_per_hour)));
        let mut shared = Vec::new();
        let mut handles = Vec::new();
        for spec in specs {
            let sh = Arc::new(Shared {
                name: spec.name.clone(),
                label: clean(&spec.command, LABEL_MAX_CHARS),
                running: Mutex::new(Running::default()),
                wake: Notify::new(),
                core: Mutex::new(Core::new(spec.clone())),
            });
            if spec.enabled {
                handles.push(tokio::spawn(task_main(
                    sh.clone(),
                    cwd.to_path_buf(),
                    global.clone(),
                    tx.clone(),
                    opts.kill_grace,
                )));
            }
            shared.push(sh);
        }
        (
            WatchSet {
                shared,
                handles: Mutex::new(handles),
                down: AtomicBool::new(false),
            },
            rx,
        )
    }

    fn select<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Arc<Shared>> {
        self.shared
            .iter()
            .filter(move |s| name == "all" || s.name == name)
    }

    /// Pause one watch (or `"all"`). `true` when something changed.
    pub fn pause(&self, name: &str) -> bool {
        let mut changed = false;
        for s in self.select(name) {
            changed |= lock(&s.core).pause();
            s.wake.notify_one();
        }
        changed
    }

    /// Resume a paused watch (or `"all"`): counters reset, polls at once.
    pub fn resume(&self, name: &str) -> bool {
        let mut changed = false;
        for s in self.select(name) {
            if lock(&s.core).resume() {
                changed = true;
                s.wake.notify_one();
            }
        }
        changed
    }

    /// Poll one watch now, ignoring its interval (the cooldown still
    /// applies to notices). Works on a paused watch for a single poll.
    /// `false` for an unknown or disabled name.
    pub fn run_now(&self, name: &str) -> bool {
        let Some(s) = self.shared.iter().find(|s| s.name == name) else {
            return false;
        };
        {
            let mut core = lock(&s.core);
            if !core.spec.enabled {
                return false;
            }
            core.run_now = true;
        }
        s.wake.notify_one();
        true
    }

    /// Forget what was notified (`/new`, session switch). Work that is
    /// still pending is noticed again on the next poll.
    pub fn reset_dedup(&self) {
        for s in &self.shared {
            let mut core = lock(&s.core);
            core.dedup.reset();
            core.throttled = None;
        }
    }

    pub fn status(&self) -> Vec<WatchStatus> {
        let now = Instant::now();
        self.shared
            .iter()
            .map(|s| lock(&s.core).status(now, &s.label))
            .collect()
    }

    /// Stop everything: no new spawns, SIGKILL every running poll's
    /// process group, abort every task. Call it on every exit path.
    pub fn shutdown(&self) {
        self.down.store(true, Ordering::SeqCst);
        for s in &self.shared {
            let mut running = lock(&s.running);
            running.closed = true;
            #[cfg(unix)]
            if let Some(pgid) = running.pgid.take() {
                signal_group(pgid, libc::SIGKILL);
            }
        }
        for h in lock(&self.handles).drain(..) {
            h.abort();
        }
    }
}

impl Drop for WatchSet {
    fn drop(&mut self) {
        if !self.down.load(Ordering::SeqCst) {
            self.shutdown();
        }
    }
}

async fn task_main(
    shared: Arc<Shared>,
    cwd: PathBuf,
    global: Arc<Mutex<GlobalCap>>,
    tx: UnboundedSender<WatchEvent>,
    grace: Duration,
) {
    let mut delay = Duration::ZERO;
    loop {
        // Wait until due, resumed or asked to run now.
        let deadline = Instant::now() + delay;
        let forced = loop {
            let (paused, run_now) = {
                let mut core = lock(&shared.core);
                (core.paused.is_some(), std::mem::take(&mut core.run_now))
            };
            if run_now {
                break true;
            }
            let now = Instant::now();
            if !paused && now >= deadline {
                break false;
            }
            if paused {
                shared.wake.notified().await;
            } else {
                tokio::select! {
                    () = tokio::time::sleep(deadline - now) => {}
                    () = shared.wake.notified() => {}
                }
            }
        };

        let spec = {
            let mut core = lock(&shared.core);
            core.polling = true;
            core.spec.clone()
        };
        let started = Instant::now();
        let result = run_command(&shared, &cwd, &spec, grace).await;
        let result = match result {
            Err(RunError::Closed) => return,
            Ok(bytes) => {
                parse_output(&bytes).map_err(|e| (FailKind::Other, format!("bad output: {e}")))
            }
            Err(RunError::Spawn(e)) => Err((FailKind::Spawn, clean(&e, ERROR_MAX_CHARS))),
            Err(RunError::Failed(e)) => Err((FailKind::Other, e)),
        };
        let (events, next) = {
            let mut core = lock(&shared.core);
            let now = Instant::now();
            core.polling = false;
            core.last_poll = Some(now);
            core.last_duration = Some(now.saturating_duration_since(started));
            let events = match result {
                Ok(poll) => core.on_success(poll, now, &mut lock(&global), forced),
                Err((kind, msg)) => core.on_failure(kind, msg),
            };
            (events, core.next_delay())
        };
        delay = next;
        for ev in events {
            if tx.send(ev).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
