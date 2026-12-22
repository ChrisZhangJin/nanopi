//! User-rebindable keybindings (spec §2.3).
//!
//! Every runtime chord check in `mode::tui::keymap::interpret_key` goes
//! through `KeyBindings::matches`. Defaults match today's hardcoded
//! behaviour; the user's overrides are persisted by `settings_toml`.

use std::collections::HashMap;
use std::fmt;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionId {
    ThinkingCycle,
    ToolCancel,
    ExpandLastTool,
    ToggleAgentsStrip,
    NewlineInInput,
    OpenSlashPalette,
    OpenSettings,
    FocusSwitch,
    /// todo-0.19.1 §5: force-insert the oldest Queued prompt — cancel
    /// the running model request and resend its prompt merged with the
    /// queued one. Offered only while a cancellable request streams and
    /// something waits in the Queued area.
    ForceInsertQueued,
    ToggleThinkPane,
    ToggleToolsPane,
}

impl ActionId {
    pub fn all() -> &'static [ActionId] {
        &[
            ActionId::ThinkingCycle,
            ActionId::ToolCancel,
            ActionId::ExpandLastTool,
            ActionId::ToggleAgentsStrip,
            ActionId::NewlineInInput,
            ActionId::OpenSlashPalette,
            ActionId::OpenSettings,
            ActionId::FocusSwitch,
            ActionId::ForceInsertQueued,
            ActionId::ToggleThinkPane,
            ActionId::ToggleToolsPane,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            ActionId::ThinkingCycle => "Cycle thinking level",
            ActionId::ToolCancel => "Cancel current tool / turn",
            ActionId::ExpandLastTool => "Expand last tool output",
            ActionId::ToggleAgentsStrip => "Toggle agents strip",
            ActionId::NewlineInInput => "Insert newline in input",
            ActionId::OpenSlashPalette => "Open slash-command palette",
            ActionId::OpenSettings => "Open settings menu",
            ActionId::FocusSwitch => "Switch focus: console / agent panel",
            ActionId::ForceInsertQueued => "Force-insert queued prompt (cancel + merge)",
            ActionId::ToggleThinkPane => "Collapse / expand think pane",
            ActionId::ToggleToolsPane => "Collapse / expand tools pane",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeySpec {
    pub code: KeyCode,
    pub mods: KeyModifiers,
}

#[derive(Debug, thiserror::Error)]
pub enum KeySpecParseError {
    #[error("unknown key: {0}")]
    UnknownKey(String),
    #[error("empty key spec")]
    Empty,
}

/// `f1`..`f12` (already lowercased) -> function-key number.
fn parse_fkey(s: &str) -> Option<u8> {
    let n = s.strip_prefix('f')?;
    if n.is_empty() || n.starts_with('0') || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse::<u8>().ok().filter(|n| (1..=12).contains(n))
}

impl std::str::FromStr for KeySpec {
    type Err = KeySpecParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim().to_ascii_lowercase();
        if s.is_empty() {
            return Err(KeySpecParseError::Empty);
        }
        let mut mods = KeyModifiers::NONE;
        let mut key_part: Option<String> = None;
        for tok in s.split('+') {
            match tok {
                "ctrl" => mods |= KeyModifiers::CONTROL,
                "shift" => mods |= KeyModifiers::SHIFT,
                "alt" | "meta" | "opt" => mods |= KeyModifiers::ALT,
                "" => return Err(KeySpecParseError::UnknownKey(s.clone())),
                other => key_part = Some(other.to_string()),
            }
        }
        let kp = key_part.ok_or_else(|| KeySpecParseError::UnknownKey(s.clone()))?;
        let code = match kp.as_str() {
            "tab" => KeyCode::Tab,
            "backtab" => KeyCode::BackTab,
            "esc" | "escape" => KeyCode::Esc,
            "enter" | "return" => KeyCode::Enter,
            "space" => KeyCode::Char(' '),
            "backspace" => KeyCode::Backspace,
            "delete" | "del" => KeyCode::Delete,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "pageup" | "pgup" => KeyCode::PageUp,
            "pagedown" | "pgdn" => KeyCode::PageDown,
            f if parse_fkey(f).is_some() => KeyCode::F(parse_fkey(f).unwrap()),
            single if single.chars().count() == 1 => KeyCode::Char(single.chars().next().unwrap()),
            other => return Err(KeySpecParseError::UnknownKey(other.to_string())),
        };
        Ok(KeySpec { code, mods })
    }
}

impl fmt::Display for KeySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        if self.mods.contains(KeyModifiers::CONTROL) {
            parts.push("ctrl".into());
        }
        if self.mods.contains(KeyModifiers::SHIFT) {
            parts.push("shift".into());
        }
        if self.mods.contains(KeyModifiers::ALT) {
            parts.push("alt".into());
        }
        let key_str: String = match self.code {
            KeyCode::Tab => "tab".into(),
            KeyCode::BackTab => "backtab".into(),
            KeyCode::Esc => "esc".into(),
            KeyCode::Enter => "enter".into(),
            KeyCode::Char(' ') => "space".into(),
            KeyCode::Backspace => "backspace".into(),
            KeyCode::Delete => "delete".into(),
            KeyCode::Up => "up".into(),
            KeyCode::Down => "down".into(),
            KeyCode::Left => "left".into(),
            KeyCode::Right => "right".into(),
            KeyCode::Home => "home".into(),
            KeyCode::End => "end".into(),
            KeyCode::PageUp => "pageup".into(),
            KeyCode::PageDown => "pagedown".into(),
            KeyCode::Char(c) => c.to_ascii_lowercase().to_string(),
            KeyCode::F(n) => format!("f{n}"),
            other => format!("{:?}", other).to_lowercase(),
        };
        parts.push(key_str);
        f.write_str(&parts.join("+"))
    }
}

