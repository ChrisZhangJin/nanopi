use super::*;

pub(super) fn image_note(term: &mut Term, message: String) -> Result<()> {
    insert_line(
        term,
        Line::from(Span::styled(
            message,
            Style::default().add_modifier(Modifier::DIM),
        )),
    )
}

/// Why an image cannot be drawn here, if it cannot (panel open, or the
/// terminal does not do inline images). `label` names it in the note.
pub(super) fn inline_image_blocked(app: &App, label: &str) -> Option<String> {
    if app.agent_panel.is_some() {
        return Some(format!(
            "[image: {label} — not shown while the agent panel is open]"
        ));
    }
    match inline_image::support() {
        Support::Off(reason) => Some(format!(
            "inline images are off here ({reason}); NANOPI_INLINE_IMAGES=iterm2 forces them"
        )),
        Support::Iterm2 => None,
    }
}

/// Draw `data` in a `width` x `rows` box just above the dock. The box is
/// reserved first, so the image can never push the dock or tear it.
pub(super) fn draw_inline_image(
    term: &mut Term,
    app: &mut App,
    data: &[u8],
    width: u16,
    rows: u16,
) -> Result<()> {
    let sequence = inline_image::encode(data, width, rows)?;
    term.insert_before(rows, |_| {})?;
    // insert_before can scroll and can move the dock. The reserved rows
    // now end just above its *new* top. The image may move the cursor,
    // so explicitly put it back inside the dock before redrawing.
    let top = term.get_frame().area().y;
    crossterm::queue!(term.backend_mut(), crossterm::cursor::MoveTo(2, top - rows))?;
    term.backend_mut().write_all(sequence.as_bytes())?;
    term.set_cursor_position((0, top))?;
    term.clear()?;
    term.backend_mut().flush()?;
    redraw(term, app)
}

/// `/image-test`: draw the nanopi logo, to check the terminal shows
/// inline images.
pub(super) fn show_test_image(term: &mut Term, app: &mut App) -> Result<()> {
    if let Some(why) = inline_image_blocked(app, "nanopi-logo.png") {
        return image_note(term, why);
    }
    let screen = sync_inline_size(term)?;
    let dock = term.get_frame().area();
    let pixels = inline_image::dimensions(inline_image::LOGO_PNG);
    let Some((width, rows)) =
        inline_image::image_box(screen.width.min(44), screen.height, dock.height, pixels)
    else {
        return image_note(term, "[image: nanopi-logo.png — terminal too small]".into());
    };
    draw_inline_image(term, app, inline_image::LOGO_PNG, width, rows)
}

pub(super) const IMAGE_USAGE: &str =
    "usage: /image <path>   (PNG, JPEG or GIF; shown here only, not sent to the model)";

/// Resolve `/image`'s argument: surrounding quotes dropped, `~` expanded,
/// relative paths taken from the session's working directory.
pub(super) fn image_path(arg: &str, cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    let t = arg.trim();
    let t = ['"', '\'']
        .iter()
        .find_map(|q| t.strip_prefix(*q).and_then(|r| r.strip_suffix(*q)))
        .unwrap_or(t);
    if t.is_empty() {
        return None;
    }
    let p = crate::paths::expand_home(t);
    Some(if p.is_absolute() { p } else { cwd.join(p) })
}

