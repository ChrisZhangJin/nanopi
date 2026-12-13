//! The host side of `host-send-user-message`
//! (`docs/plugin-capabilities.md` §2.4): the one import that makes a
//! plugin spend the user's money.
//!
//! **Why this lives at the crate root and not under `src/wasm/`.** The
//! same reason `src/subscriber.rs`, `src/plugin_context.rs` and
//! `src/plugin_tools.rs` give: `src/mode/tui.rs` is on the reading
//! side of this seam, so the TUI stays free of
//! `#[cfg(feature = "wasm")]` and the plugin layer reaches IN rather
//! than the loop reaching out. Without the feature nothing ever calls
//! [`send`], every drain returns nothing, and the non-wasm build is
//! byte-identical apart from this dead-but-compiled module.
//!
//! **Why an installed sink and not a channel in `PluginState`.**
//! `steer_tx_slot` and `follow_up_slot` are LOCALS of the TUI's turn
//! loop, passed by `&mut` through `handle_action`. A plugin calls this
//! import from a synchronous guest on an arbitrary thread — during an
//! event handler, for instance — so neither queue is reachable from a
//! `PluginState` built at load time. Stage 3 hit the same wall with
//! `run_one_tool`'s nine parameters and answered it the same way.
//!
//! **The two halves are not symmetric.** `steer_tx` is an
//! `mpsc::Sender`: cloneable, and it outlives the agent leaving the
//! slot because the channel is independent of the `Agent`. So the sink
//! carries a clone and uses it FIRST, because that reaches the
//! machinery `b90b27f` repaired rather than a parallel one. Pushing a
//! too-late message onto `Agent::pending_follow_ups` — the tidy-looking
//! option — cannot work: `tui.rs` says in its own words that a steer
//! which missed its turn is noticed "in a window where the agent has
//! been taken out of the slot and cannot be written to", and during a
//! turn is precisely when a `turn_start` subscriber calls this. That is
//! why the TUI already keeps `follow_up_slot` as a second source it
//! cannot merge into the first, and why this module keeps a third.
//!
//! **Echo and send are decided together, under one lock.** §Required
//! tests used to say the text is echoed BEFORE it is sent. The code
//! does the opposite on purpose and `b90b27f` is why: with the echo
//! first, the one case that can fail — the turn ending between the call
//! and the dispatch, dropping the receiver — printed the echo and then
//! discarded the text. The user saw their message land and it was gone.
//! What the user actually needs is a biconditional, not an ordering:
//!
//!   * no send without an echo, and
//!   * no echo without a send.
//!
//! Both are structural here. The echo is recorded only on the branch
//! where `try_send` returned `Ok`, and the overflow branch is echoed by
//! `KeyAction::StartTurn`'s own `render_user_echo` when the queued text
//! starts its turn. The spec was amended in this stage rather than
//! quietly diverged from.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};

use crate::event::SteerMessage;
use tokio::sync::mpsc;

/// How many turns ONE plugin may start or steer in a single session.
///
/// **This is not one of §2.4's two rules. It is a third bound stage 4
/// found necessary, and the reason is worth keeping next to the
/// constant.** §2.4 mandates (1) at most one pending message per plugin
/// and (2) no call during a turn this plugin's own message started.
/// Neither bounds the obvious loop: A sends → a turn runs → A's
/// `turn_end` subscriber sends again → a turn runs → forever. Rule 2 is
/// satisfied every time, because each new turn's origin is a *new*
/// turn, and rule 1 is satisfied too, because each message is consumed
/// before the next one is submitted. The pair reads like a loop guard
/// and is not one.
///
/// Twenty is set against what the bound is protecting: the user's
/// money. A plugin with a legitimate reason to drive the agent does it
/// a handful of times per session; one on its fiftieth turn is looping.
/// Per session rather than per hour, because a wall-clock window lets a
/// patient loop run forever.
///
/// Per PLUGIN, like both real rules — a shared budget would let one
/// looping plugin spend another's.
pub const MAX_PLUGIN_TURNS_PER_SESSION: usize = 20;

