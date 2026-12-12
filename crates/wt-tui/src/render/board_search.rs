//! The board search's footer line: the query, whether it matched, and the
//! same key chips the other footer prompts draw.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use super::text;
use crate::{model::BoardSearch, theme};

const LABEL: &str = "find:";

pub(super) fn footer(frame: &mut Frame<'_>, area: Rect, open: &BoardSearch, base: Style) {
    let chip = |key: &'static str, label: &'static str| {
        [
            Span::styled(key, base.fg(theme::ACCENT).add_modifier(Modifier::BOLD)),
            Span::styled(label, base.fg(theme::FG_DIM)),
        ]
    };
    let mut trailing: Vec<Span<'static>> = Vec::new();
    if open.no_match {
        trailing.push(Span::styled("no match ", base.fg(theme::WARN)));
    }
    if area.width >= 80 {
        trailing.extend(chip("enter", " go · "));
        trailing.extend(chip("esc", " cancel "));
    }
    let trailing_width: usize = trailing.iter().map(|span| span.content.width()).sum();
    let label_width = (LABEL.width() + 2) as u16;
    let room = area
        .width
        .saturating_sub(label_width + trailing_width as u16 + 1) as usize;
    let (query, cursor) = open.search.editor.viewport(room);
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(LABEL, base.fg(theme::ACCENT).add_modifier(Modifier::BOLD)),
        Span::raw(" "),
        Span::styled(text::fit(&query, room), base.fg(theme::FG_BRIGHT)),
    ];
    spans.extend(trailing);
    frame.render_widget(Paragraph::new(Line::from(spans)).style(base), area);
    if room > 0 {
        frame.set_cursor_position((area.x + label_width + cursor, area.y));
    }
}
