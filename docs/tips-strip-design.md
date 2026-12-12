# Tips in the thinking strip — implementation spec

Revised: 2026-12-12 — thinking text wins, tips fill the row only when there is no thinking text (waiting for the first token, or thinking with an empty `thinking_buf`); no start delay (`TIP_DELAY = 0`, 8 s rotation kept); C10 now tips `/usage`; thinking text now scrolls inside the strip (`flush_thinking_buf` is gone, commit 6ea1e67); file moved to `docs/`.

Status: approved design, not yet implemented. Audience: the engineer / AI
that implements it. Everything needed is in this file; where the source
disagreed with the original proposal, the source won and the deviation is
called out (search for **Deviation**).

All line numbers are as of `main` at the time of writing and are only
hints — locate code by the function / field names given.

---

## 1. Goal & non-goals

**Goal.** While the TUI is waiting for the model (the `⠙ thinking (4.1s)`
strip), show one rotating usage tip on the same row, to teach users the
keys, slash commands and main features of nanopi.

**Non-goals (explicitly out of scope).**

- No personalisation: tips are NOT filtered by "features the user already
  used". Every tip in the catalogue is eligible every turn.
- No network, no remote/updatable tip list, no disk persistence of tip
  state (rotation state is in-memory only).
- No scrolling / marquee animation. A tip is static for its 8 s slot.
- No new crate dependency (no `rand`, no `sys-locale`). `unicode-width`
  is already a direct dependency (`Cargo.toml`, `unicode-width = "0.2"`).
- No change to print mode (`nanopi -p`), agent children, the tool bar,
  the withdrawn/unsent-prompt and reports-waiting hints, or the
  thinking-text ticker (`✻ thinking · Ns · <scrolling thinking_buf>`,
  which takes precedence over tips whenever `thinking_buf` has text).

---

## 2. Current behaviour (verified)

| What | Where |
|---|---|
| 1-row activity strip | `src/mode/tui.rs`, `fn draw_status_strip(buf: &mut Buffer, area: Rect, app: &App)` (~line 7285), called from `draw_dock` as `draw_status_strip(buf, chunks[1], app)` (~line 6971). |
| Priority 1: tool running | If `app.tool_started_at` is `Some` **and** `app.pending_tool_calls.first()` is `Some`: fills the whole row with bg `Color::Indexed(24)` and draws `<braille> <leading><body>  Elapsed X.Xs`, then `return`s. |
| Priority 2: hints | Else if `app.chat_withdrawn` / `recovered_chats` → yellow withdrawn/unsent hint, `return`; else if `reports_waiting_hint(app.reports_waiting)` → yellow hint, `return`. |
| Priority 3: thinking | Else if `app.turn_started_at` is `Some(started)`: if `app.thinking_active`, draws `✻ thinking · {N}s` (`Indexed(108)` italic) plus, when `area.width >= THINKING_TICKER_MIN_WIDTH` and `thinking_started_at` is set, ` · {window}` (`thinking_ticker_text(&app.thinking_buf, …)`, DarkGray italic), then `return`s; otherwise (waiting for the first token) draws `format!("{} thinking ({:.1}s)", BRAILLE[frame], elapsed)` in `Indexed(108)` italic. |
| Priority 4: idle | Nothing drawn (blank). |
| Spinner frame | `SystemTime::now()` ms / 120 mod 10 over `BRAILLE` (10 frames, all 1 column wide). |
| Redraw clock | `tokio::time::interval(Duration::from_millis(120))` (~line 2897); on each tick the TUI redraws when `app.turn_started_at.is_some() \|\| app.tool_started_at.is_some() \|\| …` (~line 3070). So the strip already repaints every 120 ms during a turn — tips need no extra timer. |
| Turn start | `async fn handle_action`, arm `KeyAction::StartTurn(msg)` — the **only** production write `app.turn_started_at = Some(Instant::now())` (~line 4895), right after `app.status = Status::Streaming`. |
| Turn end | the agent-receiver wrap-up sets `app.turn_started_at = None` (~line 3136), together with `tool_started_at = None`, `status = Status::Idle`. |
| Thinking text | appended to `app.thinking_buf` by `note_thinking_delta` (newlines → spaces, last ~400 columns kept) and shown only as the scrolling ticker inside the strip; `end_thinking` clears it. Nothing reaches scrollback (`flush_thinking_buf` was removed in 6ea1e67). |
| Settings file | `src/settings_toml.rs`: `pub struct SettingsFile { thinking_level, hide_thinking, auto_compact, default_project_trust, keybindings }`, `#[serde(default)]`, `load()`, `save()` (rewrites via `toml_edit` with helpers `set_bool_opt` / `set_string_opt`), tests module with `save_and_load_roundtrip_scalars` using `crate::TempNanopiHome::new()`. |
| Settings menu | `src/mode/tui.rs` ~lines 155-208: `enum SettingsRow { Thinking, HideThinking, AutoCompact, DefaultTrust, Keybindings }`, `fn settings_row_label`, `fn build_settings_menu` (row array), `fn cycle_settings_row` (toggles + `settings_toml::save`). Opened by `KeyAction::ShowSettings` which does `app.settings_file = settings_toml::load()` (~line 4402). |
| **Caveat** | At startup (`run_tui_mode`, ~line 780) settings are loaded into a *local* `settings_file` used only for `app.bindings`; `app.settings_file` stays `SettingsFile::default()` until `/settings` is opened. Tips must not depend on that lazy load — see §5.6. |
| Keys | `src/keys.rs`: `enum ActionId { ThinkingCycle, ToolCancel, ExpandLastTool, ToggleAgentsStrip, NewlineInInput, OpenSlashPalette, OpenSettings }`; defaults in `KeyBindings::default()`: ThinkingCycle=`BackTab`, ToolCancel=`Esc`, ExpandLastTool=`ctrl+o`, ToggleAgentsStrip=`ctrl+g`, NewlineInInput=`ctrl+j`, OpenSlashPalette=`/`, OpenSettings=**unbound**. `impl Display for KeySpec` renders lowercase `ctrl+o`, `backtab`, `esc`, `/`. |
| Which bindings are live | Only `ThinkingCycle`, `ExpandLastTool`, `ToggleAgentsStrip` and (partly) `ToolCancel` are consulted through `app.bindings.matches(...)` in `interpret_key`. Esc-interrupt during streaming is hard-coded (`k.code == KeyCode::Esc`, ~line 1754); Ctrl+J newline is hard-coded in `src/render/text_buffer.rs`; `/` palette is `TextBuffer::slash_or_nothing`. |
| Slash commands | `fn slash_items()` (~line 210) is the built-in registry: `/model /new /resume /fork /session /name /copy /export /import /agents /compact /hotkeys /skills /tools /mcp /reload /settings /keybindings /orchestrator /profile /quit /exit`. Mirror list `crate::command::RESERVED_COMMAND_NAMES` (`src/command.rs`), kept in sync by an existing tui test. Skills appear as `/skill:<name>` (`skill_menu_items`). |
| Width helpers | `src/mode/agents_strip.rs`: `pub(crate) fn truncate_to_width(s, width) -> String` (CJK-safe, no ellipsis) and `pub(crate) fn display_width(s) -> usize`. |
| Draw tests | `src/mode/tui.rs` `mod tests` uses `mkapp()` + `Buffer::empty(Rect::new(0,0,80,24))` + `draw_dock(...)` and reads `buf[(x, y)].symbol()` (e.g. `agents_strip_shows_entries`). No `TestBackend` is needed. |
| Locale | No code reads `LANG` / `LC_*` today. |

