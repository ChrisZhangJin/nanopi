//! Navigable menu widget used by the slash-command palette (and, in
//! the future, `/model`, `/login`, `/settings`, etc.).
//!
//! Generic over the payload `T`. The list is filtered live against a
//! user-provided query string (typically the input buffer's contents
//! after the leading `/`). Filter is case-insensitive substring on
//! `label` first, `description` second — no fuzzy scoring (keeps
//! behavior predictable, matches PI's UX). Matches are ordered by
//! relevance tier, so an exact label hit always outranks an incidental
//! mention in some other item's description; see `MenuState::rank`.
//!
//! Rendering is done by the caller against a ratatui Rect: this
//! module owns state (items, filter, cursor), not draw code, so it's
//! easy to test.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone)]
pub struct MenuItem<T> {
    pub label: String,
    pub description: String,
    pub payload: T,
}

impl<T> MenuItem<T> {
    pub fn new(label: impl Into<String>, description: impl Into<String>, payload: T) -> Self {
        Self {
            label: label.into(),
            description: description.into(),
            payload,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction<T> {
    /// Nothing to do; state may have changed (cursor moved) but the
    /// outer loop just needs to redraw.
    Nothing,
    /// User pressed Enter — commit the selected payload.
    Chosen(T),
    /// User pressed Tab — fill the input buffer with `label` (with a
    /// trailing space) but do NOT commit. Caller replaces the input
    /// so the user can type args and hit Enter, matching typical
    /// shell-style tab completion (readline / zsh / fish).
    Filled(String),
    /// User pressed Enter while the filter matched nothing, on a menu
    /// built with `with_free_text`. Carries the raw filter text so the
    /// caller can use a value that isn't in the list — the escape hatch
    /// for a model the catalogue hasn't caught up with yet.
    ChosenRaw(String),
    /// User pressed Esc — outer loop should close the menu.
    Cancel,
}

pub struct MenuState<T: Clone> {
    all: Vec<MenuItem<T>>,
    filter: String,
    cursor: usize, // index into filtered view
    /// When set, the menu owns its own filter (typing edits it in
    /// place) and Enter on an empty result set yields `ChosenRaw`.
    /// Off by default: the slash palette has its filter driven
    /// externally from the input buffer by `sync_palette`, and must
    /// not also consume keystrokes here.
    free_text: bool,
    /// On a free-text menu: whether Enter on an empty result set hands
    /// back the typed text (`ChosenRaw`). Off for a pure filter over a
    /// closed list, such as the `/agents` picker.
    raw_ok: bool,
}

impl<T: Clone> MenuState<T> {
    pub fn new(items: Vec<MenuItem<T>>) -> Self {
        Self {
            all: items,
            filter: String::new(),
            cursor: 0,
            free_text: false,
            raw_ok: true,
        }
    }

    /// Opt this menu into owning its own filter: typed characters edit
    /// it, and Enter with no match returns `ChosenRaw` instead of doing
    /// nothing. Used by the `/model` picker so an unlisted model id is
    /// still reachable.
    pub fn with_free_text(mut self) -> Self {
        self.free_text = true;
        self
    }

    /// Like [`with_free_text`](Self::with_free_text) (typing edits the
    /// filter), but the list is closed: Enter on a filter that matches
    /// nothing does nothing instead of returning the typed text.
    pub fn with_filter_only(mut self) -> Self {
        self.free_text = true;
        self.raw_ok = false;
        self
    }

    /// Whether this menu owns its filter and accepts unlisted values.
    pub fn is_free_text(&self) -> bool {
        self.free_text && self.raw_ok
    }

    /// Whether typing edits this menu's own filter (free-text or
    /// filter-only), as opposed to the filter being driven from outside.
    pub fn owns_filter(&self) -> bool {
        self.free_text
    }

    /// Current filter text. Only meaningful for `with_free_text` menus,
    /// where the menu owns it; otherwise the caller set it.
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Relevance tier for one item against the lowercased query, lower
    /// being better. `None` means no match at all.
    ///
    /// Ordering by tier is what makes the palette preselect the command
    /// the user actually typed. Matching alone is not enough: with a
    /// plain "label or description contains" test, `/settings` matches
    /// both `/settings` (label) and `/reload` (whose description reads
    /// "Reload skills, config, settings"), and whichever happens to sit
    /// earlier in the item list wins the cursor.
    ///
    /// Tiers mirror what PI does for its slash palette in
    /// `packages/tui/src/fuzzy.ts` — an exact hit gets a large bonus and
    /// word-boundary hits outrank mid-string ones — but stay substring-
    /// based rather than fuzzy-subsequence, so the *set* of visible items
    /// is unchanged and only their order improves.
    fn rank(it: &MenuItem<T>, f: &str) -> Option<u8> {
        let label = it.label.to_ascii_lowercase();
        // Compare against the label with any leading sigil removed, so
        // "settings" ranks against "settings" rather than "/settings".
        let bare = label.trim_start_matches('/');
        if bare == f {
            Some(0)
        } else if bare.starts_with(f) {
            Some(1)
        } else if label.contains(f) {
            Some(2)
        } else if it.description.to_ascii_lowercase().contains(f) {
            Some(3)
        } else {
            None
        }
    }

    /// Filtered slice — recomputed on demand from `self.filter`, best
    /// match first. Slow path is fine; menu size stays small.
    pub fn visible(&self) -> Vec<&MenuItem<T>> {
        if self.filter.is_empty() {
            return self.all.iter().collect();
        }
        let f = self.filter.to_ascii_lowercase();
        let mut hits: Vec<(u8, &MenuItem<T>)> = self
            .all
            .iter()
            .filter_map(|it| Self::rank(it, &f).map(|r| (r, it)))
            .collect();
        // Stable, so items sharing a tier keep their declared order.
        hits.sort_by_key(|(r, _)| *r);
        hits.into_iter().map(|(_, it)| it).collect()
    }

    pub fn cursor(&self) -> usize {
        // Clamp against current visible list length in case items
        // shifted after a filter change.
        let len = self.visible().len();
        if len == 0 {
            0
        } else {
            self.cursor.min(len - 1)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.visible().is_empty()
    }

    /// Update the filter query. Cursor snaps back to 0.
    pub fn set_filter(&mut self, s: impl Into<String>) {
        self.filter = s.into();
        self.cursor = 0;
    }

    pub fn move_up(&mut self) {
        let len = self.visible().len();
        if len == 0 {
            return;
        }
        if self.cursor == 0 {
            self.cursor = len - 1; // wrap
        } else {
            self.cursor -= 1;
        }
    }

    pub fn move_down(&mut self) {
        let len = self.visible().len();
        if len == 0 {
            return;
        }
        self.cursor = (self.cursor + 1) % len;
    }

    pub fn selected(&self) -> Option<MenuItem<T>> {
        let vis = self.visible();
        let idx = self.cursor.min(vis.len().saturating_sub(1));
        vis.get(idx).map(|&it| it.clone())
    }

    /// Handle one key event. Returns what the outer loop should do.
    /// `Nothing` = redraw; `Chosen(T)` = fire the payload; `Cancel` =
    /// close the menu.
    pub fn handle_key(&mut self, k: KeyEvent) -> MenuAction<T> {
        // Ctrl-C in the menu → cancel
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return MenuAction::Cancel;
        }
        match k.code {
            KeyCode::Esc => MenuAction::Cancel,
            // vim-style j/k navigate only on a menu that does not own its
            // filter: on a free-text menu they are letters being typed
            // (a picker that cannot filter for "kimi" or "worker" is not a
            // picker).
            KeyCode::Up | KeyCode::Char('k')
                if !k.modifiers.contains(KeyModifiers::CONTROL)
                    && (k.code == KeyCode::Up || !self.free_text) =>
            {
                self.move_up();
                MenuAction::Nothing
            }
            KeyCode::Down | KeyCode::Char('j')
                if !k.modifiers.contains(KeyModifiers::CONTROL)
                    && (k.code == KeyCode::Down || !self.free_text) =>
            {
                self.move_down();
                MenuAction::Nothing
            }
            KeyCode::Up => {
                self.move_up();
                MenuAction::Nothing
            }
            KeyCode::Down => {
                self.move_down();
                MenuAction::Nothing
            }
            KeyCode::Enter => match self.selected() {
                Some(it) => MenuAction::Chosen(it.payload),
                // Nothing matched. On a free-text menu the filter IS the
                // answer; elsewhere Enter is a no-op as before.
                None if self.free_text && self.raw_ok && !self.filter.trim().is_empty() => {
                    MenuAction::ChosenRaw(self.filter.trim().to_string())
                }
                None => MenuAction::Nothing,
            },
            KeyCode::Tab => match self.selected() {
                Some(it) => MenuAction::Filled(it.label),
                None => MenuAction::Nothing,
            },
            KeyCode::Char(c) if self.free_text => {
                self.filter.push(c);
                self.cursor = 0;
                MenuAction::Nothing
            }
            KeyCode::Backspace if self.free_text => {
                self.filter.pop();
                self.cursor = 0;
                MenuAction::Nothing
            }
            _ => MenuAction::Nothing,
        }
    }
}

#[cfg(test)]
mod tests;
