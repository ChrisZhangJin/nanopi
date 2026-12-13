//! Multi-line text buffer for the TUI input box.
//!
//! Emacs-style keybindings, single kill-ring slot, undo stack, and
//! a cursor tracked as `(row, col)` where col is a **byte** offset
//! into `lines[row]` (all our terminal ops are ASCII-safe with the
//! occasional multi-byte char — we grapheme-count on render, not
//! here).
//!
//! Keys (see `handle_key`):
//!   Enter                        submit (returns Submit action to caller)
//!   Shift+Enter / Alt+Enter      insert newline
//!   Backspace                    delete char before cursor
//!   Delete                       delete char at cursor
//!   ← / →                        move cursor
//!   Home / End                   line start / end
//!   Ctrl-A / Ctrl-E              line start / end (Emacs)
//!   Ctrl-K                       kill to end of line (into kill ring)
//!   Ctrl-U                       kill from cursor to start of line
//!   Ctrl-W                       kill previous word
//!   Ctrl-Y                       yank (paste kill ring)
//!   Alt-B / Alt-F                move by word
//!   Ctrl-- / Ctrl-_ / Ctrl-Z     undo (fish-style: word-coalesced)
//!
//! Undo model mirrors PI (see `packages/tui/src/components/editor.ts`):
//! consecutive word chars coalesce into one undo unit; each whitespace
//! run gets its own snapshot; every mutating non-typing op (kill, yank,
//! paste, backspace, newline) always snapshots. Cursor motion resets
//! the coalesce state without snapshotting. No redo.
//!
//! Paste chips: a long paste (see [`paste_is_long`]) or a pasted image
//! path is stored in the buffer as ONE private-use character that stands
//! for the original text. The editor shows it as `[paste#N · N lines]` /
//! `[image#N]` ([`TextBuffer::display`]); cursor motion, Backspace and
//! Delete treat it as a single character, so it moves and dies whole.
//! [`TextBuffer::as_string`] — what Enter submits and history records —
//! expands every chip back to the original text, so nothing is lost on
//! submit, on Esc withdrawal, on history recall or on ↑ retrieval (those
//! all carry the expanded text).
//!
//! Non-goals: multi-slot kill ring, redo, search, IME.

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// What the outer event loop should do after handling a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Consumed; state may have changed but nothing else to do.
    Nothing,
    /// User pressed Enter without a modifier: submit the whole buffer.
    Submit(String),
    /// Ctrl-C — outer loop decides what "cancel" means in context.
    Cancel,
    /// Ctrl-D on an empty buffer — exit.
    Exit,
    /// Buffer became `/…` on the first line — outer loop may want to
    /// open a slash-command palette. Also fired on each keystroke while
    /// the first char stays `/`, so the palette can filter.
    SlashChanged(String),
}

/// Cap for the in-memory prompt history. PI uses 100 (see
/// `packages/tui/src/components/editor.ts:403-406`); matching keeps
/// the muscle memory identical between the two tools.
const HISTORY_CAP: usize = 100;

/// A paste of at least this many lines becomes a chip.
pub const PASTE_CHIP_MIN_LINES: usize = 5;
/// …as does a paste of at least this many characters.
pub const PASTE_CHIP_MIN_CHARS: usize = 1000;

/// Chips live in the buffer as one char from Supplementary Private Use
/// Area-A: `CHIP_BASE + index into the chip table`. Text that arrives
/// from outside never keeps such a char (see [`scrub`]), so a char in
/// this range in `lines` is always one of ours.
const CHIP_BASE: u32 = 0xF0000;
const CHIP_LAST: u32 = 0xFFFFD;

fn is_chip_char(c: char) -> bool {
    (CHIP_BASE..=CHIP_LAST).contains(&(c as u32))
}

/// Replace any chip-range char in outside text with U+FFFD so typed or
/// pasted text can never forge a chip.
fn scrub(s: &str) -> std::borrow::Cow<'_, str> {
    if s.chars().any(is_chip_char) {
        s.chars()
            .map(|c| if is_chip_char(c) { '\u{FFFD}' } else { c })
            .collect::<String>()
            .into()
    } else {
        s.into()
    }
}