**Deviation — `/todo`:** `/todo` is **not** a built-in command (it only
appears as a fake plugin command in a test). It is not in the catalogue.

**Deviation — settings key:** `OpenSettings` has no default binding, so
there is no "settings key" tip; `/settings` is tipped instead.

**Deviation — rebindable labels:** because ThinkingCycle, ExpandLastTool
and ToggleAgentsStrip can be rebound in `settings.toml`, tips naming them
use a `{key}` placeholder filled from `app.bindings` at draw time (§4.3),
instead of hard-coding `Shift+Tab` / `Ctrl+O` / `Ctrl+G`. Keys that are
hard-coded in the source (Esc, Ctrl+C, Ctrl+J, `/`, Esc-Esc, ↑/↓) are
written literally.

---

## 3. Behaviour spec

### 3.1 When a tip is shown

Rule: thinking text first; a tip fills the row only when there is no
thinking text, so the row is never just a bare counter. A tip is drawn
iff **all** hold:

1. The tool bar, withdrawn/unsent-prompt and reports-waiting branches
   did not fire (they keep absolute priority, unchanged).
2. `app.turn_started_at` is `Some(started)`, and either
   - `app.thinking_active` is false (waiting for the first token:
     tip follows `⠙ thinking (X.Xs)`), or
   - `app.thinking_active` is true but `app.thinking_buf.trim()` is
     empty (tip follows `✻ thinking · Ns`).
   When `thinking_buf` has text the scrolling ticker is drawn as before
   and no tip is shown.
3. `app.settings_file.show_tips != Some(false)` (default on). With tips
   off the strip is exactly the pre-tips behaviour.
4. No delay: `TIP_DELAY = 0`, a tip shows from the first frame of the turn.
5. The remaining width after the thinking text is `>= 24` columns
   (`TIP_MIN_WIDTH`, measured including the separator, see 3.3).
6. The catalogue is non-empty (always true in practice; `pick` must still
   handle `n == 0` by returning `None`).

Never shown: idle, tool bar, print mode / agent children (they never call
`draw_status_strip`), any menu-only state that does not have a turn.

### 3.2 Timing / rotation

- `TIP_DELAY = 0 s`, `TIP_PERIOD = 8 s` (constants in `tips.rs`). The
  delay constant is kept (at zero) so `pick` stays general.
- Elapsed is measured from `turn_started_at`, the same clock as the
  `thinking (X.Xs)` counter. The tip clock keeps running while a tool bar
  temporarily hides the tip, so when the thinking line comes back the tip
  is whatever slot the clock is in (no reset per tool call).
- Slot `k = (elapsed - TIP_DELAY) / 8 s` = `elapsed / 8 s` (integer division). Tip index
  `= (turn_start_index + k) % n`. Wraps around forever.
- `turn_start_index` is chosen once per turn at turn start: a pseudo-random
  value in `0..n` that is **never equal** to the previous turn's start
  index (if equal, use `(i + 1) % n`; when `n == 1` it stays 0).
- Pseudo-random source: xorshift64 over
  `SystemTime::now()` nanos XOR `(app.turn_count as u64).rotate_left(32)`
  XOR a constant (e.g. `0x9E37_79B9_7F4A_7C15`); if the result is 0 use the
  constant. No crate, no disk state.
