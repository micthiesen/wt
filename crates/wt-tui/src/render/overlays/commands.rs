//! The command palette (':'): the board's key table as a list to run from,
//! in the picker chrome, key column then meaning.

use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use super::{
    Modal, PickRow, SEARCH_ROWS, fit, hint, label_style, list_offset, list_row, scrollbar,
    search_bar, truncate_end,
};
use crate::{model::CommandPalette, theme};

/// Widest the key column grows; longer key names are cut.
const KEY_MAX: usize = 16;

pub(super) fn draw(frame: &mut Frame<'_>, area: Rect, palette: &CommandPalette) {
    let commands = crate::model::commands();
    let shown = palette.matches(&commands);
    let mut rows = Vec::with_capacity(shown.len() * 2);
    let mut group = None;
    for (at, &index) in shown.iter().enumerate() {
        let section = commands[index].section;
        if group != Some(section) {
            if at > 0 {
                rows.push(PickRow::Spacer);
            }
            rows.push(PickRow::Group(section.to_owned()));
            group = Some(section);
        }
        rows.push(PickRow::Option(index));
    }
    let modal = Modal::new(
        "Commands",
        vec![
            hint("↑↓", "move"),
            hint("enter", "run"),
            hint("esc", "clear / close"),
        ],
    );
    let key_width = commands
        .iter()
        .map(|command| command.keys_label.width())
        .max()
        .unwrap_or(0)
        .min(KEY_MAX);
    let widest = commands
        .iter()
        .map(|command| command.meaning.width())
        .max()
        .unwrap_or(0);
    let outer = modal.place(
        area,
        2 + key_width + 2 + widest,
        rows.len().max(1) + usize::from(SEARCH_ROWS),
        false,
    );
    let framed = modal.draw(frame, area, outer);
    let width = framed.width as usize;
    if framed.height == 0 || width == 0 {
        return;
    }
    let count = if palette.search.is_empty() {
        String::new()
    } else {
        format!("  {}", shown.len())
    };
    let body = search_bar(
        frame,
        framed,
        &palette.search,
        " to search",
        "type to find a command",
        &count,
    );
    let visible = body.height as usize;
    if visible == 0 {
        return;
    }
    if shown.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::styled("no matching command", theme::dim())),
            body,
        );
        return;
    }
    let cursor = rows
        .iter()
        .position(|row| matches!(row, PickRow::Option(index) if *index == palette.selected))
        .unwrap_or(0);
    let offset = list_offset(cursor, rows.len(), visible);
    let lines = rows
        .iter()
        .skip(offset)
        .take(visible)
        .map(|row| match row {
            PickRow::Group(group) => Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    truncate_end(&group.to_lowercase(), width.saturating_sub(2)),
                    theme::dim().add_modifier(Modifier::BOLD),
                ),
            ]),
            PickRow::Option(index) => {
                let command = &commands[*index];
                let selected = *index == palette.selected;
                list_row(
                    vec![
                        Span::styled(
                            format!("{}  ", fit(&command.keys_label, key_width)),
                            theme::bold(theme::ACCENT),
                        ),
                        Span::styled(command.meaning.clone(), label_style(selected)),
                    ],
                    selected,
                    width,
                )
            }
            PickRow::Spacer | PickRow::Note(..) => Line::default(),
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), body);
    scrollbar(frame, outer, modal.border, rows.len(), offset, visible);
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent};
    use ratatui::{Terminal, backend::TestBackend};

    use crate::Model;

    fn screen(model: &mut Model) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| crate::render::render(frame, model))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_palette_lists_keys_then_meanings_under_its_search_input() {
        let mut model = Model::default();
        model.input(KeyEvent::from(KeyCode::Char(':')), 40);
        let text = screen(&mut model);
        assert!(text.contains("Commands"), "{text}");
        assert!(text.contains("/▌type to find a command"), "{text}");
        assert!(text.contains("enter run"), "{text}");
        for letter in "merge".chars() {
            model.input(KeyEvent::from(KeyCode::Char(letter)), 40);
        }
        let text = screen(&mut model);
        let row = text
            .lines()
            .find(|line| line.contains("Toggle merge when ready"))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(row.contains("a m"), "{row}");
        assert!(!text.contains("Open in editor"), "{text}");
    }

    #[test]
    fn help_shows_its_search_input_before_slash() {
        let mut model = Model {
            help: true,
            ..Model::default()
        };
        let text = screen(&mut model);
        assert!(text.contains("/ to search"), "{text}");
        assert!(!text.contains("/ search"), "{text}");
    }

    #[test]
    fn the_board_search_footer_says_when_nothing_matches() {
        let mut model = Model::default();
        model.input(KeyEvent::from(KeyCode::Char('/')), 40);
        for letter in "zz".chars() {
            model.input(KeyEvent::from(KeyCode::Char(letter)), 40);
        }
        let text = screen(&mut model);
        let footer = text.lines().last().unwrap();
        assert!(footer.contains("find: zz"), "{footer}");
        assert!(footer.contains("no match"), "{footer}");
        assert!(footer.contains("enter go · esc cancel"), "{footer}");
    }
}