/// The refusal when nothing is listening.
///
/// Reachable in ordinary operation, and headless (`nanopi -p`) is the
/// case that matters: `src/mode/print.rs` does not consume
/// `CommandAction` and has no steer channel, so the whole
/// plugin-message path is TUI-only and the sink is never installed
/// there. Invariant 9 is why this cannot be a silent no-op — a plugin
/// must never believe it sent something it did not.
const NOT_AVAILABLE: &str = "sending a message is not available right now";

/// Everything the TUI publishes so a guest thread can reach the turn
/// loop. One field today; a struct because [`install`] replaces
/// wholesale and a bare `Option<Sender>` argument would read as
/// "clear the sink" at the call site.
pub struct Sink {
    /// A clone of the CURRENT turn's steer sender, or `None` when no
    /// turn has ever run.
    pub steer_tx: Option<mpsc::Sender<SteerMessage>>,
}

/// A message that had nowhere live to go, waiting to start a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub plugin: String,
    pub text: String,
}

#[derive(Default)]
struct State {
    /// `None` until the TUI installs one. Distinct from
    /// `Some(Sink { steer_tx: None })`, which means "installed, but no
    /// turn has run yet" — the first refuses, the second queues.
    sink: Option<Sink>,
    /// Rule 1's state: plugins with a message that has been accepted
    /// and not yet handed to a turn.
    pending_plugins: HashSet<String>,
    /// Accepted messages with no live channel, in arrival order. Read
    /// LAST of the three follow-up sources: a human's queued line
    /// outranks a plugin's.
    overflow: VecDeque<Pending>,
    /// Verbatim echoes owed to the user for messages that DID reach a
    /// live turn. Recorded only on that branch; see the module doc.
    echoes: VecDeque<Pending>,
    /// Rule 2's state: whose message started the turn now running.
    /// `None` for a human turn.
    current_turn_origin: Option<String>,
    /// Staged origin for the turn about to start, set by
    /// [`take_pending`] and promoted by [`reset_turn`]. Two fields
    /// rather than one because the TUI's turn boundary runs after the
    /// drain and would otherwise clobber what the drain just learned.
    next_turn_origin: Option<String>,
    /// Turns each plugin has caused this session, against
    /// [`MAX_PLUGIN_TURNS_PER_SESSION`].
    turns_started: HashMap<String, usize>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn lock() -> std::sync::MutexGuard<'static, State> {
    // Recovered rather than propagated, for the reason `notify::lock`
    // gives: a poisoned cell should not disable the capability — or
    // worse, the guard — for the rest of the session.
    STATE
        .get_or_init(|| Mutex::new(State::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Publish (or replace) the sink. Idempotent, and REPLACING is the
/// point: the steer sender is created fresh for every turn, so a sink
/// installed once at startup would hold a sender whose receiver died
/// with the first turn and would push every later message into the
/// overflow queue instead of steering.
pub fn install(s: Sink) {
    lock().sink = Some(s);
}

/// Whether anything is listening at all.
pub fn is_installed() -> bool {
    lock().sink.is_some()
}

/// Forget everything. Test-only, and it clears the guard state too so
/// one test's session cap is not another's.
#[cfg(test)]
pub fn reset_all() {
    *lock() = State::default();
}

/// Submit one message on `plugin`'s behalf.
///
/// `Ok(())` means the text WILL reach a turn and WILL be echoed
/// verbatim. `Err` carries a bare reason body — the `error: ` prefix
/// belongs to `loader::send_gated`, exactly once, the same division of
/// labour `PluginStore::set` and `plugin_context::set` use.
///
/// Order inside: rule 2, then rule 1, then the session cap, then the
/// route. Rule 2 first because "you are inside your own turn" is the
/// more specific diagnosis; being told you already have a message
/// pending when the real problem is that you are looping would send an
/// author looking in the wrong place.
pub fn send(plugin: &str, text: &str) -> Result<(), String> {
    let mut st = lock();

    let Some(sink) = st.sink.as_ref() else {
        return Err(NOT_AVAILABLE.to_string());
    };
    let steer_tx = sink.steer_tx.clone();

    // §2.4 rule 2, PER PLUGIN and not globally. A global flag would be
    // easier and would break the audit-plus-rules pair of plugins the
    // spec's own motivation rests on: B must still be able to send
    // during a turn A started.
    if st.current_turn_origin.as_deref() == Some(plugin) {
        return Err(
            "this plugin cannot send during a turn its own message started".to_string(),
        );
    }

    // §2.4 rule 1, verbatim. Cleared at HAND-OFF, not here — see
    // `take_pending` / `take_echoes`. Clearing it when `send` returns
    // would make the rule decorative.
    if st.pending_plugins.contains(plugin) {
        return Err("a message from this plugin is already pending".to_string());
    }

    // The third bound. Announced, never silent (invariant 9).
    let used = st.turns_started.get(plugin).copied().unwrap_or(0);
    if used >= MAX_PLUGIN_TURNS_PER_SESSION {
        return Err(format!(
            "this plugin has started too many turns in this session \
             ({MAX_PLUGIN_TURNS_PER_SESSION})"
        ));
    }

    let entry = Pending {
        plugin: plugin.to_string(),
        text: text.to_string(),
    };

    // PREFERRED PATH FIRST. A live channel reaches the machinery
    // `b90b27f` repaired — `Steering`, the same variant a typed
    // mid-stream line takes, so a plugin's message steers the running
    // turn rather than waiting behind it. `try_send`, not `send`,
    // because this runs on a synchronous guest thread with no runtime.
    let routed = match &steer_tx {
        Some(tx) => tx
            .try_send(SteerMessage::Steering {
                text: text.to_string(),
            })
            .is_ok(),
        None => false,
    };

    if routed {
        // The echo is recorded HERE, on the success branch only. This
        // is the biconditional in one place: nothing is echoed that was
        // not sent, and nothing is sent that will not be echoed.
        st.echoes.push_back(entry);
    } else {
        // No channel, a dead receiver, or a full one. Queued rather
        // than dropped; `KeyAction::StartTurn` echoes it when it runs.
        st.overflow.push_back(entry);
    }

    st.pending_plugins.insert(plugin.to_string());
    *st.turns_started.entry(plugin.to_string()).or_insert(0) += 1;
    Ok(())
}

/// Take the next message that has nowhere live to go, if any.
///
/// Called by the TUI as the THIRD and last follow-up source. Also
/// stages the turn origin, because this is the only place that knows
/// which plugin the turn about to start belongs to.
pub fn take_pending() -> Option<Pending> {
    let mut st = lock();
    let p = st.overflow.pop_front()?;
    // Hand-off: rule 1 clears now, not when `send` returned.
    st.pending_plugins.remove(&p.plugin);
    st.next_turn_origin = Some(p.plugin.clone());
    Some(p)
}

/// How many plugin messages are waiting for a turn to start (read-only).
pub fn pending_count() -> usize {
    lock().overflow.len()
}

/// Take the verbatim echoes owed for messages that reached a live turn.
///
/// Drained on the TUI's ticker, beside `notify::drain`, for the same
/// reason: the host function is a synchronous wasmtime closure with no
/// `Term`.
pub fn take_echoes() -> Vec<Pending> {
    let mut st = lock();
    let out: Vec<Pending> = st.echoes.drain(..).collect();
    for p in &out {
        // Hand-off for the steered half. The message is inside the
        // turn's channel by now; a `Steering` the turn did not reach in
        // time is DEMOTED to `pending_follow_ups` by
        // `drain_steer_to_follow_ups` rather than dropped, so it still
        // runs and the plugin is not wedged.
        st.pending_plugins.remove(&p.plugin);
    }
    out
}

/// Declare whose message the NEXT turn starts from. `None` for a human
/// turn.
///
/// Staged rather than applied, so the TUI's single turn boundary
/// ([`reset_turn`]) stays the only place the live origin changes.
pub fn mark_turn_origin(plugin: Option<&str>) {
    lock().next_turn_origin = plugin.map(str::to_string);
}

/// A new turn is starting: promote the staged origin.
///
/// Sits beside `notify::reset_turn()` at the TUI's existing turn
/// boundary rather than getting a second one of its own — two
/// boundaries drift, and the drift would be a rule-2 hole.
pub fn reset_turn() {
    let mut st = lock();
    st.current_turn_origin = st.next_turn_origin.take();
}

#[cfg(test)]
mod tests;