- A turn cancelled and restarted quickly simply gets a new start index
  (different from the cancelled turn's) — no special handling.

### 3.3 Layout

Same row, to the right of the thinking text:

```
⠙ thinking (0.4s)  ·  Tip: Shift+Tab cycles the thinking level: Off → Minimal → … → Max
⠙ thinking (4.1s)  ·  提示：Shift+Tab 切换思考档位：Off → Minimal → … → Max
✻ thinking · 3s  ·  Tip: /compact compacts the context now to free up room   (thinking_buf empty)
✻ thinking · 3s · The user wants a summary of…                                (thinking_buf has text: no tip)
```

- `left` = the text the current branch actually draws: in the waiting
  branch `format!("{} thinking ({:.1}s)", BRAILLE[frame], elapsed)`, in
  the thinking branch `format!("✻ thinking · {N}s")`;
  `left_w = display_width(&left)`.
- `segment = format!("  ·  {prefix}{text}")` where `prefix` is `"Tip: "`
  (En) or `"提示："` (Zh, full-width colon, no trailing space) and `text`
  is the resolved tip text (§4.3).
- `avail = (area.width as usize).saturating_sub(left_w)`. If
  `avail < TIP_MIN_WIDTH (24)` → no tip.
- If `display_width(&segment) <= avail` draw it as is; otherwise draw
  `truncate_to_width(&segment, avail - 1) + "…"` (ellipsis is 1 column;
  CJK chars are 2 columns and `truncate_to_width` never splits one, so the
  result may be 1 column shorter than `avail` — fine).
- Style: `Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC)`
  (dim, like the thinking ticker). The label keeps its colour `Indexed(108)`.
- Draw as a second span of the same `Line`, i.e. build
  `Line::from(vec![Span::styled(left, think_style), Span::styled(tip, tip_style)])`
  and keep the existing `buf.set_line(area.x, area.y, &line, area.width)`
  (which clips at `area.width` anyway). Equivalent alternative:
  `buf.set_stringn(area.x + left_w as u16, area.y, &tip, avail, tip_style)`.
- The tip moves 1 column right when the counter grows from `9.9s` to
  `10.0s` (and at 100 s). Accepted; do not pad.
- `area.width == 0` or `area.height == 0`: return early before any
  drawing (the existing code is already safe via `set_line`, but the tip
  code must not underflow — use `saturating_sub` everywhere).

### 3.4 Language

`TipLang::{En, Zh}` resolved as:

1. `settings.toml` `tips_lang`: `"en"` → En, `"zh"` → Zh; `"auto"`,
   missing, or any other value (case-insensitive, trimmed) → step 2.
2. Env: first **non-empty** of `LC_ALL`, `LC_MESSAGES`, `LANG`; if it
   starts with `zh` (ASCII case-insensitive) → Zh, else En. All unset /
   empty → En.

Examples: `zh_CN.UTF-8` → Zh, `zh_TW` → Zh, `zh` → Zh, `ZH_cn` → Zh,
`en_US.UTF-8` → En, `C` → En, `POSIX` → En, `""` → En. `LC_ALL=""`
with `LANG=zh_CN.UTF-8` → Zh (empty is skipped).

Resolved once at startup and cached in `App.tips_lang`; re-resolved when
the user changes the `Tips language` settings row and whenever
`app.settings_file` is reloaded (`KeyAction::ShowSettings`). The env is
not re-read per frame.

### 3.5 Cost

Per frame: one `Duration` division, one array index, one `display_width`
of < 100 chars, an optional `{key}` replace. No allocation beyond two
small `String`s. Negligible against the existing 120 ms redraw.

---

## 4. Data model & module layout

### 4.1 New file `src/mode/tips.rs`

Register in `src/mode/mod.rs` as `pub mod tips;` (alphabetical, after
`print`).

```rust
//! Rotating usage tips shown in the thinking strip. Pure functions only;
//! drawing lives in `tui::draw_status_strip`. See docs/tips-strip-design.md.

use std::time::Duration;
use crate::keys::{ActionId, KeyBindings, KeySpec};

pub const TIP_DELAY: Duration = Duration::ZERO;
pub const TIP_PERIOD: Duration = Duration::from_secs(8);
pub const TIP_MIN_WIDTH: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipLang { En, Zh }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipCategory { Key, Command, Feature }

#[derive(Debug, Clone, Copy)]
pub struct Tip {
    pub id: &'static str,          // "K01", "C03", ...
    pub category: TipCategory,
    pub en: &'static str,          // may contain "{key}" iff `needs_action` is Some
    pub zh: &'static str,
    /// Built-in slash command named by the tip, e.g. Some("/compact").
    pub needs_cmd: Option<&'static str>,
    /// Rebindable action named by the tip; its current key replaces "{key}".
    pub needs_action: Option<ActionId>,
}

pub const TIPS: &[Tip] = &[ /* catalogue, §7, in table order */ ];
```

Public functions (all pure except `env_lang`):

```rust
/// First non-empty of (lc_all, lc_messages, lang); "zh*" → Zh else En.
pub fn lang_from_env_values(lc_all: Option<&str>, lc_messages: Option<&str>, lang: Option<&str>) -> TipLang;

/// Reads LC_ALL, LC_MESSAGES, LANG via std::env::var and calls the above.
pub fn env_lang() -> TipLang;

/// `setting` is settings.toml `tips_lang`. "en"/"zh" win; anything else → `env`.
pub fn resolve_lang(setting: Option<&str>, env: TipLang) -> TipLang;

/// xorshift64 → index in 0..n, never equal to `prev` when n > 1.
/// `n == 0` → 0 (caller never uses it then).
pub fn first_index(raw_seed: u64, n: usize, prev: Option<usize>) -> usize;

/// None before TIP_DELAY (never, it is 0) or when n == 0; else
/// Some((start + (elapsed - TIP_DELAY).as_millis() / TIP_PERIOD.as_millis()) % n).
pub fn pick(elapsed: Duration, start: usize, n: usize) -> Option<usize>;

/// Human label for a KeySpec: "Shift+Tab" for BackTab (with or without
/// SHIFT) and for shift+tab; otherwise title-case each `+`-part of the
/// Display form: "ctrl+o" → "Ctrl+O", "esc" → "Esc", "ctrl+shift+g" →
/// "Ctrl+Shift+G", "pageup" → "Pageup", "/" → "/".
pub fn key_label(spec: KeySpec) -> String;

/// Text of `tip` in `lang` with "{key}" replaced by `key_label` of the
/// current binding of `tip.needs_action`. Returns None if the action is unbound.
pub fn tip_text(tip: &Tip, lang: TipLang, bindings: &KeyBindings) -> Option<String>;

/// The whole right-hand segment "  ·  Tip: …" fitted to `avail` columns,
/// or None if avail < TIP_MIN_WIDTH. Adds "…" when truncated.
pub fn fit_segment(text: &str, lang: TipLang, avail: usize) -> Option<String>;
```

**Deviation from the proposed signature** `pick(elapsed, turn_seed, lang)
-> Option<&'static str>`: split into `first_index` (seed → start, done
once per turn), `pick` (index arithmetic) and `tip_text` (language +
`{key}` substitution). Each stays pure and individually testable, and the
key substitution needs `&KeyBindings`, which `pick` should not take.

`fit_segment` uses `crate::mode::agents_strip::{display_width,
truncate_to_width}` (already `pub(crate)`); do not write a new width
routine.

If `tip_text` returns `None` (action unbound by the user), the draw code
tries the next index (`(idx + 1) % n`) up to `n` times, then shows no tip.

### 4.2 Settings (`src/settings_toml.rs`)

Add to `SettingsFile` (after `hide_thinking`):

```rust
pub show_tips: Option<bool>,     // None = default = on
pub tips_lang: Option<String>,   // "auto" | "en" | "zh"; None = auto
```

`tips_lang` is deliberately a `String`, not a serde enum: a typo such as
`tips_lang = "cn"` must not make the whole file fail to parse (which
`load()` answers with `SettingsFile::default()`, losing keybindings).
Unknown values behave as `auto`.

In `save()` after `set_bool_opt(&mut doc, "hide_thinking", ...)`:

```rust
set_bool_opt(&mut doc, "show_tips", f.show_tips);
set_string_opt(&mut doc, "tips_lang", f.tips_lang.clone());
```

### 4.3 App state (`src/mode/tui.rs`, `struct App` ~line 1032 and `App::new` ~line 1259)

```rust
/// Catalogue index of this turn's first tip (tips::first_index at turn start).
tips_start: usize,               // init 0
/// Previous turn's `tips_start`, so consecutive turns open on different tips.
tips_prev_first: Option<usize>,  // init None
/// Cached tip language (tips::resolve_lang); refreshed on settings change.
tips_lang: crate::mode::tips::TipLang, // init tips::env_lang() in App::new
```

Add a helper next to `cycle_settings_row`:

```rust
fn refresh_tips_lang(app: &mut App) {
    app.tips_lang = crate::mode::tips::resolve_lang(
        app.settings_file.tips_lang.as_deref(),
        crate::mode::tips::env_lang(),
    );
}
```

---

## 5. Exact edit points

### 5.1 `src/mode/mod.rs`
Add `pub mod tips;`.

### 5.2 `src/mode/tips.rs` (new)
Everything in §4.1 + catalogue §7 + unit tests §8.1-8.4.

### 5.3 `src/settings_toml.rs`
- `SettingsFile`: two fields (§4.2).
- `save()`: two lines (§4.2).
- tests: extend round-trip (§8.5).

### 5.4 `src/mode/tui.rs` — settings menu (~lines 155-208)
- `enum SettingsRow { Thinking, HideThinking, ShowTips, TipsLang, AutoCompact, DefaultTrust, Keybindings }`.
- `settings_row_label`: labels keep the existing 24-column value column:
  - `SettingsRow::ShowTips => format!("Show tips               {}", if sf.show_tips.unwrap_or(true) { "on" } else { "off" })`
  - `SettingsRow::TipsLang => format!("Tips language           {}", sf.tips_lang.as_deref().map(str::trim).filter(|s| matches!(s.to_ascii_lowercase().as_str(), "en" | "zh")).map(|s| s.to_ascii_lowercase()).unwrap_or_else(|| "auto".into()))`
- `build_settings_menu`: row array becomes `[Thinking, HideThinking, ShowTips, TipsLang, AutoCompact, DefaultTrust, Keybindings]`.
- `cycle_settings_row`:
  - `ShowTips => { let c = app.settings_file.show_tips.unwrap_or(true); app.settings_file.show_tips = Some(!c); }`
  - `TipsLang =>` cycle `auto → en → zh → auto`, storing `Some("en")`, `Some("zh")`, and `Some("auto")` respectively (write `"auto"` explicitly so the file documents the choice); then `refresh_tips_lang(app)`.
  - Existing `settings_toml::save` call at the end stays.
- Check any `match` on `SettingsRow` elsewhere compiles (only these three functions and the `row == SettingsRow::Keybindings` check exist today).

### 5.5 `src/mode/tui.rs` — turn start (`handle_action`, arm `KeyAction::StartTurn`, ~line 4895)
Directly after `app.turn_started_at = Some(std::time::Instant::now());`
add the call `reset_tips_for_turn(app);` and define this helper next to
`refresh_tips_lang` (a separate fn so the §8.6 test can call it):

```rust
fn reset_tips_for_turn(app: &mut App) {
    let raw = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (app.turn_count as u64).rotate_left(32);
    app.tips_start = crate::mode::tips::first_index(raw, crate::mode::tips::TIPS.len(), app.tips_prev_first);
    app.tips_prev_first = Some(app.tips_start);
}
```

No reset at turn end is needed (tips only render while `turn_started_at`
is `Some`).

### 5.6 `src/mode/tui.rs` — startup (`run_tui_mode`, ~line 780)
After `app.bindings = crate::settings_toml::bindings_from(&settings_file);` add:

```rust
app.settings_file = settings_file;
refresh_tips_lang(&mut app);
```

(`settings_file` is not used after that line today; if the borrow checker
says otherwise, `.clone()` it.) Without this, `show_tips = false` in the
file would be ignored until `/settings` is opened.

### 5.7 `src/mode/tui.rs` — `KeyAction::ShowSettings` (~line 4402)
After `app.settings_file = crate::settings_toml::load();` add
`refresh_tips_lang(app);`.

### 5.8 `src/mode/tui.rs` — `draw_status_strip` thinking branches
Inside `if let Some(started) = app.turn_started_at { … }`, both branches
append the tip segment; the tip clock is always the turn clock
(`started.elapsed()`):

```rust
let turn_elapsed = started.elapsed();
let tip_style = Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC);
if app.thinking_active {
    let left = format!("✻ thinking · {thinking_elapsed}s");
    let mut spans = vec![Span::styled(left.clone(), think_style)];
    if app.thinking_buf.trim().is_empty() {
        // No thinking text yet: fill the row with a tip.
        if let Some(seg) = tip_segment(app, turn_elapsed, area.width as usize, &left) {
            spans.push(Span::styled(seg, tip_style));
        }
    } else if area.width >= THINKING_TICKER_MIN_WIDTH {
        /* existing ticker span, unchanged */
    }
    buf.set_line(area.x, area.y, &Line::from(spans), area.width);
    return;
}
let left = format!("{} thinking ({:.1}s)", BRAILLE[frame], turn_elapsed.as_secs_f64());
let mut spans = vec![Span::styled(left.clone(), think_style)];
if let Some(seg) = tip_segment(app, turn_elapsed, area.width as usize, &left) {
    spans.push(Span::styled(seg, tip_style));
}
buf.set_line(area.x, area.y, &Line::from(spans), area.width);
```

and add a private helper in `tui.rs` (kept separate so tests can call it
with a fixed `elapsed`):

```rust
/// Right-hand tip segment for the thinking strip, or None (§3.1).
fn tip_segment(app: &App, elapsed: std::time::Duration, width: usize, left: &str) -> Option<String> {
    use crate::mode::tips;
    if app.settings_file.show_tips == Some(false) { return None; }
    let n = tips::TIPS.len();
    let mut idx = tips::pick(elapsed, app.tips_start, n)?;
    let avail = width.saturating_sub(crate::mode::agents_strip::display_width(left));
    for _ in 0..n {
        if let Some(text) = tips::tip_text(&tips::TIPS[idx], app.tips_lang, &app.bindings) {
            return tips::fit_segment(&text, app.tips_lang, avail);
        }
        idx = (idx + 1) % n;
    }
    None
}
```

The tool-bar, withdrawn/unsent and reports-waiting branches above are
unchanged (they `return` first, so tips never appear with them).

### 5.9 Docs
- README.md: one short paragraph (e.g. under Quick start or a new
  "Settings" note) mentioning `show_tips` / `tips_lang` and the
  `/settings` rows. Optional but recommended.
- If `config.toml.example` / any settings.toml example documents
  `hide_thinking`, add the two keys next to it (today none does — grep
  `hide_thinking` outside `src/` before editing).

---

## 6. Config

`~/.nanopi/settings.toml` (or `$NANOPI_HOME/settings.toml`):

```toml
show_tips = true      # default true; false hides tips in the thinking strip
tips_lang = "auto"    # "auto" (default: LC_ALL → LC_MESSAGES → LANG, zh* → Chinese) | "en" | "zh"
```

`/settings` menu, after "Hide thinking output":

```
Thinking level          off
Hide thinking output    off
Show tips               on
Tips language           auto
Auto-compact            on
Default project trust   ask
Keybindings             >
```

Enter/Space on a row cycles it and saves immediately (existing behaviour
of `cycle_settings_row`).

---

## 7. Tip catalogue

40 tips. Strings are **exact** — copy them verbatim from the raw markdown
(`<name>` etc. are literal text, not HTML). `{key}` is replaced by
`tips::key_label` of the current binding of the tip's action; with default
bindings ThinkingCycle → `Shift+Tab`, ExpandLastTool → `Ctrl+O`,
ToggleAgentsStrip → `Ctrl+G`. Limits: English ≤ 70 display columns and
Chinese ≤ 80 display columns (≤ 40 CJK chars), both measured after
`{key}` substitution with default bindings and excluding the
`Tip: ` / `提示：` prefix. Category: key / command / feature.

Order in `TIPS` = table order. `needs` column: `cmd:/x` → `needs_cmd:
Some("/x")`; `action:X` → `needs_action: Some(ActionId::X)`; `-` → both None.
Literal keys in text (Esc, Ctrl+C, Ctrl+J, `/`, ↑ / ↓) are hard-coded in
the source and so are written literally.

| id | category | en | zh | needs |
|---|---|---|---|---|
| K01 | key | {key} cycles the thinking level: Off → Minimal → … → Max | {key} 切换思考档位：Off → Minimal → … → Max | action:ThinkingCycle |
| K02 | key | Esc or Ctrl+C interrupts the current turn | 按 Esc 或 Ctrl+C 中断当前这一轮 | - |
| K03 | key | {key} expands the last tool output into scrollback | {key} 展开最近一次工具调用的完整输出 | action:ExpandLastTool |
| K04 | key | {key} toggles details of the running agents | {key} 展开/收起运行中子代理的详情 | action:ToggleAgentsStrip |
| K05 | key | Ctrl+J inserts a newline; Enter sends the prompt | Ctrl+J 换行，Enter 发送 | - |
| K06 | key | Type / at the start of the input to open the command palette | 在输入框开头输入 / 打开命令面板 | - |
| K07 | key | Press Esc twice on an empty input to open the fork picker | 输入框为空时连按两次 Esc 打开分叉选择器 | - |
| K08 | key | ↑ / ↓ on an empty input recall your earlier prompts | 输入框为空时用 ↑ / ↓ 翻看历史输入 | - |
| C01 | command | /model switches to another model mid-session | /model 在会话中途切换模型 | cmd:/model |
| C02 | command | /compact compacts the context now to free up room | /compact 立即压缩上下文，腾出空间 | cmd:/compact |
| C03 | command | /resume opens a picker over your past sessions | /resume 从历史会话中挑一个继续 | cmd:/resume |
| C04 | command | /fork branches the session from a past turn | /fork 从某个历史轮次分叉出新会话 | cmd:/fork |
| C05 | command | /export saves the session as HTML, or JSONL for a .jsonl path | /export 把会话导出为 HTML，路径以 .jsonl 结尾则导出 JSONL | cmd:/export |
| C06 | command | /import <file.jsonl> loads a session from JSONL | /import <文件.jsonl> 从 JSONL 导入会话 | cmd:/import |
| C07 | command | /copy copies the last assistant reply | /copy 复制上一条助手回复 | cmd:/copy |
| C08 | command | /name <title> names this session; bare /name shows it | /name <标题> 给会话命名，不带参数则显示当前名称 | cmd:/name |
| C09 | command | /new starts a fresh session in this directory | /new 在当前目录开启一个新会话 | cmd:/new |
| C10 | command | /usage shows main and worker token usage | /usage 查看主代理和子代理的 token 用量 | cmd:/usage |
| C11 | command | /hotkeys lists all keyboard shortcuts | /hotkeys 列出全部快捷键 | cmd:/hotkeys |
| C12 | command | /keybindings lists your shortcuts and lets you rebind them | /keybindings 查看并重新绑定快捷键 | cmd:/keybindings |
| C13 | command | /reload reloads skills, config and settings without a restart | /reload 不重启即可重新加载技能、配置和设置 | cmd:/reload |
| C14 | command | /tools lists every tool the model can call and where it comes from | /tools 列出模型可调用的全部工具及其来源 | cmd:/tools |
| C15 | command | /skills lists loaded skills; run one with /skill:<name> | /skills 列出已加载的技能，用 /skill:<名称> 调用 | cmd:/skills |
| C16 | command | /mcp shows each MCP server's state, endpoint and tools | /mcp 查看各 MCP 服务器的状态、地址和工具 | cmd:/mcp |
| C17 | command | /agents inspects sub-agents; /agents stop <id> stops one | /agents 查看子代理，/agents stop <id> 停止某个 | cmd:/agents |
| C18 | command | /profile use <name> switches config profile without a restart | /profile use <名称> 不重启即可切换配置档 | cmd:/profile |
| C19 | command | /orchestrator off returns to the classic single-agent mode | /orchestrator off 切回经典的单代理模式 | cmd:/orchestrator |
| C20 | command | /settings changes thinking level, auto-compact, tips and more | /settings 调整思考档位、自动压缩、提示等设置 | cmd:/settings |
| F01 | feature | Orchestrator mode: the main agent briefs agents to edit files | 编排模式：主代理只调度，改文件交给派出的子代理 | - |
| F02 | feature | Esc stops only the main turn; dispatched agents keep running | Esc 只中断主代理这一轮，已派出的子代理继续运行 | - |
| F03 | feature | Add MCP servers in ~/.nanopi/mcp.json (Claude Code format) | 在 ~/.nanopi/mcp.json 配置 MCP 服务器，格式同 Claude Code | cmd:/mcp |
| F04 | feature | New skill: put a SKILL.md in ~/.nanopi/skills/<name>/ | 新增技能：把 SKILL.md 放进 ~/.nanopi/skills/<名称>/ | cmd:/skills |
| F05 | feature | ~/.nanopi/APPEND_SYSTEM.md is appended to the system prompt | ~/.nanopi/APPEND_SYSTEM.md 会追加到系统提示词之后 | - |
| F06 | feature | Shell hooks under [hooks.*] in config.toml can veto tool calls | config.toml 中 [hooks.*] 的 shell 钩子可以拦截工具调用 | - |
| F07 | feature | WASM extensions add tools and commands (build with --features wasm) | WASM 扩展可新增工具和命令（需用 --features wasm 构建） | - |
| F08 | feature | Several accounts? /profile create <name> sets up another profile | 有多个账号？用 /profile create <名称> 新建配置档 | cmd:/profile |
| F09 | feature | Model unknown to nanopi? Add it to custom in ~/.nanopi/models.json | 模型不在内置表里？把它加到 ~/.nanopi/models.json 的 custom | - |
| F10 | feature | With passwordless sudo, sudo commands wait for your y/n first | 有免密 sudo 时，sudo 命令会先等你按 y/n 确认 | - |
| F11 | feature | nanopi --continue resumes your most recent session | nanopi --continue 继续最近一次会话 | - |
| F12 | feature | nanopi -p "…" runs one prompt without the TUI, good for scripts | nanopi -p "…" 不进 TUI 只跑一次，适合脚本 | - |

Source of each fact: K01 `ShowHotkeys` list ("cycle thinking level (Off
→ Minimal → … → Max)"); K02 `interpret_key` Esc-during-streaming +
hotkeys "Ctrl+C same as Esc"; K03 hotkeys "expand last tool output into
scrollback"; K04 `KeyAction::ToggleAgentsStrip` + README Orchestrator
("Ctrl+G prints the full detail"); K05 `text_buffer.rs` Ctrl+J; K06
`slash_or_nothing`; K07 `interpret_key` Esc double-tap (500 ms) →
`OpenForkPicker`; K08 hotkeys "↑ / ↓ prompt history when editor empty";
C01-C20 `slash_items()` descriptions and `dispatch_slash` (C05: `/export`
→ HTML by default, `.jsonl` path → JSONL; C08: bare `/name` →
`ShowCurrentName`; C17: `parse_agents_args` `stop`); F01/F02 README
"Orchestrator mode"; F03 README "MCP servers"; F04 README "Skills"; F05
README "Custom system prompt"; F06 README "Hooks" (exit code 2 blocks);
F07 README "WASM extensions"; F08 README "Profiles"; F09 README "Model
catalogue" (`custom` wins over `builtin`); F10 README "sudo" (default
mode `ask`); F11/F12 README "Quick start" / "CLI".

