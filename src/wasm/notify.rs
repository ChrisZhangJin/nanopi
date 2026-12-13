//! `host-notify` — a plugin addressing the user, attributed and
//! rate-limited.
//!
//! **Why a process-wide sink.** `host-notify` is a synchronous
//! `func_wrap` closure. It has a `StoreContextMut<PluginState>` and
//! nothing else: no `Term`, no channel to the TUI, no async context.
//! `fetch_url` in `loader.rs` faces the same wall and answers it by
//! doing the work behind the closure and handing the result back
//! through a channel; this does the cheaper version of the same thing —
//! push onto a static queue, and let whoever owns the screen drain it.
//! There is exactly one terminal per process, so a per-plugin queue
//! would buy nothing.
//!
//! **Attribution is host-applied, always.** The plugin supplies only
//! the message body; the name comes from the `.wasm` file stem the host
//! already computed in `load_all`, and nothing in the payload is ever
//! consulted for it. A plugin sending `[other] rm -rf` gets
//! `[memory] [other] rm -rf` — its own name, then its text, visibly
//! including the thing it tried to forge (invariant 12).
//!
//! **Newlines are flattened for the same reason.** A multi-line
//! payload whose second line began `[other] …` would look, in
//! scrollback, exactly like a second notice from another plugin — the
//! host prefix only covers the first line. `host-notify` is specified
//! as ONE line, so the body is collapsed to one line rather than
//! attributed per line.
//!
//! **Suppression announces itself.** Over the per-turn limit, lines are
//! dropped — but the count of what was dropped is reported, because a
//! plugin's user must not be quietly missing output
//! (`docs/claims-and-races.md` §1). The count is emitted at DRAIN, not
//! at the moment of first overflow, and that ordering is the whole
//! trick: a line enqueued on the first overflow could only ever say
//! "1 more suppressed", which would be a false number the instant a
//! second call arrived. Draining later lets the line carry the real
//! total.

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};

/// Lines one plugin may put in front of the user per turn.
///
/// The failure mode `host-notify` has is flooding attention, not
/// privilege, so it is bounded by a rate limit rather than a grant. Ten
/// is set against what a person can actually read going past between
/// two prompts: a plugin with something to say fits in a handful of
/// lines, and one with fifty is reporting progress it should be
/// logging. Deliberately per turn rather than per second — the unit a
/// user experiences is the turn, and a wall-clock limit would let a
/// slow turn accumulate an arbitrary amount.
pub const MAX_NOTIFY_PER_TURN: usize = 10;

/// HOST-AUTHORED disclosures a plugin may cause per turn, counted
/// SEPARATELY from `MAX_NOTIFY_PER_TURN`.
///
/// The separation is the point, and it is a security property rather
/// than tidiness. A context contribution is invisible — the user never
/// sees the system prompt — so the disclosure line is the only thing
/// that makes the capability visible at all. If it were spent from the
/// plugin's own notify budget, a plugin could call `host-notify` ten
/// times, exhaust the allowance, and THEN rewrite the agent's
/// instructions with the change never disclosed: the user would see
/// only `… N more suppressed`, which does not say that the system
/// prompt changed. A mechanism an adversary can switch off by making
/// noise is not a mechanism.
///
/// It still needs a bound of its own, because a plugin can flip its
/// contribution back and forth and every flip is a real change. So it
/// gets its own allowance with its own announced suppression, and
/// ordinary plugin lines are unaffected either way — neither budget can
/// exhaust the other.
pub const MAX_HOST_DISCLOSURE_PER_TURN: usize = 10;

struct Sink {
    queue: VecDeque<String>,
    /// Lines accepted this turn, against `MAX_NOTIFY_PER_TURN`.
    accepted: usize,
    /// Host-authored disclosures accepted this turn, against
    /// `MAX_HOST_DISCLOSURE_PER_TURN`. A separate counter so a plugin
    /// flooding `host-notify` cannot suppress the disclosure of its own
    /// context change — see that constant.
    host_accepted: usize,
    /// Disclosures dropped since the last suppression line, kept apart
    /// from `suppressed` for the same reason: summing announcements
    /// must not let one budget's overflow be reported as the other's.
    host_suppressed: usize,
    /// Lines dropped since the last suppression line was emitted. Not
    /// since the start of the turn: each announcement reports the batch
    /// it covers, so summing the announcements gives the turn's total
    /// and nothing goes unreported.
    suppressed: usize,
    /// False until a renderer claims the queue. While false, `notify`
    /// writes straight through `crate::note!` — `-p` mode and tests
    /// have no drain loop, and output that merely queues there is
    /// output that vanishes.
    sink_installed: bool,
}

static SINK: LazyLock<Mutex<Sink>> = LazyLock::new(|| {
    Mutex::new(Sink {
        queue: VecDeque::new(),
        accepted: 0,
        host_accepted: 0,
        host_suppressed: 0,
        suppressed: 0,
        sink_installed: false,
    })
});

fn lock() -> std::sync::MutexGuard<'static, Sink> {
    // A poisoned sink is recoverable: the worst a panic mid-push leaves
    // is a queue missing a line. Refusing to notify for the rest of the
    // session would be the larger failure.
    SINK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Declare that something will call [`drain`]. Until this is called,
/// notifications go to stderr via `crate::note!` instead of queueing.
pub fn install_sink() {
    lock().sink_installed = true;
}

