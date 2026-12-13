//! Host-side keyed persistence for WASM plugins (`host-store-get` /
//! `host-store-set`, gated on `allow_store`).
//!
//! **Keys, not paths — and that is why there is no containment check.**
//! `resolve_readable` in `loader.rs` has to defend against `../`,
//! symlinks pointing outward, FIFOs and character devices, because
//! `host-fs-read` lets the plugin *name a filesystem location*. Here it
//! does not: the plugin supplies a JSON map KEY, and the host alone
//! decides which file that lands in. The only filesystem name derived
//! from anything plugin-adjacent is the `.wasm` file stem, which comes
//! out of the user's own `[[extensions]]` config, not out of the guest.
//! So a key of `../../etc/passwd` is stored as an ordinary map key with
//! those characters in it, and creates nothing anywhere. Do not add a
//! path-containment check here looking for parity with `host-fs-read` —
//! there is no path to contain.
//!
//! **Durability, stated at what it actually delivers.** Each `set` is a
//! read-modify-write of the whole JSON object, committed by writing a
//! temp file in the same directory and `rename`ing it over
//! `store.json`. A same-directory rename is atomic, so a crash leaves
//! either the whole old file or the whole new one — never a torn one
//! (`docs/plugin-capabilities.md` §4). There is deliberately **no
//! `fsync`**: this survives a process crash, not a power cut. The
//! distinction is the point of `docs/claims-and-races.md` §1 — the WIT
//! doc for `host-store-set` promises "the bytes reached the
//! filesystem", which is what a rename gives, and does not promise they
//! reached the platter, which it does not.
//!
//! The store is host-side rather than in guest memory because a guest
//! trap resets the instance (`loader.rs`, `ComponentBridge::reset`), so
//! anything kept guest-side is one trap away from gone
//! (`plugin-capabilities.md` invariant 14).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Longest key accepted, in chars. INCLUSIVE — a 128-char key is fine,
/// 129 is refused (`plugin-capabilities.md` §2.1 says `key ≤ 128`).
pub const MAX_KEY_CHARS: usize = 128;
/// Most keys one plugin may hold.
pub const MAX_KEYS: usize = 1000;
/// Ceiling on the serialized `store.json`, measured on the object that
/// WOULD be written — so a replacement that shrinks the file is never
/// refused for the size it used to be.
pub const MAX_STORE_BYTES: usize = 1 << 20;

/// The exact quota message from `plugin-capabilities.md` §2.1. The
/// caller in `loader.rs` prefixes it with `error: `.
const QUOTA_MSG: &str = "store quota exceeded (1 MiB)";

/// One plugin's keyed store, rooted at `<root>/<stem>/store.json`.
///
/// `root` is a parameter rather than a hardcoded `~/.nanopi/extensions`
/// precisely so tests can point it at a temp directory; production
/// callers get the real one from [`PluginStore::default_root`].
pub struct PluginStore {
    dir: PathBuf,
}

impl PluginStore {
    pub fn new(root: PathBuf, stem: &str) -> Self {
        Self {
            dir: root.join(stem),
        }
    }

    /// `$NANOPI_HOME/extensions`, or `~/.nanopi/extensions`.
    ///
    /// Goes through `paths::nanopi_home` because that function is the
    /// single owner of what "nanopi's home" means, and this was the one
    /// path in the program that reimplemented it. Reading `HOME`
    /// directly got two things wrong:
    ///
    /// - **`NANOPI_HOME` was ignored.** It is the documented way to
    ///   relocate nanopi's whole state, and the manual test plan leans
    ///   on it specifically to avoid touching a real `~/.nanopi` — so
    ///   plugin stores were the one thing that leaked into the user's
    ///   real home during testing, and two different nanopi homes
    ///   silently shared one store.
    /// - **Windows fell through to a RELATIVE path.** cmd and
    ///   PowerShell set `USERPROFILE`, never `HOME`, so the `None` arm
    ///   was the normal case there and the store landed in
    ///   `.\.nanopi\extensions` — wherever the user happened to be.
    ///   `paths::nanopi_home` uses `dirs::home_dir`, which is the only
    ///   thing that works there.
    ///
    /// The relative fallback is kept for the genuinely homeless case,
    /// matching how `crate::wasm::expand_path` degrades rather than
    /// panicking.
    pub fn default_root() -> PathBuf {
        match crate::paths::nanopi_home() {
            Some(home) => home.join("extensions"),
            None => PathBuf::from(".nanopi").join("extensions"),
        }
    }

