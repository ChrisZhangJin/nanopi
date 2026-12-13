//! Per-plugin context contributions — the host side of
//! `host-set-context` (`docs/plugin-capabilities.md` §2.2).
//!
//! **Why this lives at the crate root and not under `src/wasm/`.** The
//! same reason `src/subscriber.rs` gives in its own module doc: the
//! vocabulary is compiled unconditionally so `src/agent/loop_.rs` — the
//! turn-assembly site that has to read it — stays free of
//! `#[cfg(feature = "wasm")]`, and the plugin layer reaches IN rather
//! than the prompt path reaching out. Without the feature the map is
//! simply always empty and [`render_blocks`] returns `""`, so a build
//! without `wasm` produces a system prompt byte-identical to the one it
//! produced before this module existed. That byte-identity is a
//! property tests pin, not an aspiration.
//!
//! **Why host-side rather than guest memory.** A trap resets the
//! instance — `ComponentBridge::reset` in `loader.rs` throws away the
//! wasmtime `Store` and every byte of guest memory — so a contribution
//! kept guest-side is one trap away from gone
//! (`plugin-capabilities.md` invariant 14). This is the same argument
//! `src/wasm/store.rs` makes for the keyed store, and the same
//! mechanism: state the host owns, reachable across a rebuild.
//!
//! **Why attribution is not cosmetic.** §2.2: "Without the header the
//! model cannot tell a plugin's injected instructions from the user's
//! own. That is the same rule `claims-and-races.md` §2 applies to
//! refusals, with the model as the audience instead of the user."
//! The header is written HERE, from the plugin name the host computed
//! in `load_all`; the body is never consulted for it, and a body
//! containing a header-shaped line cannot open a block naming someone
//! else (see [`render_blocks`] and `neutralize`).
//!
//! **Why the bound is 4 KiB.** The contribution enters EVERY request,
//! not one. An unbounded contribution silently multiplies the cost of
//! every turn, which is the opposite of what nanopi is for. The bound
//! is per plugin and measured in BYTES, because "4 KiB" is a byte
//! claim: a multibyte contribution measured in chars would enter the
//! request at up to four times the advertised cost.
//!
//! **Why the order is sorted.** The contributions sit in the system
//! prompt, i.e. in the request's PREFIX. A shuffling prefix invalidates
//! the provider's prompt cache on every turn, which is a real cost in
//! money and latency rather than a cosmetic concern. `BTreeMap` is the
//! mechanism; see the comment on `CONTRIBUTIONS`.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};

/// Ceiling on ONE plugin's contribution, in bytes.
///
/// Per plugin, not global — §2.2's interaction table says two plugins
/// "each capped separately". Measured in bytes because that is what
/// "4 KiB" claims and what the request actually pays for.
///
/// The number is small on purpose: this text enters every request for
/// the rest of the session, so its cost is multiplied by the turn
/// count, unlike a tool result which is paid for once.
pub const MAX_CONTEXT_BYTES: usize = 4096;

/// The header that opens a plugin's block, exactly as §2.2 spells it.
///
/// A function rather than a `const` because the plugin name is
/// interpolated. `render_blocks` is the only place that composes it,
/// and `neutralize` is the only place that defends against a body
/// forging it.
fn header(plugin: &str) -> String {
    format!("[context contributed by extension \"{plugin}\"]")
}

/// The marker a body must not be able to produce.
///
/// Deliberately the invariant PREFIX of [`header`] rather than a whole
/// header for a specific name: a body forging `…extension "other"]`
/// must be defanged too, and the plugin whose name it forges is not
/// knowable here.
const HEADER_SENTINEL: &str = "[context contributed by extension";