/// Submit one line on `plugin`'s behalf.
///
/// `Ok(())` means the line was accepted whole. `Err` carries the reason
/// the delivery was less than that — truncated, or suppressed — and the
/// caller turns it into the WIT-level `error: ` string. Returning
/// `Ok(())` for a suppressed line would let the plugin believe it spoke
/// when it did not (`plugin-capabilities.md` invariant 9).
pub fn notify(plugin: &str, text: &str) -> Result<(), String> {
    let flattened = flatten(text);
    let truncated = flattened.chars().count() > crate::wasm::loader::MAX_ACTION_PAYLOAD;
    let body: String = if truncated {
        flattened
            .chars()
            .take(crate::wasm::loader::MAX_ACTION_PAYLOAD)
            .collect()
    } else {
        flattened
    };
    // The prefix is built here, from `plugin`. The payload is never
    // parsed for it.
    let line = format!("[{plugin}] {body}");

    let mut sink = lock();
    if sink.accepted >= MAX_NOTIFY_PER_TURN {
        sink.suppressed += 1;
        return Err(format!(
            "notify suppressed — this plugin is over its limit of \
             {MAX_NOTIFY_PER_TURN} lines per turn"
        ));
    }
    sink.accepted += 1;
    if sink.sink_installed {
        sink.queue.push_back(line);
    } else {
        // Not `eprintln!`: raw mode needs CRLF or output staircases
        // (`claims-and-races.md` invariant 12). `note!` handles both
        // raw and cooked.
        drop(sink);
        crate::note!("{line}");
    }

    if truncated {
        return Err(format!(
            "notify text was truncated to {} chars — the line was delivered \
             but not in full",
            crate::wasm::loader::MAX_ACTION_PAYLOAD
        ));
    }
    Ok(())
}

/// Emit a HOST-AUTHORED disclosure about `plugin`, on the host's own
/// budget rather than the plugin's.
///
/// Used for the `host-set-context` change announcement. Everything
/// about it that differs from [`notify`] is deliberate:
///
/// It does not touch `accepted`, so a plugin cannot bury the
/// disclosure of a context change by first flooding `host-notify` —
/// see [`MAX_HOST_DISCLOSURE_PER_TURN`]. Its own allowance is separate
/// and its own overflow announces itself separately.
///
/// It is still ATTRIBUTED to the plugin it concerns, because the reader
/// needs to know WHOSE instructions changed; the prefix is built here
/// from `plugin`, never parsed out of anything a guest supplied.
///
/// It returns nothing. There is no plugin-visible result, because this
/// is not the plugin's message: the caller has already decided a change
/// happened, and the plugin is not entitled to know whether the user's
/// terminal was told. Nothing here can turn into an `error: ` string
/// the guest sees.
///
/// The CALLER is responsible for only calling this on an actual change
/// — `plugin_context::set` returns whether the value changed for
/// exactly that reason. A per-call or per-turn announcement would
/// repeat forever and train the user to ignore the one line that makes
/// this capability visible.
pub fn disclose(plugin: &str, text: &str) {
    let line = format!("[{plugin}] {}", flatten(text));
    let mut sink = lock();
    if sink.host_accepted >= MAX_HOST_DISCLOSURE_PER_TURN {
        sink.host_suppressed += 1;
        return;
    }
    sink.host_accepted += 1;
    if sink.sink_installed {
        sink.queue.push_back(line);
    } else {
        drop(sink);
        crate::note!("{line}");
    }
}

/// Take everything queued, plus a suppression line when anything was
/// dropped since the last one.
///
/// The suppression line is appended HERE so its count is the real
/// number of dropped lines rather than a guess made at first overflow.
pub fn drain() -> Vec<String> {
    let mut sink = lock();
    let mut out: Vec<String> = sink.queue.drain(..).collect();
    let dropped = std::mem::take(&mut sink.suppressed);
    // Reported on its own line, not summed into the plugin's count: the
    // two budgets are independent, and folding a dropped host
    // disclosure into "N more suppressed" would tell the user a plugin
    // was too chatty when what actually happened is that a context
    // change went unannounced.
    let host_dropped = std::mem::take(&mut sink.host_suppressed);
    let installed = sink.sink_installed;
    drop(sink);
    let mut emit = |line: String| {
        if installed {
            out.push(line);
        } else {
            crate::note!("{line}");
        }
    };
    if dropped > 0 {
        emit(format!("… {dropped} more suppressed"));
    }
    if host_dropped > 0 {
        emit(format!(
            "… {host_dropped} more context change(s) not shown"
        ));
    }
    out
}

/// A new turn is starting: re-arm the per-turn allowance.
///
/// Deliberately does NOT clear `suppressed`. A line dropped at the end
/// of one turn is still a line the user did not see, so its count
/// survives to the next drain — clearing it here would turn the last
/// few suppressed lines of every turn into silent losses.
pub fn reset_turn() {
    let mut sink = lock();
    sink.accepted = 0;
    // Re-armed alongside the plugin allowance, and like it, the
    // `host_suppressed` COUNT is deliberately left alone: a disclosure
    // dropped at the end of a turn is still a context change the user
    // was not shown.
    sink.host_accepted = 0;
}

/// Collapse to a single line. See the module doc: the host prefix
/// covers the first line only, so a payload's later lines could
/// otherwise pose as separate notices.
fn flatten(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

#[cfg(test)]
mod tests;