/// Should this (already line-ending-normalized) paste collapse to a chip?
pub fn paste_is_long(normalized: &str) -> bool {
    normalized.lines().count() >= PASTE_CHIP_MIN_LINES
        || normalized.chars().count() >= PASTE_CHIP_MIN_CHARS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipKind {
    Paste,
    Image,
}

#[derive(Debug, Clone)]
struct Chip {
    /// What the editor shows in place of the original.
    label: String,
    /// The original text, expanded on submit.
    original: String,
}

#[derive(Debug, Clone, Default)]
pub struct TextBuffer {
    lines: Vec<String>,
    /// (row, byte column) — column is a byte offset, not a char count.
    cursor: (usize, usize),
    kill_ring: String,
    undo_stack: Vec<UndoSnapshot>,
    /// What the previous key did — drives fish-style coalescing so
    /// runs of word chars merge into one undo unit.
    last_op: LastOp,
    /// Ring of previously-submitted prompts (oldest first, newest
    /// last). Capped at HISTORY_CAP entries.
    history: Vec<String>,
    /// When `Some(i)`, the editor is currently showing `history[i]`;
    /// Up/Down keep navigating and Enter submits that recalled text.
    /// `None` means the user is composing a fresh prompt.
    history_index: Option<usize>,
    /// Snapshot of whatever was in the editor at the moment we
    /// entered history mode, so Down past the newest entry restores
    /// it. PI calls this `historyDraft`.
    history_draft: String,
    /// When set, history is persisted to this file (one JSON string per
    /// line, so multi-line prompts survive). Loaded on construction;
    /// each submit APPENDS one line, so several nanopi windows sharing
    /// the file add to it instead of overwriting each other.
    history_path: Option<PathBuf>,
    /// Chips referenced from `lines` (and from undo snapshots, the kill
    /// ring and the history draft). Append-only until `clear()`.
    chips: Vec<Chip>,
    /// Per-kind counters for the `#N` in labels; reset by `clear()`.
    paste_seq: usize,
    image_seq: usize,
}

/// Append one entry to the history file (created owner-only: prompts can
/// contain things people would rather not share). Best-effort — a
/// history that cannot be written must never cost the user a prompt.
fn append_history(path: &std::path::Path, entry: &str) {
    use std::io::Write;
    let Ok(line) = serde_json::to_string(entry) else {
        return;
    };
    if let Some(dir) = path.parent() {
        // Owner-only for the directories this creates (the per-workspace
        // `history/`); existing ones are left as they are.
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let _ = builder.create(dir);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(path) {
        // One write per entry, so concurrent appenders don't interleave.
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

/// The entries in a history file's text, oldest first: one JSON string
/// per line (anything else taken verbatim), blank and consecutive
/// duplicates dropped.
fn parse_history(contents: &str) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for line in contents.lines() {
        let entry = serde_json::from_str::<String>(line).unwrap_or_else(|_| line.to_string());
        let entry = entry.trim();
        if !entry.is_empty() && all.last().map(String::as_str) != Some(entry) {
            all.push(entry.to_string());
        }
    }
    all
}

/// Keep the history file at most [`HISTORY_CAP`] lines: once it passes
/// that, the oldest entries roll off. Re-read rather than taken from
/// memory, so entries other windows appended are kept.
fn trim_history_file(path: &std::path::Path) {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return;
    };
    if contents.lines().count() <= HISTORY_CAP {
        return;
    }
    let mut all = parse_history(&contents);
    if all.len() > HISTORY_CAP {
        all.drain(0..all.len() - HISTORY_CAP);
    }
    rewrite_history(path, &all);
}

/// Replace the history file with exactly `entries`, via a temp file and
/// a rename so a crash never leaves it half-written.
fn rewrite_history(path: &std::path::Path, entries: &[String]) {
    let body: String = entries
        .iter()
        .filter_map(|e| serde_json::to_string(e).ok())
        .map(|l| l + "\n")
        .collect();
    let _ = crate::util::fsx::atomic_write_private(path, body.as_bytes());
}

#[derive(Debug, Clone)]
struct UndoSnapshot {
    lines: Vec<String>,
    cursor: (usize, usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LastOp {
    /// Fresh buffer, or the last op was a non-typing mutation / cursor
    /// motion. Next typed char will snapshot before inserting.
    #[default]
    Other,
    /// Last char was a word char in a contiguous run. Next word char
    /// does NOT snapshot; next non-word char does.
    TypingWord,
    /// Last char was whitespace/punctuation. Next word char does NOT
    /// snapshot (the space's own snapshot already covers "before this
    /// space + everything after"). Non-word chars still snapshot.
    TypingNonWord,
}

impl TextBuffer {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            cursor: (0, 0),
            kill_ring: String::new(),
            undo_stack: Vec::new(),
            last_op: LastOp::Other,
            history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            history_path: None,
            chips: Vec::new(),
            paste_seq: 0,
            image_seq: 0,
        }
    }

    /// Create a TextBuffer whose history is persisted at `path`.
    /// Loads the newest `HISTORY_CAP` entries on creation; each submit
    /// appends one. A file that has grown well past the cap (appends
    /// from many sessions) is rewritten down to the cap here.
    pub fn with_history(path: PathBuf) -> Self {
        let mut buf = Self::new();
        buf.history_path = Some(path.clone());
        if let Ok(contents) = std::fs::read_to_string(&path) {
            let mut all = parse_history(&contents);
            if all.len() > HISTORY_CAP {
                all.drain(0..all.len() - HISTORY_CAP);
            }
            if contents.lines().count() > HISTORY_CAP {
                rewrite_history(&path, &all);
            }
            buf.history = all;
        }
        buf
    }

    /// Full buffer joined with `\n`, every chip expanded to the original
    /// text it stands for. This is what gets submitted and recorded.
    pub fn as_string(&self) -> String {
        self.expand(&self.lines.join("\n"))
    }

    /// Replace each chip char in `s` with its original text.
    fn expand(&self, s: &str) -> String {
        if !s.chars().any(is_chip_char) {
            return s.to_string();
        }
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match self.chip_of(c) {
                Some(chip) => out.push_str(&chip.original),
                None if is_chip_char(c) => out.push('\u{FFFD}'),
                None => out.push(c),
            }
        }
        out
    }

    fn chip_of(&self, c: char) -> Option<&Chip> {
        is_chip_char(c)
            .then(|| self.chips.get((c as u32 - CHIP_BASE) as usize))
            .flatten()
    }

    /// True when the very first character is a chip: the buffer then
    /// starts with an object, not with text, so it is never a slash command.
    pub fn starts_with_chip(&self) -> bool {
        self.lines[0].chars().next().is_some_and(is_chip_char)
    }

    /// True while the buffer holds at least one chip.
    pub fn has_chips(&self) -> bool {
        self.lines.iter().any(|l| l.chars().any(is_chip_char))
    }

    /// The lines to draw and the cursor in them: chips shown as their
    /// labels, the cursor `(row, byte col)` mapped into the shown text
    /// (a cursor on a chip sits at the start of its label).
    pub fn display(&self) -> (Vec<String>, (usize, usize)) {
        let mut out = Vec::with_capacity(self.lines.len());
        let mut cursor = (0, 0);
        for (row, line) in self.lines.iter().enumerate() {
            let mut shown = String::with_capacity(line.len());
            for (i, c) in line.char_indices() {
                if row == self.cursor.0 && i == self.cursor.1 {
                    cursor = (row, shown.len());
                }
                match self.chip_of(c) {
                    Some(chip) => shown.push_str(&chip.label),
                    None if is_chip_char(c) => shown.push('\u{FFFD}'),
                    None => shown.push(c),
                }
            }
            if row == self.cursor.0 && self.cursor.1 >= line.len() {
                cursor = (row, shown.len());
            }
            out.push(shown);
        }
        (out, cursor)
    }

    /// True when there's nothing typed.
    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn cursor(&self) -> (usize, usize) {
        self.cursor
    }

    fn snapshot(&mut self) {
        // Cap the stack so pathological typing doesn't eat memory.
        const MAX_UNDO: usize = 32;
        if self.undo_stack.len() >= MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(UndoSnapshot {
            lines: self.lines.clone(),
            cursor: self.cursor,
        });
    }

    fn undo(&mut self) {
        if let Some(snap) = self.undo_stack.pop() {
            self.lines = snap.lines;
            self.cursor = snap.cursor;
        }
        // Reset the coalesce state so the next typed char begins a fresh
        // undo unit; otherwise "type, undo, type" would silently merge.
        self.last_op = LastOp::Other;
    }

    pub fn clear(&mut self) {
        self.lines = vec![String::new()];
        self.cursor = (0, 0);
        self.undo_stack.clear();
        self.last_op = LastOp::Other;
        // history is intentionally preserved — clearing on cancel /
        // submit / palette-open must not wipe recall data.
        self.history_index = None;
        self.history_draft.clear();
        self.chips.clear();
        self.paste_seq = 0;
        self.image_seq = 0;
    }

    /// Push a submitted prompt onto the history ring. Blank text and
    /// exact-duplicate consecutive entries are skipped (bash-style).
    /// Older entries drop off the front once we exceed HISTORY_CAP.
    /// Also called by the TUI for lines the slash palette consumed
    /// (`/profile` chosen from the menu), which never reach `Submit`.
    pub fn push_history(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(|s| s == trimmed).unwrap_or(false) {
            return;
        }
        self.history.push(trimmed.to_string());
        if self.history.len() > HISTORY_CAP {
            let excess = self.history.len() - HISTORY_CAP;
            self.history.drain(0..excess);
        }
        if let Some(path) = &self.history_path {
            append_history(path, trimmed);
            trim_history_file(path);
        }
    }

    /// Load `text` into the editor, replacing everything and leaving
    /// the cursor at end-of-content. Used by history navigation.
    fn load_from_history(&mut self, text: &str) {
        // Loaded text is plain (history and drafts hold expanded
        // originals), so any chips of the content being replaced are dead.
        self.chips.clear();
        let text = scrub(text);
        self.lines = if text.is_empty() {
            vec![String::new()]
        } else {
            text.split('\n').map(|s| s.to_string()).collect()
        };
        let last_row = self.lines.len().saturating_sub(1);
        let last_col = self.lines[last_row].len();
        self.cursor = (last_row, last_col);
        self.undo_stack.clear();
        self.last_op = LastOp::Other;
    }

    /// Restore already-normalized editor content, byte for byte, without
    /// going through bracketed-paste normalization or changing history.
    pub(crate) fn restore_draft(&mut self, text: &str) {
        self.exit_history_mode();
        self.load_from_history(text);
    }

    /// Put `text` in front of whatever is in the editor, as whole
    /// lines, and leave the cursor at the end of the inserted text —
    /// right where the old content now begins, so the draft that was
    /// already there stays under the cursor's line and the retrieved
    /// text is what gets edited.
    ///
    /// Used by ↑ on the first line to take waiting steering messages
    /// back out of the pending ledger. Exits history mode (the buffer
    /// is being edited now, not recalled) and records an undo point,
    /// like every other content mutation.
    pub(crate) fn prepend_text(&mut self, text: &str) {
        self.snapshot();
        self.exit_history_mode();
        let text = scrub(text);
        let inserted: Vec<String> = text.split('\n').map(str::to_string).collect();
        let inserted_rows = inserted.len();
        let mut new_lines = inserted;
        if !(self.lines.len() == 1 && self.lines[0].is_empty()) {
            new_lines.append(&mut self.lines);
        }
        self.lines = new_lines;
        // End of the LAST INSERTED line: the retrieved text is where
        // the cursor belongs (that is what is being edited), with the
        // old draft still on the line below it.
        self.cursor = (inserted_rows - 1, self.lines[inserted_rows - 1].len());
        self.last_op = LastOp::Other;
    }

    /// Called at the start of every content mutation. If the buffer
    /// was showing a recalled history entry, the user is now editing
    /// that text — exit history mode so a subsequent Down doesn't
    /// clobber their edits by re-loading the recalled snapshot.
    fn exit_history_mode(&mut self) {
        self.history_index = None;
        self.history_draft.clear();
    }

    /// Move the cursor `delta` lines, keeping its column (in characters,
    /// clamped to the target line's length).
    fn move_row(&mut self, delta: isize) {
        self.last_op = LastOp::Other;
        let (row, col) = self.cursor;
        let target = row.saturating_add_signed(delta).min(self.lines.len() - 1);
        let chars = self.lines[row][..col].chars().count();
        let line = &self.lines[target];
        let byte = line
            .char_indices()
            .nth(chars)
            .map_or(line.len(), |(i, _)| i);
        self.cursor = (target, byte);
    }

    /// While browsing history: `(position, total)`, 1-based and counted
    /// from the oldest entry, for the `History 98/100` label.
    pub fn history_position(&self) -> Option<(usize, usize)> {
        self.history_index.map(|i| (i + 1, self.history.len()))
    }

    /// Up-arrow: step back one entry in history (or enter it from a
    /// fresh buffer). No-op if we're already at the oldest entry.
    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let target = match self.history_index {
            None => {
                self.history_draft = self.as_string();
                self.history.len() - 1
            }
            Some(0) => return, // already oldest
            Some(i) => i - 1,
        };
        self.history_index = Some(target);
        let text = self.history[target].clone();
        self.load_from_history(&text);
    }

    /// Down-arrow: step forward one entry, or restore the draft if
    /// we've moved past the newest entry.
    fn history_next(&mut self) {
        let Some(i) = self.history_index else { return };
        if i + 1 < self.history.len() {
            self.history_index = Some(i + 1);
            let text = self.history[i + 1].clone();
            self.load_from_history(&text);
        } else {
            self.history_index = None;
            let draft = std::mem::take(&mut self.history_draft);
            self.load_from_history(&draft);
        }
    }

    /// Normalize text for buffer storage: CRLF and bare CR both become
    /// LF, and tabs expand to four spaces.
    ///
    /// Bare CR is the load-bearing case. A terminal in raw mode encodes
    /// line breaks inside a bracketed paste as CR, not LF, and crossterm
    /// hands `Event::Paste` the payload bytes verbatim — it does no
    /// newline translation. Without this, a pasted paragraph collapses
    /// into one row holding literal CR control characters: unreadable in
    /// the input box, and sent to the model with the CRs still in it.
    ///
    /// Mirrors PI's `Editor.normalizeText` in
    /// `packages/tui/src/components/editor.ts`, which applies the same
    /// three rewrites on its insertion path.
    fn normalize_pasted(s: &str) -> String {
        s.replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ")
    }

    /// Insert a string at the cursor. Newlines break into new lines.
    /// Used by bracketed-paste to inject clipboard content — treated as
    /// an atomic op (one snapshot, does not coalesce with typing).
    pub fn insert_str(&mut self, s: &str) {
        self.exit_history_mode();
        self.snapshot();
        let s = Self::normalize_pasted(s);
        let s = scrub(&s);
        self.insert_raw(&s);
        self.last_op = LastOp::Other;
    }

    /// Bracketed-paste entry point. A long paste ([`paste_is_long`])
    /// becomes one `[paste#N · N lines]` chip that expands to the original
    /// text on submit; anything shorter is inserted as plain text exactly
    /// like [`insert_str`]. Line endings are normalized to LF either way;
    /// a chip keeps tabs and every other byte as pasted.
    pub fn paste(&mut self, s: &str) {
        let norm = s.replace("\r\n", "\n").replace('\r', "\n");
        if paste_is_long(&norm) {
            let lines = norm.split('\n').count();
            if self.insert_chip(ChipKind::Paste, scrub(&norm).into_owned(), lines) {
                return;
            }
        }
        self.insert_str(s);
    }

    /// Insert an `[image#N]` chip standing for `original` (the pasted
    /// text, normally the path of an image file) — submitted verbatim.
    pub fn paste_image(&mut self, original: &str) {
        if !self.insert_chip(ChipKind::Image, scrub(original).into_owned(), 1) {
            self.insert_str(original);
        }
    }

    /// Returns false (nothing inserted) when the chip table is full.
    fn insert_chip(&mut self, kind: ChipKind, original: String, lines: usize) -> bool {
        let Some(c) =
            char::from_u32(CHIP_BASE + self.chips.len() as u32).filter(|c| is_chip_char(*c))
        else {
            return false;
        };
        let label = match kind {
            ChipKind::Paste => {
                self.paste_seq += 1;
                let unit = if lines == 1 { "line" } else { "lines" };
                format!("[paste#{} · {lines} {unit}]", self.paste_seq)
            }
            ChipKind::Image => {
                self.image_seq += 1;
                format!("[image#{}]", self.image_seq)
            }
        };
        self.exit_history_mode();
        self.snapshot();
        self.chips.push(Chip { label, original });
        let (row, col) = self.cursor;
        self.lines[row].insert(col, c);
        self.cursor.1 = col + c.len_utf8();
        self.last_op = LastOp::Other;
        true
    }

    // ─── Cursor motion ─────────────────────────────────────────────

    fn line(&self) -> &str {
        &self.lines[self.cursor.0]
    }

    /// True for chars that merge into contiguous undo runs. Matches
    /// the word-motion definition used by Ctrl-W / Alt-B / Alt-F.
    fn is_word_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    fn move_left(&mut self) {
        self.last_op = LastOp::Other;
        let (row, col) = self.cursor;
        if col > 0 {
            // Move back one char boundary (UTF-8-safe).
            let line = self.lines[row].clone();
            let prev = line[..col]
                .char_indices()
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.cursor.1 = prev;
        } else if row > 0 {
            let prev_row = row - 1;
            let new_col = self.lines[prev_row].len();
            self.cursor = (prev_row, new_col);
        }
    }

    fn move_right(&mut self) {
        self.last_op = LastOp::Other;
        let (row, col) = self.cursor;
        let line_len = self.lines[row].len();
        if col < line_len {
            let rest = &self.lines[row][col..];
            let step = rest
                .char_indices()
                .nth(1)
                .map(|(i, _)| i)
                .unwrap_or_else(|| rest.len());
            self.cursor.1 = col + step;
        } else if row + 1 < self.lines.len() {
            self.cursor = (row + 1, 0);
        }
    }

    fn move_line_start(&mut self) {
        self.last_op = LastOp::Other;
        self.cursor.1 = 0;
    }

    fn move_line_end(&mut self) {
        self.last_op = LastOp::Other;
        self.cursor.1 = self.line().len();
    }

    fn move_word_left(&mut self) {
        self.last_op = LastOp::Other;
        // Walk left through whitespace, then through non-whitespace.
        while self.cursor.1 > 0 {
            self.move_left();
            let ch = self.line()[self.cursor.1..].chars().next();
            if ch.map(Self::is_word_char).unwrap_or(false) {
                // Continue until we hit non-word or start of line.
            } else {
                break;
            }
        }
    }

    fn move_word_right(&mut self) {
        self.last_op = LastOp::Other;
        while self.cursor.1 < self.line().len() {
            let ch = self.line()[self.cursor.1..].chars().next();
            self.move_right();
            if ch.map(|c| !Self::is_word_char(c)).unwrap_or(false) {
                break;
            }
        }
    }

    // ─── Mutations ─────────────────────────────────────────────────

    fn insert_char(&mut self, c: char) {
        // Typed text can never forge a chip.
        let c = if is_chip_char(c) { '\u{FFFD}' } else { c };
        self.exit_history_mode();
        // Fish-style coalescing:
        //   word char  → snapshot only if the previous op was Other
        //                (i.e. this starts a new typing run). Consecutive
        //                word chars merge; a preceding whitespace snap
        //                already covers "before this run".
        //   non-word   → always snapshot (each punctuation/space stands
        //                alone; the following word run coalesces with it).
        if Self::is_word_char(c) {
            if self.last_op == LastOp::Other {
                self.snapshot();
            }
            self.last_op = LastOp::TypingWord;
        } else {
            self.snapshot();
            self.last_op = LastOp::TypingNonWord;
        }
        let (row, col) = self.cursor;
        self.lines[row].insert(col, c);
        self.cursor.1 = col + c.len_utf8();
    }

    fn insert_newline(&mut self) {
        self.exit_history_mode();
        self.snapshot();
        self.last_op = LastOp::Other;
        let (row, col) = self.cursor;
        let rest = self.lines[row].split_off(col);
        self.lines.insert(row + 1, rest);
        self.cursor = (row + 1, 0);
    }

    fn backspace(&mut self) {
        self.exit_history_mode();
        let (row, col) = self.cursor;
        if col > 0 {
            self.snapshot();
            self.last_op = LastOp::Other;
            let line = self.lines[row].clone();
            let prev = line[..col]
                .char_indices()
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.lines[row].replace_range(prev..col, "");
            self.cursor.1 = prev;
        } else if row > 0 {
            self.snapshot();
            self.last_op = LastOp::Other;
            let removed = self.lines.remove(row);
            let prev_row = row - 1;
            let new_col = self.lines[prev_row].len();
            self.lines[prev_row].push_str(&removed);
            self.cursor = (prev_row, new_col);
        }
    }

    fn delete_forward(&mut self) {
        self.exit_history_mode();
        let (row, col) = self.cursor;
        let line_len = self.lines[row].len();
        if col < line_len {
            self.snapshot();
            self.last_op = LastOp::Other;
            let rest = &self.lines[row][col..];
            let step = rest
                .char_indices()
                .nth(1)
                .map(|(i, _)| i)
                .unwrap_or_else(|| rest.len());
            self.lines[row].replace_range(col..col + step, "");
        } else if row + 1 < self.lines.len() {
            self.snapshot();
            self.last_op = LastOp::Other;
            let next = self.lines.remove(row + 1);
            self.lines[row].push_str(&next);
        }
    }

    fn kill_to_line_end(&mut self) {
        self.exit_history_mode();
        self.snapshot();
        self.last_op = LastOp::Other;
        let (row, col) = self.cursor;
        let killed = self.lines[row].split_off(col);
        self.kill_ring = self.expand(&killed);
    }

    fn kill_to_line_start(&mut self) {
        self.exit_history_mode();
        self.snapshot();
        self.last_op = LastOp::Other;
        let (row, col) = self.cursor;
        let killed: String = self.lines[row].drain(..col).collect();
        self.kill_ring = self.expand(&killed);
        self.cursor.1 = 0;
    }

    fn kill_prev_word(&mut self) {
        self.exit_history_mode();
        self.snapshot();
        self.last_op = LastOp::Other;
        let (row, col) = self.cursor;
        // Find start of previous word: skip trailing whitespace, then
        // skip word chars.
        let bytes = self.lines[row].as_bytes();
        let mut i = col;
        while i > 0 && !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_' {
            i -= 1;
        }
        while i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
            i -= 1;
        }
        let killed: String = self.lines[row].drain(i..col).collect();
        self.kill_ring = self.expand(&killed);
        self.cursor.1 = i;
    }

    fn yank(&mut self) {
        if self.kill_ring.is_empty() {
            return;
        }
        self.exit_history_mode();
        self.snapshot();
        self.last_op = LastOp::Other;
        // A killed chip comes back as its original text, which may span
        // lines, so insert it newline-aware (no tab rewriting: byte for byte).
        let text = self.kill_ring.clone();
        self.insert_raw(&text);
    }

    /// Insert `s` (chip chars already scrubbed) at the cursor, splitting
    /// lines on `\n`. No normalization, no snapshot.
    fn insert_raw(&mut self, s: &str) {
        for c in s.chars() {
            if c == '\n' {
                let (row, col) = self.cursor;
                let rest = self.lines[row].split_off(col);
                self.lines.insert(row + 1, rest);
                self.cursor = (row + 1, 0);
            } else {
                let (row, col) = self.cursor;
                self.lines[row].insert(col, c);
                self.cursor.1 = col + c.len_utf8();
            }
        }
    }

    // ─── Top-level key handler ─────────────────────────────────────

    /// Process one KeyEvent. Returns what the outer loop should do.
    pub fn handle_key(&mut self, k: KeyEvent) -> Action {
        self.handle_key_inner(k, true)
    }

    /// The chat dock records history at its own submission boundary.
    pub(crate) fn handle_key_without_submit_history(&mut self, k: KeyEvent) -> Action {
        self.handle_key_inner(k, false)
    }

    fn handle_key_inner(&mut self, k: KeyEvent, record_submit: bool) -> Action {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);

        // Chord shortcuts first.
        if ctrl {
            match k.code {
                KeyCode::Char('c') => return Action::Cancel,
                KeyCode::Char('d') => {
                    if self.is_empty() {
                        return Action::Exit;
                    } else {
                        self.delete_forward();
                        return Action::Nothing;
                    }
                }
                KeyCode::Char('a') => {
                    self.move_line_start();
                    return Action::Nothing;
                }
                KeyCode::Char('e') => {
                    self.move_line_end();
                    return Action::Nothing;
                }
                KeyCode::Char('k') => {
                    self.kill_to_line_end();
                    return Action::Nothing;
                }
                KeyCode::Char('u') => {
                    self.kill_to_line_start();
                    return Action::Nothing;
                }
                KeyCode::Char('w') => {
                    self.kill_prev_word();
                    return Action::Nothing;
                }
                KeyCode::Char('y') => {
                    self.yank();
                    return self.slash_or_nothing();
                }
                // Undo. PI uses Ctrl+- (Ctrl+Minus); Ctrl+_ is the
                // Emacs / GNU readline convention; Ctrl+Z is muscle
                // memory from most modern editors. Accept all three.
                KeyCode::Char('z') | KeyCode::Char('-') | KeyCode::Char('_') => {
                    self.undo();
                    return Action::Nothing;
                }
                // Some terminals send Backspace as Ctrl+H (0x08) instead
                // of DEL (0x7f). Handle that here so users don't get a
                // literal 'h' inserted when pressing Backspace.
                KeyCode::Char('h') => {
                    self.backspace();
                    return self.slash_or_nothing();
                }
                // Ctrl+J = LF (0x0A) — the portable "insert newline"
                // shortcut. Terminals that don't disambiguate
                // Shift+Enter from plain Enter (iTerm2, tmux, most
                // Linux TTYs) still emit LF for Ctrl+J, so this is the
                // only reliable multiline trigger. Matches PI (see
                // packages/tui/src/keybindings.ts:125 —
                // "tui.input.newLine": ["shift+enter", "ctrl+j"]).
                KeyCode::Char('j') => {
                    self.insert_newline();
                    return Action::Nothing;
                }
                _ => {}
            }
        }
        if alt {
            match k.code {
                KeyCode::Char('b') => {
                    self.move_word_left();
                    return Action::Nothing;
                }
                KeyCode::Char('f') => {
                    self.move_word_right();
                    return Action::Nothing;
                }
                KeyCode::Enter => {
                    self.insert_newline();
                    return Action::Nothing;
                }
                _ => {}
            }
        }

        // Base keys.
        match k.code {
            KeyCode::Enter => {
                if shift {
                    self.insert_newline();
                    return Action::Nothing;
                }
                if self.is_empty() {
                    return Action::Nothing;
                }
                let text = self.as_string();
                if record_submit {
                    self.push_history(&text);
                }
                self.clear();
                return Action::Submit(text);
            }
            KeyCode::Backspace => {
                self.backspace();
                return self.slash_or_nothing();
            }
            KeyCode::Delete => {
                self.delete_forward();
                return self.slash_or_nothing();
            }
            KeyCode::Left => {
                self.move_left();
                return Action::Nothing;
            }
            KeyCode::Right => {
                self.move_right();
                return Action::Nothing;
            }
            KeyCode::Home => {
                self.move_line_start();
                return Action::Nothing;
            }
            KeyCode::End => {
                self.move_line_end();
                return Action::Nothing;
            }
            KeyCode::Up => {
                // Inside multi-line text, Up moves between lines. On the
                // first line it opens history; what was typed is kept as
                // the draft, and Down past the newest entry restores it.
                if self.cursor.0 > 0 {
                    self.move_row(-1);
                } else {
                    self.history_prev();
                }
                return Action::Nothing;
            }
            KeyCode::Down => {
                // Down moves between lines; on the last line it steps
                // forward through history while browsing it.
                if self.cursor.0 + 1 < self.lines.len() {
                    self.move_row(1);
                } else if self.history_index.is_some() {
                    self.history_next();
                } else {
                    let last = self.lines.len() - 1;
                    self.cursor = (last, self.lines[last].len());
                    self.last_op = LastOp::Other;
                }
                return Action::Nothing;
            }
            KeyCode::Char(c) => {
                self.insert_char(c);
                return self.slash_or_nothing();
            }
            _ => {}
        }
        Action::Nothing
    }

    /// After any content change, tell the caller whether the buffer
    /// currently reads as a slash command (used to drive the palette).
    fn slash_or_nothing(&self) -> Action {
        if self.lines.len() == 1 && self.lines[0].starts_with('/') {
            Action::SlashChanged(self.lines[0].clone())
        } else {
            Action::Nothing
        }
    }
}

#[cfg(test)]
mod tests;