/// Does a bracketed paste consist of exactly one path to an existing
/// PNG/JPEG/GIF/WebP file (what a terminal pastes on a file drop or a
/// clipboard-image paste)? Judged by magic bytes, not extension; only the
/// first bytes of the file are read.
pub(super) fn pasted_image_path(text: &str, cwd: &std::path::Path) -> bool {
    let t = text.trim();
    if t.is_empty() || t.contains(['\n', '\r']) || t.len() > 4096 {
        return false;
    }
    let Some(path) = image_path(t, cwd) else {
        return false;
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = opts.open(&path) else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    use std::io::Read as _;
    let mut head = Vec::new();
    if file.take(64).read_to_end(&mut head).is_err() {
        return false;
    }
    crate::util::image_detect::detect_media_type(&head).is_some()
}

/// Bracketed paste into the main editor: an image path becomes an
/// `[image#N]` chip, a long paste a `[paste#N · N lines]` chip, anything
/// else plain text. The chip expands to the pasted text on submit.
pub(super) fn paste_into_input(app: &mut App, s: &str) {
    if pasted_image_path(s, &app.cwd) {
        app.input.paste_image(s);
    } else {
        app.input.paste(s);
    }
}

/// Read an image file for display, or say in one line why not.
pub(super) fn load_display_image(
    path: &std::path::Path,
) -> std::result::Result<(Vec<u8>, &'static str), String> {
    let shown = path.display();
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot open {shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{shown} is not a file"));
    }
    if meta.len() > inline_image::MAX_FILE_BYTES {
        return Err(format!(
            "{shown} is {} bytes; images up to {} bytes can be shown",
            meta.len(),
            inline_image::MAX_FILE_BYTES
        ));
    }
    use std::io::Read as _;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // If the path becomes a pipe between metadata and open, never wait
    // for a writer. Verify the actual opened handle before reading it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("cannot open {shown}: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("cannot inspect {shown}: {e}"))?
        .is_file()
    {
        return Err(format!("{shown} is not a file"));
    }
    let mut data = Vec::new();
    file.take(inline_image::MAX_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("cannot read {shown}: {e}"))?;
    if data.len() as u64 > inline_image::MAX_FILE_BYTES {
        return Err(format!(
            "{shown}: images up to {} bytes can be shown",
            inline_image::MAX_FILE_BYTES
        ));
    }
    match crate::util::image_detect::detect_media_type(&data) {
        Some(t) if inline_image::displayable(t) => Ok((data, t)),
        Some(t) => Err(format!(
            "{shown} is {t}; only PNG, JPEG and GIF can be shown inline"
        )),
        None => Err(format!("{shown} is not a PNG, JPEG or GIF image")),
    }
}

/// `/image <path>`: show a local image above the dock. Display only —
/// nothing is added to the conversation or sent to the model.
pub(super) fn show_image_file(term: &mut Term, app: &mut App, arg: &str) -> Result<()> {
    let Some(path) = image_path(arg, &app.cwd) else {
        return image_note(term, IMAGE_USAGE.into());
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = agents_strip::sanitize(&name);
    if let Some(why) = inline_image_blocked(app, &name) {
        return image_note(term, why);
    }
    let (data, _) = match load_display_image(&path) {
        Ok(v) => v,
        Err(why) => return image_note(term, agents_strip::sanitize(&why)),
    };
    let pixels = inline_image::dimensions(&data);
    let screen = sync_inline_size(term)?;
    let dock = term.get_frame().area();
    let Some((width, rows)) =
        inline_image::image_box(screen.width, screen.height, dock.height, pixels)
    else {
        return image_note(term, format!("[image: {name} — terminal too small]"));
    };
    let size = pixels.map(|(w, h)| format!(" {w}x{h}")).unwrap_or_default();
    image_note(term, format!("[image: {name}{size}]"))?;
    draw_inline_image(term, app, &data, width, rows)
}

pub(super) fn insert_line_bg_raw(
    term: &mut Term,
    line: Line<'_>,
    bg_style: Option<Style>,
) -> Result<()> {
    sync_inline_size(term)?;
    let width = term.size()?.width.max(1);
    let rows = wrap_scrollback(&line, usize::from(width), bg_style.unwrap_or_default());
    // Bound each temporary buffer, not the amount of output displayed.
    for chunk in rows.chunks(64) {
        term.insert_before(chunk.len() as u16, |buf: &mut Buffer| {
            for (y, row) in chunk.iter().enumerate() {
                let y = y as u16;
                let mut x = 0;
                for (glyph, columns) in row {
                    let end = x + columns;
                    if end > usize::from(buf.area.width) {
                        // wrap_line never produces this (over-wide graphemes
                        // become escapes); stay safe if the width raced.
                        break;
                    }
                    buf[(x as u16, y)]
                        .set_symbol(&glyph.content)
                        .set_style(glyph.style);
                    // Inline insert_before draws every cell (not a buffer diff).
                    // Printing a space here would overwrite the wide glyph's
                    // second column. The glyph has already advanced the cursor.
                    for continuation in x + 1..end {
                        buf[(continuation as u16, y)]
                            .set_symbol("")
                            .set_style(glyph.style);
                    }
                    x = end;
                }
                if let Some(bg) = bg_style {
                    for x in x as u16..buf.area.width {
                        buf[(x, y)].set_style(bg);
                    }
                }
            }
        })?;
    }
    Ok(())
}