impl Serialize for KeySpec {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for KeySpec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone)]
pub struct KeyBindings {
    map: HashMap<ActionId, KeySpec>,
}

impl KeyBindings {
    pub fn default() -> Self {
        let mut map = HashMap::new();
        map.insert(
            ActionId::ThinkingCycle,
            KeySpec {
                code: KeyCode::BackTab,
                mods: KeyModifiers::NONE,
            },
        );
        map.insert(
            ActionId::ToolCancel,
            KeySpec {
                code: KeyCode::Esc,
                mods: KeyModifiers::NONE,
            },
        );
        map.insert(
            ActionId::ExpandLastTool,
            KeySpec {
                code: KeyCode::Char('o'),
                mods: KeyModifiers::CONTROL,
            },
        );
        map.insert(
            ActionId::ToggleAgentsStrip,
            KeySpec {
                code: KeyCode::Char('g'),
                mods: KeyModifiers::CONTROL,
            },
        );
        map.insert(
            ActionId::NewlineInInput,
            KeySpec {
                code: KeyCode::Char('j'),
                mods: KeyModifiers::CONTROL,
            },
        );
        map.insert(
            ActionId::OpenSlashPalette,
            KeySpec {
                code: KeyCode::Char('/'),
                mods: KeyModifiers::NONE,
            },
        );
        map.insert(
            ActionId::FocusSwitch,
            KeySpec {
                code: KeyCode::F(2),
                mods: KeyModifiers::NONE,
            },
        );
        // todo-0.19.1 §5: force-insert the oldest Queued prompt. Chord
        // chosen to be rare (terminals use Ctrl+Q for flow control, so
        // it is unbound in practice) and rebindable like every other
        // entry here.
        map.insert(
            ActionId::ForceInsertQueued,
            KeySpec {
                code: KeyCode::Char('q'),
                mods: KeyModifiers::CONTROL,
            },
        );
        // The two live panes: Ctrl+T (thinking), Ctrl+L (tool log).
        // Neither is taken by the editor or another action.
        for (action, c) in [
            (ActionId::ToggleThinkPane, 't'),
            (ActionId::ToggleToolsPane, 'l'),
        ] {
            map.insert(
                action,
                KeySpec {
                    code: KeyCode::Char(c),
                    mods: KeyModifiers::CONTROL,
                },
            );
        }
        // OpenSettings has NO default binding — only reachable via the
        // `/settings` slash command.
        Self { map }
    }

    pub fn from_overrides(overrides: HashMap<ActionId, KeySpec>) -> Self {
        let mut me = Self::default();
        for (id, spec) in overrides {
            me.map.insert(id, spec);
        }
        me
    }

    pub fn get(&self, action: ActionId) -> Option<KeySpec> {
        self.map.get(&action).copied()
    }

    /// True if `ev` triggers `action`.
    ///
    /// Shift+Tab / BackTab equivalence: crossterm emits either form
    /// depending on the terminal / raw-mode config, so a binding
    /// stored in either shape matches events in either shape.
    pub fn matches(&self, action: ActionId, ev: KeyEvent) -> bool {
        let Some(spec) = self.map.get(&action) else {
            return false;
        };
        if spec.code == ev.code && spec.mods == ev.modifiers {
            return true;
        }
        // `BackTab + SHIFT` is the case that matters in practice and was
        // missing: a real terminal sends `ESC [ Z` for Shift+Tab, and
        // crossterm 0.28's CSI parser turns that into BackTab *with*
        // KeyModifiers::SHIFT — not NONE. The default ThinkingCycle
        // binding is stored as BackTab + NONE, so neither the exact
        // comparison above nor this equivalence matched, and Shift+Tab
        // cycled nothing in any real terminal. Only a rebind reached the
        // feature. All three spellings are the same chord; treat them so.
        let is_shift_tab = |c: KeyCode, m: KeyModifiers| {
            (c == KeyCode::BackTab && (m == KeyModifiers::NONE || m == KeyModifiers::SHIFT))
                || (c == KeyCode::Tab && m == KeyModifiers::SHIFT)
        };
        is_shift_tab(spec.code, spec.mods) && is_shift_tab(ev.code, ev.modifiers)
    }

    /// Install a new binding. Returns the previous owner (a different
    /// ActionId that had this spec bound) if any — caller decides
    /// whether to unbind that owner or refuse.
    pub fn set(&mut self, action: ActionId, spec: KeySpec) -> Option<ActionId> {
        let prev_owner = self
            .map
            .iter()
            .find(|(a, s)| **a != action && **s == spec)
            .map(|(a, _)| *a);
        self.map.insert(action, spec);
        prev_owner
    }

    #[cfg(test)]
    pub fn unbind(&mut self, action: ActionId) {
        self.map.remove(&action);
    }

    /// Diff against defaults — the entries `settings_toml::save`
    /// should persist.
    pub fn overrides(&self) -> HashMap<ActionId, KeySpec> {
        let defaults = Self::default();
        self.map
            .iter()
            .filter(|(a, s)| defaults.map.get(a) != Some(*s))
            .map(|(a, s)| (*a, *s))
            .collect()
    }
}

#[cfg(test)]
mod tests;