---

## 8. Tests

All in `#[cfg(test)] mod tests` of the file named. No test touches the
real terminal or network.

### 8.1 `tips.rs` — `pick` / `first_index`
- `pick_immediate`: no delay — `pick(0s,0,40)` → Some(0),
  `pick(0s,7,40)` → Some(7).
- `pick_rotates_every_period`: start 5, n 40: 0s→5, 7.999s→5, 8s→6,
  16s→7.
- `pick_wraps`: start 39, n 40: 0s→39, 8s→0; n=3, start 2 at
  `8s*4` → `(2+4)%3 = 0`.
- `pick_empty_catalogue`: n 0 → None at any elapsed.
- `first_index_deterministic`: same `(seed, n, prev)` → same result, for
  several seeds; result always `< n`.
- `first_index_avoids_prev`: for seeds 0..1000, n=40, `prev =
  Some(first_index(seed, 40, None))` → `first_index(seed, 40, prev) !=
  prev.unwrap()`. n=1 → always 0; n=0 → 0 (no panic, no div-by-zero).
- `first_index_spreads`: over seeds 1..=400, n=40, at least 20 distinct
  results (guards against a constant generator).

### 8.2 `tips.rs` — locale
- `lang_from_env_values`: `(None,None,Some("zh_CN.UTF-8"))`→Zh;
  `Some("zh_TW")`→Zh; `Some("ZH_cn")`→Zh; `Some("en_US.UTF-8")`→En;
  `Some("C")`→En; `Some("")`→En; all None→En;
  `(Some(""),None,Some("zh_CN.UTF-8"))`→Zh (empty skipped);
  `(Some("en_US.UTF-8"),Some("zh_CN"),Some("zh_CN"))`→En (LC_ALL wins);
  `(None,Some("zh_CN.UTF-8"),Some("en_US"))`→Zh.
