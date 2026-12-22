//! Cursor arithmetic for list screens: wrap-around, clamping and paging.
//!
//! Pure position math over a `(pos, len)` pair so a screen keeps its own
//! `usize` cursor field and just asks "where would I land?".

/// A cursor position `pos` in a list of `len` rows.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ListCursor {
    pos: usize,
    len: usize,
}

impl ListCursor {
    pub(crate) fn new(pos: usize, len: usize) -> Self {
        Self { pos, len }
    }

    /// The last valid index (0 for an empty list).
    fn last(self) -> usize {
        self.len.saturating_sub(1)
    }

    /// `pos` pulled back into the list.
    pub(crate) fn clamp(self) -> usize {
        self.pos.min(self.last())
    }

    /// One row up, wrapping from the first row to the last.
    pub(crate) fn prev_wrap(self) -> usize {
        if self.len == 0 {
            return 0;
        }
        (self.pos + self.len - 1) % self.len
    }

    /// One row down, wrapping from the last row to the first.
    pub(crate) fn next_wrap(self) -> usize {
        if self.len == 0 {
            return 0;
        }
        (self.pos + 1) % self.len
    }

    /// One row up, stopping at the first (an out-of-range `pos` is clamped first).
    pub(crate) fn up(self) -> usize {
        self.clamp().saturating_sub(1)
    }

    /// One row down, stopping at the last.
    pub(crate) fn down(self) -> usize {
        (self.pos + 1).min(self.last())
    }

    /// `step` rows up, stopping at the first.
    pub(crate) fn page_up(self, step: usize) -> usize {
        self.pos.saturating_sub(step)
    }

    /// `step` rows down, stopping at the last.
    pub(crate) fn page_down(self, step: usize) -> usize {
        (self.pos + step).min(self.last())
    }

    /// The last row's index.
    pub(crate) fn end(self) -> usize {
        self.last()
    }
}

#[cfg(test)]
mod tests;
