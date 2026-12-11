//! The textarea a prompt for long free text opens in place of the footer:
//! the board stays in view above it and nothing is drawn over it.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Padding, Paragraph},
};

use super::text::truncate_end;
use crate::{Interaction, Model, editor::LineEditor, theme};

/// Text rows a textarea shows before it scrolls, and the fewest it shows,
/// so an empty one already looks like room to write in.
const MOST_ROWS: usize = 12;
const FEWEST_ROWS: usize = 3;
/// The border and the hint row.
const CHROME: u16 = 3;

/// The open prompt's textarea, when it has one.
pub(super) fn open(model: &Model) -> Option<(&str, &LineEditor)> {
    match (&model.interaction, &model.title_prompt) {
        (Interaction::Text(prompt), None) if prompt.editor.is_textarea() => {
            Some((prompt.prompt.as_str(), &prompt.editor))
        }
        _ => None,
    }
}

/// Text width inside the border and its one-cell padding.
fn text_width(width: u16) -> usize {
    width.saturating_sub(4).max(1) as usize
}

/// Rows the textarea takes on a screen this size: it grows with its text
/// up to a third of the screen.
pub(super) fn height(editor: &LineEditor, area: Rect) -> u16 {
    let most = MOST_ROWS.min((area.height / 3) as usize).max(FEWEST_ROWS);
    let rows = editor
        .row_count(text_width(area.width))
        .clamp(FEWEST_ROWS, most);
    rows as u16 + CHROME
}

pub(super) fn render(frame: &mut Frame<'_>, label: &str, editor: &LineEditor, area: Rect) {
    let surface = Style::new().bg(theme::BG_ALT).fg(theme::FG);
    let label = label.trim().trim_end_matches(':');
    let title = truncate_end(label, area.width.saturating_sub(6) as usize);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(surface.fg(theme::ACCENT))
        .style(surface)
        .padding(Padding::horizontal(1))
        .title(Line::from(vec![
            Span::styled(" ", surface),
            Span::styled(
                title,
                surface.fg(theme::FG_BRIGHT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", surface),
        ]));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height < 2 || inner.width == 0 {
        return;
    }
    let text_area = Rect {
        height: inner.height - 1,
        ..inner
    };
    let hint_area = Rect {
        y: inner.y + inner.height - 1,
        height: 1,
        ..inner
    };
    let (rows, (row, column)) = editor.view(inner.width as usize, text_area.height as usize);
    frame.render_widget(
        Paragraph::new(rows.into_iter().map(Line::from).collect::<Vec<_>>())
            .style(surface.fg(theme::FG_BRIGHT)),
        text_area,
    );
    frame.render_widget(Paragraph::new(Line::from(hints(editor))), hint_area);
    frame.set_cursor_position((text_area.x + column, text_area.y + row));
}

/// The keys, as every modal draws them; while a discard waits, what the
/// next key does instead.
fn hints(editor: &LineEditor) -> Vec<Span<'static>> {
    let surface = Style::new().bg(theme::BG_ALT);
    let key = |text: &str| {
        Span::styled(
            text.to_owned(),
            surface.fg(theme::ACCENT).add_modifier(Modifier::BOLD),
        )
    };
    let words = |text: &str| Span::styled(text.to_owned(), surface.fg(theme::FG_DIM));
    if editor.discard_pending() {
        return vec![
            Span::styled(
                "discard draft? ",
                surface.fg(theme::WARN).add_modifier(Modifier::BOLD),
            ),
            key("esc"),
            words(" again discards · "),
            key("any other key"),
            words(" keeps editing"),
        ];
    }
    let mut spans = vec![key("enter"), words(" submit · ")];
    if editor.keeps_breaks() {
        spans.extend([
            key("shift+enter"),
            words(" / "),
            key("ctrl+j"),
            words(" new line · "),
        ]);
    }
    spans.extend([key("esc"), words(" cancel")]);
    spans
}