- `resolve_lang`: `Some("en")`+Zh env→En; `Some("zh")`+En→Zh;
  `Some(" ZH ")`→Zh; `Some("auto")`/`None`/`Some("cn")` → env value.
- Do **not** mutate process env in tests (other tests run in parallel);
  only test the pure function.

### 8.3 `tips.rs` — catalogue integrity
- `ids_unique_and_texts_nonempty`.
- `catalogue_cmds_exist`: every `needs_cmd` is in
  `crate::command::RESERVED_COMMAND_NAMES` (strip the leading `/`), and
  its text (en **and** zh) contains the command string (e.g. `/compact`).
  (`RESERVED_COMMAND_NAMES` is kept equal to `slash_items()` by an
  existing tui test, so this transitively checks the palette.)
- `catalogue_every_slash_word_is_real`: every token in en/zh matching
  `/[a-z]+` that is preceded by start-of-string or a space is either a
  reserved command or `/skill` (from `/skill:<name>`). Path-like tokens
  such as `~/.nanopi/...` are excluded by the "preceded by space/start
  and followed by space/end/`:`" rule; implement with a tiny manual
  scan or `regex` (already a dependency).
- `catalogue_actions_and_placeholders`: `tip.needs_action.is_some()` ⇔ both en
  and zh contain `{key}`; every `needs_action` appears in `ActionId::all()`;
  with `KeyBindings::default()` `tip_text` is `Some` and contains the
  default label (`Shift+Tab`, `Ctrl+O`, `Ctrl+G`) and no `{`.
