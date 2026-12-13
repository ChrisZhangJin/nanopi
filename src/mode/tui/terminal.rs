use super::*;

// ─────────────────────────────────────────────────────────────────────
// Terminal setup / teardown  (NO alt-screen — inline mode preserves
// scrollback the way PI does)
// ─────────────────────────────────────────────────────────────────────

pub(super) type Term = Terminal<DockBackend>;

/// The crossterm backend, plus one answer ratatui would otherwise ask
/// the terminal for. Building an inline viewport asks where the cursor
/// is; while the TUI's `EventStream` reads input, that query cannot be
/// answered in time and the TUI quit with "The cursor position could not
/// be read". When the dock is rebuilt the cursor position is known
/// exactly (it was just put there), so it is handed over instead.
pub(super) struct DockBackend {
    pub(super) inner: CrosstermBackend<DockOut>,
    pub(super) cursor: Option<ratatui::layout::Position>,
    pub(super) inline_size: Option<Size>,
}

/// Where the dock's bytes go: the real stdout — except in unit tests,
/// which must never touch (or query) the real terminal: on CI stdout is
/// a non-blocking pipe and there is no tty, so a write or a size query
/// fails there (EAGAIN) while passing on a developer's terminal.
#[cfg(not(test))]
pub(super) type DockOut = io::Stdout;
#[cfg(test)]
pub(super) type DockOut = io::Sink;

/// The fixed screen a headless test dock reports.
#[cfg(test)]
pub(super) const TEST_SCREEN: Size = Size {
    width: 80,
    height: 24,
};

impl DockBackend {
    pub(super) fn new() -> Self {
        #[cfg(not(test))]
        let out = io::stdout();
        #[cfg(test)]
        let out = io::sink();
        Self {
            inner: CrosstermBackend::new(out),
            cursor: None,
            inline_size: None,
        }
    }

    pub(super) fn at(cursor: ratatui::layout::Position) -> Self {
        Self {
            cursor: Some(cursor),
            ..Self::new()
        }
    }
}

impl io::Write for DockBackend {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        io::Write::flush(&mut self.inner)
    }
}

impl ratatui::backend::Backend for DockBackend {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        self.cursor = None;
        self.inner.draw(content)
    }
    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.cursor = None;
        self.inner.append_lines(n)
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }
    fn get_cursor_position(&mut self) -> io::Result<ratatui::layout::Position> {
        match self.cursor.take() {
            Some(p) => Ok(p),
            None => self.inner.get_cursor_position(),
        }
    }
    fn set_cursor_position<P: Into<ratatui::layout::Position>>(
        &mut self,
        position: P,
    ) -> io::Result<()> {
        self.cursor = None;
        self.inner.set_cursor_position(position)
    }
    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }
    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }
    fn size(&self) -> io::Result<ratatui::layout::Size> {
        #[cfg(test)]
        return Ok(TEST_SCREEN);
        #[cfg(not(test))]
        self.inner.size()
    }
    fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
        #[cfg(test)]
        return Ok(ratatui::backend::WindowSize {
            columns_rows: TEST_SCREEN,
            pixels: Size::default(),
        });
        #[cfg(not(test))]
        self.inner.window_size()
    }
    fn flush(&mut self) -> io::Result<()> {
        ratatui::backend::Backend::flush(&mut self.inner)
    }
}

pub(super) fn setup_terminal() -> Result<Term> {
    enable_raw_mode()?;
    // From here until teardown, a bare `\n` on stderr staircases.
    crate::render::raw_tty::set_raw_mode(true);
    let mut stdout = io::stdout();
    crossterm::execute!(stdout, EnableBracketedPaste)?;
    let backend = DockBackend::new();
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Inline(DOCK_HEIGHT),
        },
    )?;
    terminal.backend_mut().inline_size = Some(terminal.size()?);
    Ok(terminal)
}

pub(super) fn teardown_terminal(term: &mut Term) -> Result<()> {
    // Clear the dock area before restoring so the user's shell prompt
    // lands on a clean line.
    let _ = term.clear();
    disable_raw_mode()?;
    crate::render::raw_tty::set_raw_mode(false);
    // Notices queued after the loop's last tick have no drainer left
    // (T4.7). Raw mode is already off, so these go out as plain `\n`.
    crate::render::raw_tty::flush_pending_to_stderr();
    crossterm::execute!(term.backend_mut(), DisableBracketedPaste)?;
    Ok(())
}