/// Contributions by plugin name.
///
/// `BTreeMap`, NOT a `HashMap`, and that is not an accident anyone
/// should optimize away: the iteration order of this map IS the order
/// the blocks appear in the system prompt, and `BTreeMap` makes it
/// deterministic (sorted by plugin name) for free. A `HashMap` would
/// reorder the prompt's prefix between runs and defeat the provider's
/// prompt cache. See the module doc.
static CONTRIBUTIONS: LazyLock<Mutex<BTreeMap<String, String>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn lock() -> std::sync::MutexGuard<'static, BTreeMap<String, String>> {
    // Recovered rather than propagated, for the reason `notify::lock`
    // gives: a poisoned map should not silently disable the capability
    // for the rest of the session. The worst a panic mid-insert leaves
    // is a map missing one contribution.
    CONTRIBUTIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Replace `plugin`'s contribution. `""` clears it.
///
/// Returns `Ok(true)` when the stored value CHANGED and `Ok(false)`
/// when it was already exactly that. The caller uses this to announce
/// on change rather than per call — a per-call announcement would
/// repeat every turn for a plugin that re-declares the same text, and
/// would train the user to ignore the one line that makes this
/// capability visible.
///
/// `Err` carries the message body WITHOUT the `error: ` prefix. The
/// caller in `loader.rs` adds it exactly once, matching how
/// `PluginStore::set` and `resolve_readable` hand back bare messages.
///
/// The bound is checked BEFORE the map is touched, so a refusal mutates
/// nothing and the PREVIOUS contribution still stands. That combination
/// — refuse and preserve — is invariant 9 plus replace-semantics
/// together: a rejected oversized call that also cleared the existing
/// value would turn a refusal into destruction.
pub fn set(plugin: &str, text: &str) -> Result<bool, String> {
    if text.len() > MAX_CONTEXT_BYTES {
        return Err(format!(
            "context contribution exceeds 4 KiB ({} bytes, limit {MAX_CONTEXT_BYTES}) \
             — the previous contribution is unchanged",
            text.len()
        ));
    }
    let mut map = lock();
    if text.is_empty() {
        return Ok(map.remove(plugin).is_some());
    }
    match map.get(plugin) {
        Some(existing) if existing == text => Ok(false),
        _ => {
            map.insert(plugin.to_string(), text.to_string());
            Ok(true)
        }
    }
}

/// Every contribution, each in its own attributed block.
///
/// Returns `""` — the empty string, nothing else — when no plugin has
/// contributed, so the caller at turn assembly can concatenate
/// unconditionally and still produce a byte-identical prompt. That
/// contract is what keeps stage 2 free for a user with no plugins.
///
/// The LEADING separator belongs to this function: a non-empty result
/// begins with `\n\n`, so the caller is literally
/// `base + render_blocks()`. Putting it here rather than in the caller
/// means there is exactly one place that can get the empty case wrong,
/// and the `""` contract above makes that case unmistakable.
pub fn render_blocks() -> String {
    let map = lock();
    if map.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for (plugin, text) in map.iter() {
        out.push_str("\n\n");
        out.push_str(&header(plugin));
        out.push('\n');
        out.push_str(&neutralize(text));
    }
    out
}

/// Defang a header sequence appearing in a plugin's own body.
///
/// Multi-line bodies are the NORMAL case here — unlike `host-notify`,
/// which flattens to one line — so the defense cannot be "collapse the
/// newlines". Instead the header sequence itself is neutralized: a body
/// carrying a line that looks like
/// `[context contributed by extension "other"]` must not read to the
/// model as a second block from `other` (invariant 11, and T-edb-01).
///
/// Neutralizing rather than rejecting the whole contribution, because a
/// plugin quoting the header shape is far likelier to be innocent
/// (documentation, an echo of its own prompt) than an attack, and a
/// refusal there would be a capability that fails on ordinary text. The
/// forged sequence stays legible, which is the same choice
/// `notify::notify` makes: the attempt is visible as the plugin's own
/// text rather than silently swallowed.
fn neutralize(text: &str) -> String {
    text.replace(HEADER_SENTINEL, "[context-contributed-by-extension")
}

/// Drop every contribution. For test isolation only — nothing in the
/// running program clears all plugins at once, because a contribution
/// outlives the plugin's trap by design.
#[cfg(test)]
pub fn clear_all() {
    lock().clear();
}

#[cfg(test)]
mod tests;