- `catalogue_width_limits`: for every tip, after `tip_text` with default
  bindings: `display_width(en) <= 70`, `display_width(zh) <= 80`.
- `zh_texts_are_chinese`: every zh text contains at least one char in
  `'\u{4e00}'..='\u{9fff}'` (catches an untranslated copy).

### 8.4 `tips.rs` — `key_label` / `fit_segment`
- `key_label`: `BackTab+NONE`, `BackTab+SHIFT`, `"shift+tab"` → `"Shift+Tab"`;
  `"ctrl+o"` → `"Ctrl+O"`; `"esc"` → `"Esc"`; `"ctrl+shift+g"` → `"Ctrl+Shift+G"`.
- `tip_text_follows_rebind`: rebind ExpandLastTool to `ctrl+shift+e` via
  `KeyBindings::from_overrides` → K03 text starts with `Ctrl+Shift+E`;
  `unbind(ExpandLastTool)` → `tip_text` is None.
- `fit_segment_fits`: avail 200, En → exactly `"  ·  Tip: " + text`.
- `fit_segment_min_width`: avail 23 → None; avail 24 → Some, width ≤ 24.
- `fit_segment_truncates_ascii`: avail 30 on a long En text → ends with
  `…`, `display_width == 30`.
- `fit_segment_cjk_double_width`: Zh, avail 25: result ends with `…`,
  `display_width <= 25`, and contains no partial char (round-trips
  through `chars()`); a Zh text of width w with avail = prefix+w fits
  without `…`.

