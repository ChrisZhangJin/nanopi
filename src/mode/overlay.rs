//! Small drawing helpers shared by the dock-sized review overlays
//! (`/backup import`, `/profile edit|create`): a cleared frame with a
//! title row and an always-visible key-hint row, buttons and the dim
//! style. Nothing here owns state or keys.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

pub(crate) fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

/// `[ label ]`, filled when focused.
pub(crate) fn button(label: &str, focused: bool, color: Color) -> Span<'static> {
    if focused {
        Span::styled(
            format!("[ {label} ]"),
            Style::default()
                .fg(Color::Black)
                .bg(color)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(format!("[ {label} ]"), Style::default().fg(color))
    }
}

/// Clear `area`, draw ` {tag} ` + `subtitle` on the first row and `hints`
/// on the last, and return the body between them (`None` when the area
/// is too small for a body).
pub(crate) fn frame(
    buf: &mut Buffer,
    area: Rect,
    tag: &str,
    subtitle: &str,
    hints: &str,
) -> Option<Rect> {
    if area.height == 0 || area.width == 0 {
        return None;
    }
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            buf[(x, y)].reset();
        }
    }
    let title = Line::from(vec![
        Span::styled(
            format!(" {tag} "),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {subtitle}"), Style::default().fg(Color::Cyan)),
    ]);
    Paragraph::new(title).render(Rect { height: 1, ..area }, buf);
    if area.height < 3 {
        return None;
    }
    let hint_area = Rect {
        y: area.bottom() - 1,
        height: 1,
        ..area
    };
    Paragraph::new(Line::styled(format!(" {hints}"), dim())).render(hint_area, buf);
    Some(Rect {
        y: area.y + 1,
        height: area.height - 2,
        ..area
    })
}

/// First line to show so `cursor_line` stays visible in `visible` rows.
pub(crate) fn follow(cursor_line: usize, visible: usize) -> usize {
    (cursor_line + 1).saturating_sub(visible.max(1))
}

/// Dock height an overlay asks for on a `term_rows` terminal: nearly
/// the whole screen, at least the normal dock, at most 28 rows.
pub(crate) fn wanted_height(term_rows: u16, min: u16) -> u16 {
    term_rows.saturating_sub(2).clamp(min, 28)
}