    /// Where the JSON object lives. Public so tests and the startup
    /// notice can name it.
    pub fn file(&self) -> PathBuf {
        self.dir.join("store.json")
    }

    /// This plugin's value for `key`, or `""`.
    ///
    /// Absent, unreadable, empty and malformed all read as `""`. A
    /// hand-edited or torn `store.json` must not brick the plugin, and
    /// `""` is unambiguous as "nothing stored" because `""` is not
    /// valid JSON — a plugin storing JSON can always tell the two
    /// apart (`plugin-capabilities.md` §2.1).
    pub fn get(&self, key: &str) -> String {
        self.read_map()
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// Replace this plugin's value at `key`.
    ///
    /// `Ok(())` means the bytes are on the filesystem — there is no
    /// write-behind buffer to flush (invariant 8). The `Err` payload is
    /// the message body WITHOUT the `error: ` prefix; the caller adds
    /// it, matching `resolve_readable`.
    ///
    /// Every bound is checked BEFORE anything is written, and a refusal
    /// writes nothing at all: the plugin is told it failed and the
    /// store is exactly as it was.
    pub fn set(&self, key: &str, value: &str) -> Result<(), String> {
        if key.chars().count() > MAX_KEY_CHARS {
            return Err(format!(
                "store key too long ({} chars, limit {MAX_KEY_CHARS})",
                key.chars().count()
            ));
        }
        let mut map = self.read_map();
        // A replacement is not a new key, so it does not count against
        // the key cap — otherwise a plugin at the cap could never
        // update what it already stored.
        if !map.contains_key(key) && map.len() >= MAX_KEYS {
            return Err(format!(
                "store key limit exceeded ({MAX_KEYS} keys)"
            ));
        }
        map.insert(key.to_string(), value.to_string());
        let serialized = serde_json::to_string(&map)
            .map_err(|e| format!("store serialize failed: {e}"))?;
        if serialized.len() > MAX_STORE_BYTES {
            return Err(QUOTA_MSG.to_string());
        }
        self.commit(&serialized)
    }

    /// Read the whole object, degrading to empty on every failure. See
    /// `get` for why malformed is not an error.
    fn read_map(&self) -> BTreeMap<String, String> {
        let Ok(text) = std::fs::read_to_string(self.file()) else {
            return BTreeMap::new();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// Temp file + rename, in the same directory so the rename is
    /// atomic. A different directory would make it a copy on some
    /// filesystems and could fail across mount points.
    fn commit(&self, serialized: &str) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| {
            format!("cannot create store dir {}: {e}", self.dir.display())
        })?;
        let tmp = self.dir.join(format!(
            "store.json.tmp.{}-{}",
            std::process::id(),
            crate::util::uuid::v7()
        ));
        write_then_rename(&tmp, &self.file(), serialized)
    }
}

/// Split out so the atomicity test has something to name, and so the
/// error paths can clean up the temp file on the way out — a failed
/// commit must not leave litter beside `store.json`.
fn write_then_rename(tmp: &Path, final_path: &Path, serialized: &str) -> Result<(), String> {
    if let Err(e) = std::fs::write(tmp, serialized) {
        let _ = std::fs::remove_file(tmp);
        return Err(format!("cannot write store: {e}"));
    }
    if let Err(e) = std::fs::rename(tmp, final_path) {
        let _ = std::fs::remove_file(tmp);
        return Err(format!("cannot commit store: {e}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