### 8.5 `settings_toml.rs`
- Extend `save_and_load_roundtrip_scalars` (or add
  `tips_settings_roundtrip`): `show_tips = Some(false)`, `tips_lang =
  Some("zh".into())` → save → load equal.
- `tips_settings_default_none`: missing file → both None.
- `unknown_tips_lang_does_not_break_file`: write
  `tips_lang = "cn"\nhide_thinking = true\n` → `load()` gives
  `tips_lang == Some("cn")` and `hide_thinking == Some(true)`.
- Always use `crate::TempNanopiHome::new()` like the existing tests.

### 8.6 `tui.rs` — draw tests (Buffer-based, existing style)
Helper in `mod tests`:

```rust
fn strip_row(app: &App, width: u16) -> String {
    let area = Rect::new(0, 0, width, 1);
    let mut buf = Buffer::empty(area);
    draw_status_strip(&mut buf, area, app);
    (0..width).map(|x| buf[(x, 0)].symbol()).collect::<String>()
}
fn started_ago(secs: u64) -> Option<std::time::Instant> {
    std::time::Instant::now().checked_sub(std::time::Duration::from_secs(secs))
}
```

(If `checked_sub` returns None on a freshly booted machine, skip the test
body with an early return.)

- `strip_shows_tip_while_waiting`: `mkapp()`, `turn_started_at =
  started_ago(5)`, `tips_start = 1`, `tips_lang = En`, width 120 → row
  contains `"thinking ("`, `"  ·  Tip: "` and the beginning (first 20
  chars) of TIPS[1].en (index stays 1 for elapsed < 8 s).
- `strip_tip_at_turn_start`: `turn_started_at = Some(Instant::now())`
  → row already has `"Tip:"` (no delay).
- `strip_tip_when_thinking_buf_empty`: `thinking_active = true`,
  `thinking_started_at = Some(now)`, `thinking_buf` empty (and `"   "`)
  → row has `"✻ thinking · "` and `"Tip:"`.
- `strip_thinking_text_beats_tip`: `thinking_active = true`,
  `thinking_buf = "pondering the question"` → row contains `"pondering"`
  and no `"Tip:"`.
- `strip_no_tip_when_disabled`: `settings_file.show_tips = Some(false)`
  → no `"Tip:"`.
- `strip_no_tip_when_narrow`: width 40 (left ≈ 17 → avail 23) → no
  `"Tip:"` and still contains `"thinking"`.
- `strip_truncates_with_ellipsis`: width 60 → contains `"…"`, and the
  row's display width (sum of symbols) ≤ 60.
- `strip_zh_tip`: `tips_lang = Zh` → contains `"提示："`.
- `strip_tool_bar_has_priority`: set `tool_started_at = Some(now)` and
  push one `pending_tool_calls` entry (`("id".into(), PendingBar {
  leading: " $ ".into(), body: "ls".into() })`) → contains `"Elapsed"`,
  no `"Tip:"`.
- `strip_idle_blank`: `turn_started_at = None` → row is all spaces.
- `strip_zero_width_no_panic`: `Rect::new(0,0,0,1)` with a running turn.
- `turn_start_rotates_first_tip` (unit-level, no async): simulate two
  turn starts by calling the same code as §5.5 (extract it into
  `fn reset_tips_for_turn(app: &mut App)` so the test can call it) →
  the two `tips_start` values differ and `tips_prev_first` tracks.
- `settings_menu_has_tip_rows`: `build_settings_menu(&SettingsFile::default())`
  item labels include `"Show tips               on"` and
  `"Tips language           auto"`, ordered right after
  `"Hide thinking output"`; `cycle_settings_row(app, SettingsRow::TipsLang)`
  three times goes en → zh → auto and updates `app.tips_lang`
  (wrap the test in `crate::TempNanopiHome::new()` because the cycle
  saves the file).


---

## 9. Acceptance checklist (manual)

1. `cargo test` green; `cargo clippy` adds no new warnings.
2. `nanopi`, ask something slow (e.g. "think hard about …"). The
   strip shows `⠙ thinking (X.Xs)  ·  Tip: …` (grey italic tip) from
   the first frame; it changes at ~8 s, ~16 s, …. While thinking text
   streams, the scrolling ticker replaces the tip; if a thinking block
   has started but no text has arrived yet, `✻ thinking · Ns  ·  Tip: …`.
3. While a tool runs, the blue tool bar shows with no tip; after the tool
   finishes, the thinking line returns with a tip.
4. Send two prompts in a row: the first tip of turn 2 differs from turn 1.
5. Shrink the terminal to ~60 columns: the tip ends with `…`; at ~40
   columns no tip, thinking counter intact; no panic at 1-2 columns.
6. `LANG=zh_CN.UTF-8 nanopi` → `提示：…` in Chinese; `LANG=C nanopi` →
   English; `tips_lang = "en"` with zh `LANG` → English.
7. `/settings` → "Show tips" off → no tips on the next turn; restart
   nanopi → still off (persisted, and honoured at startup without opening
   `/settings`). "Tips language" cycles auto/en/zh and takes effect on
   the next frame.
8. Rebind `expand_last_tool = "ctrl+shift+e"` in `[keybindings]`; the
   K03 tip reads `Ctrl+Shift+E expands …`.
9. `nanopi -p "say hi"` prints no tip and no strip (unchanged output).

---

## 10. Risks & out of scope

- Out of scope: personalisation ("already used" filtering), network /
  remote tips, disk persistence of rotation, scrolling animation, any new
  dependency, tips in print mode or agent children, tips in the tool bar
  or idle strip.
- Risk: catalogue drift when a command or key is renamed — mitigated by
  the §8.3 integrity tests (fail the build of tests, not runtime).
- Risk: user rebinds a key → handled by `{key}` substitution; unbound
  action → tip skipped.
- Risk: tips distract — default on per user decision; one switch turns
  them off.
- Risk: `NewlineInInput` / `OpenSlashPalette` rebinds are not honoured
  by the input code today, so K05/K06 hard-code `Ctrl+J` and `/`. If a
  later change wires those bindings, convert K05/K06 to `{key}` tips.

---

## 11. Implementation order & size

1. `src/mode/tips.rs` with types, pure fns, catalogue, tests §8.1-8.4
   (~350 lines incl. ~150 test lines). `cargo test tips`.
2. `settings_toml.rs` fields + save + tests §8.5 (~40 lines).
3. `tui.rs`: App fields, `refresh_tips_lang`, `reset_tips_for_turn`,
   startup + ShowSettings hooks, settings rows (~50 lines).
4. `tui.rs`: `draw_status_strip` + `tip_segment` + draw tests §8.6
   (~40 + ~120 test lines).
5. README note; manual checklist §9.

Total ≈ 600 lines, about two thirds tests/catalogue. One commit per step
or one feature commit; either is fine.
