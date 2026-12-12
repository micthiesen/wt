use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{buffer::Buffer, layout::Rect, style::Modifier};
use unicode_width::UnicodeWidthStr;

use crate::{
    Interaction, Model, UiAction,
    render::{MousePane, mouse_pane, panes},
};

/// A left-button drag selection in screen cells. It is clamped to the
/// inside of the pane where it started, so borders and neighbouring panes
/// are never copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    anchor: (u16, u16),
    head: (u16, u16),
    bounds: Rect,
    dragged: bool,
    /// The button was released; the next frame copies and clears it.
    pub finished: bool,
}

impl Selection {
    fn clamp(&self, column: u16, row: u16) -> (u16, u16) {
        let right = self.bounds.x + self.bounds.width.saturating_sub(1);
        let bottom = self.bounds.y + self.bounds.height.saturating_sub(1);
        (
            column.clamp(self.bounds.x, right),
            row.clamp(self.bounds.y, bottom),
        )
    }

    /// Selected cells per screen row, in reading order.
    fn spans(&self) -> Vec<(u16, u16, u16)> {
        let (start, end) = {
            let a = (self.anchor.1, self.anchor.0);
            let b = (self.head.1, self.head.0);
            if a <= b { (a, b) } else { (b, a) }
        };
        let left = self.bounds.x;
        let right = self.bounds.x + self.bounds.width.saturating_sub(1);
        (start.0..=end.0)
            .map(|row| {
                let from = if row == start.0 { start.1 } else { left };
                let to = if row == end.0 { end.1 } else { right };
                (row, from, to)
            })
            .collect()
    }
}

/// Track a drag selection. Returns whether the screen must redraw.
pub(crate) fn select(model: &mut Model, event: MouseEvent, area: Rect) -> bool {
    match event.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let bounds = selection_bounds(model, area, event.column, event.row);
            let redraw = model.mouse_selection.is_some();
            model.mouse_selection = bounds.map(|bounds| Selection {
                anchor: (event.column, event.row),
                head: (event.column, event.row),
                bounds,
                dragged: false,
                finished: false,
            });
            if let Some(selection) = &mut model.mouse_selection {
                selection.anchor = selection.clamp(event.column, event.row);
                selection.head = selection.anchor;
            }
            redraw
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            // The user is reading what is on screen: a cursor wt placed
            // stops following the top, so the pane does not change under
            // the drag.
            model.selection_defaulted = false;
            let Some(selection) = &mut model.mouse_selection else {
                return false;
            };
            selection.head = selection.clamp(event.column, event.row);
            selection.dragged = true;
            true
        }
        MouseEventKind::Up(MouseButton::Left) => match &mut model.mouse_selection {
            Some(selection) if selection.dragged => {
                selection.head = selection.clamp(event.column, event.row);
                selection.finished = true;
                true
            }
            Some(_) => {
                model.mouse_selection = None;
                false
            }
            None => false,
        },
        _ => false,
    }
}

/// The address of the link the last frame drew at a screen cell.
fn link_at(model: &Model, column: u16, row: u16) -> Option<&str> {
    let at = ratatui::layout::Position::new(column, row);
    model
        .hyperlinks
        .iter()
        .find(|link| link.area.contains(at))
        .map(|link| link.url.as_str())
}

/// A left click on a link opens it: press and release on the same link
/// with no drag between, as a terminal treats its own links. A drag that
/// starts on a link selects text instead.
pub(crate) fn click(model: &mut Model, event: MouseEvent) -> Option<UiAction> {
    model.pointer = Some((event.column, event.row));
    match event.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            model.link_press = link_at(model, event.column, event.row).map(str::to_owned);
            None
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let pressed = model.link_press.take()?;
            (link_at(model, event.column, event.row) == Some(pressed.as_str()))
                .then_some(UiAction::OpenLink { url: pressed })
        }
        MouseEventKind::Down(_) | MouseEventKind::Drag(_) => {
            model.link_press = None;
            None
        }
        _ => None,
    }
}

/// Whether the pointer rests on a link it could click; not while a drag
/// selects text.
pub(crate) fn over_link(model: &Model) -> bool {
    model
        .mouse_selection
        .is_none_or(|selection| !selection.dragged)
        && model
            .pointer
            .is_some_and(|(column, row)| link_at(model, column, row).is_some())
}

/// The inside of the pane under the pointer; overlays select from the
/// whole screen.
fn selection_bounds(model: &Model, area: Rect, column: u16, row: u16) -> Option<Rect> {
    let overlay = model.help
        || model.show_perf
        || model.yank.is_some()
        || model.commands.is_some()
        || !matches!(model.interaction, Interaction::None);
    if overlay {
        return Some(area);
    }
    let panes = panes(area, model.board.full_width_activity);
    let pane = match mouse_pane(area, model.board.full_width_activity, column, row) {
        MousePane::List => panes.list,
        MousePane::Details => panes.details,
        MousePane::Output => panes.activity,
        MousePane::Other => return Some(area),
    };
    let inner = Rect::new(
        pane.x + 1,
        pane.y + 1,
        pane.width.saturating_sub(2),
        pane.height.saturating_sub(2),
    );
    (inner.width > 0 && inner.height > 0).then_some(inner)
}

/// Reverse-video the selected cells of a rendered frame.
pub(crate) fn highlight(buffer: &mut Buffer, selection: &Selection) {
    let area = buffer.area;
    for (row, from, to) in selection.spans() {
        for column in from..=to {
            if column < area.right()
                && row < area.bottom()
                && let Some(cell) = buffer.cell_mut((column, row))
            {
                cell.modifier.insert(Modifier::REVERSED);
            }
        }
    }
}

/// The selected text of a rendered frame, trailing blanks trimmed per line.
pub(crate) fn extract(buffer: &Buffer, selection: &Selection) -> String {
    let area = buffer.area;
    selection
        .spans()
        .into_iter()
        .filter(|(row, _, _)| *row < area.bottom())
        .map(|(row, from, to)| {
            let mut line = String::new();
            // A wide glyph's trailing cells hold a blank the screen never
            // shows; copying them would put a space inside `界面`.
            let mut hidden = 0;
            for column in from..=to.min(area.right().saturating_sub(1)) {
                if hidden > 0 {
                    hidden -= 1;
                    continue;
                }
                if let Some(cell) = buffer.cell((column, row)) {
                    // No-break spaces only shape the screen (they keep an
                    // icon one cell wide); pasted, they are not spaces to a
                    // shell or a search.
                    match cell.symbol() {
                        "\u{a0}" => line.push(' '),
                        symbol => line.push_str(symbol),
                    }
                    hidden = cell.symbol().width().saturating_sub(1);
                }
            }
            line.trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn scroll(model: &mut Model, event: MouseEvent, area: Rect) -> bool {
    let up = match event.kind {
        MouseEventKind::ScrollUp => true,
        MouseEventKind::ScrollDown => false,
        _ => return false,
    };
    // Arrows, not `j`/`k`: a search open in the layer would type them.
    let key = KeyEvent::new(
        if up { KeyCode::Up } else { KeyCode::Down },
        KeyModifiers::NONE,
    );
    if model.help {
        let maximum = model.help_max_scroll;
        model.help_scroll = if up {
            model.help_scroll.saturating_sub(3)
        } else {
            model.help_scroll.saturating_add(3).min(maximum)
        };
        return true;
    }
    if model.show_perf
        || !matches!(&model.interaction, Interaction::None)
        || model.yank.is_some()
        || model.commands.is_some()
    {
        if !matches!(&model.interaction, Interaction::Text(_)) && model.title_prompt.is_none() {
            let _ = model.pointer_input(key, area.height.saturating_sub(4) as usize);
        }
        return true;
    }
    let pane = mouse_pane(
        area,
        model.board.full_width_activity,
        event.column,
        event.row,
    );
    if model.history.active {
        match pane {
            MousePane::Details => {
                model.history.scroll = if up {
                    model.history.scroll.saturating_sub(3)
                } else {
                    model.history.scroll.saturating_add(3)
                };
            }
            MousePane::List => {
                let _ = model.pointer_input(key, area.height.saturating_sub(4) as usize);
            }
            MousePane::Output => model.output.scroll(up),
            _ => return false,
        }
        return true;
    }
    match pane {
        MousePane::List => {
            // The wheel scrolls the viewport; the cursor stays put (TS
            // `scroll-list.tsx`). Rendering clamps the offset.
            model.list_free_scroll = true;
            model.list_anchor = None;
            model.offset = if up {
                model.offset.saturating_sub(3)
            } else {
                model.offset.saturating_add(3).min(model.list_max_offset)
            };
            true
        }
        MousePane::Details => {
            model.details_scroll = if up {
                model.details_scroll.saturating_sub(3)
            } else {
                model.details_scroll.saturating_add(3)
            };
            true
        }
        MousePane::Output => {
            model.output.scroll(up);
            true
        }
        MousePane::Other => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AttentionLine, Board, BoardRow};

    /// A link wrapped over two rows: columns 4 to 9 of row 2, 2 to 6 of row 3.
    fn linked_model() -> Model {
        let url = "https://example.com/pull/7";
        Model {
            hyperlinks: vec![
                crate::render::Hyperlink {
                    area: Rect::new(4, 2, 6, 1),
                    url: url.into(),
                },
                crate::render::Hyperlink {
                    area: Rect::new(2, 3, 5, 1),
                    url: url.into(),
                },
            ],
            ..Model::default()
        }
    }

    fn at(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    const PRESS: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
    const RELEASE: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    #[test]
    fn a_click_on_any_cell_of_a_link_opens_its_whole_address() {
        let cells = (4..10).map(|x| (x, 2)).chain((2..7).map(|x| (x, 3)));
        for (column, row) in cells {
            let mut model = linked_model();
            assert_eq!(click(&mut model, at(PRESS, column, row)), None);
            assert_eq!(
                click(&mut model, at(RELEASE, column, row)),
                Some(UiAction::OpenLink {
                    url: "https://example.com/pull/7".into()
                }),
                "cell {column},{row}"
            );
        }
    }

    #[test]
    fn a_click_off_a_link_or_a_drag_from_one_opens_nothing() {
        let area = Rect::new(0, 0, 40, 10);
        for (column, row) in [(3, 2), (10, 2), (7, 3), (5, 4)] {
            let mut model = linked_model();
            click(&mut model, at(PRESS, column, row));
            assert_eq!(click(&mut model, at(RELEASE, column, row)), None);
        }
        // Released off the link it was pressed on.
        let mut model = linked_model();
        click(&mut model, at(PRESS, 5, 2));
        assert_eq!(click(&mut model, at(RELEASE, 12, 2)), None);
        // A drag that starts on a link selects text, and opens nothing even
        // when it ends back on the link.
        let mut model = linked_model();
        for event in [
            at(PRESS, 5, 2),
            at(MouseEventKind::Drag(MouseButton::Left), 8, 2),
            at(RELEASE, 8, 2),
        ] {
            select(&mut model, event, area);
            assert_eq!(click(&mut model, event), None);
        }
        assert!(model.mouse_selection.is_some_and(|s| s.finished));
    }

    #[test]
    fn the_pointer_is_over_a_link_only_on_its_cells_and_not_mid_drag() {
        let mut model = linked_model();
        click(&mut model, at(MouseEventKind::Moved, 3, 3));
        assert!(over_link(&model));
        click(&mut model, at(MouseEventKind::Moved, 7, 3));
        assert!(!over_link(&model));
        let area = Rect::new(0, 0, 40, 10);
        for event in [
            at(PRESS, 4, 2),
            at(MouseEventKind::Drag(MouseButton::Left), 6, 2),
        ] {
            select(&mut model, event, area);
            click(&mut model, event);
        }
        assert!(!over_link(&model));
        // A layer drawn over the pane takes the links away.
        let mut model = linked_model();
        click(&mut model, at(MouseEventKind::Moved, 5, 2));
        model.hyperlinks.clear();
        assert!(!over_link(&model));
    }

    #[test]
    fn copying_wide_glyphs_skips_their_hidden_trailing_cells() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 1));
        buffer.set_string(0, 0, "界面 ok", ratatui::style::Style::new());
        let selection = Selection {
            anchor: (0, 0),
            head: (9, 0),
            bounds: buffer.area,
            dragged: true,
            finished: true,
        };
        assert_eq!(extract(&buffer, &selection), "界面 ok");
    }

    #[test]
    fn copying_turns_no_break_spaces_into_spaces() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 1));
        buffer.set_string(0, 0, "\u{f111}\u{a0}  title", ratatui::style::Style::new());
        let selection = Selection {
            anchor: (0, 0),
            head: (9, 0),
            bounds: buffer.area,
            dragged: true,
            finished: true,
        };
        assert_eq!(extract(&buffer, &selection), "\u{f111}   title");
    }

    #[test]
    fn history_wheel_invalidates_pending_menu_but_viewport_scroll_does_not() {
        let mut model = Model::default();
        let mut board = Board::default();
        board.removed_history.rows = ["first", "second"]
            .into_iter()
            .map(|key| crate::RemovedHistoryRow {
                key: key.into(),
                ..Default::default()
            })
            .collect();
        model.apply(wt_runtime::SourceSnapshot::test_live(
            Some(board),
            wt_runtime::SourceState::Ready,
            wt_core::Domain::Git,
        ));
        let event = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        model.begin_action(
            1,
            &crate::UiAction::PrepareCreate {
                placement: None,
                initial: String::new(),
            },
        );
        let generation = model.ui_generation;
        assert!(scroll(&mut model, event, Rect::new(0, 0, 100, 30)));
        assert_eq!(model.ui_generation, generation);
        assert!(model.pending_request.is_some());
        model.history.active = true;
        assert!(scroll(&mut model, event, Rect::new(0, 0, 100, 30)));
        assert_eq!(model.history.selected, 1);
        assert_ne!(model.ui_generation, generation);
        assert!(model.pending_request.is_none());
    }

    #[test]
    fn wheel_scrolls_the_pane_under_the_pointer() {
        let board = Board {
            rows: (0..6)
                .map(|index| BoardRow {
                    key: index.to_string(),
                    slug: index.to_string(),
                    ..Default::default()
                })
                .collect(),
            sections: vec![crate::BoardSection {
                key: "inbox".into(),
                title: "Inbox".into(),
                rows: (0..6).collect(),
                ..Default::default()
            }],
            attention: (0..30)
                .map(|index| AttentionLine::from_text(index, "test", "INFO", index.to_string()))
                .collect(),
            ..Default::default()
        };
        let mut model = Model::default();
        model.apply(wt_runtime::SourceSnapshot::test_live(
            Some(board),
            wt_runtime::SourceState::Ready,
            wt_core::Domain::Git,
        ));
        let area = Rect::new(0, 0, 100, 30);
        let list = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        assert!(scroll(&mut model, list, area));
        assert_eq!(model.selected_row().unwrap().key, "0");
        assert_eq!(model.offset, 3);
        let details = MouseEvent {
            column: 80,
            row: 4,
            ..list
        };
        assert!(scroll(&mut model, details, area));
        assert_eq!(model.details_scroll, 3);
        model.output_view(3, 30);
        let output = MouseEvent {
            column: 80,
            row: 25,
            kind: MouseEventKind::ScrollUp,
            ..list
        };
        assert!(scroll(&mut model, output, area));
        assert!(model.output_view(3, 30).1.len() <= 3);
        assert!(format!("{:?}", model.output_view(3, 30).1).contains("26"));
    }

    #[test]
    fn output_wheel_keeps_working_while_history_view_is_open() {
        let board = Board {
            attention: (0..30)
                .map(|index| AttentionLine::from_text(index, "test", "INFO", index.to_string()))
                .collect(),
            ..Default::default()
        };
        let mut model = Model::default();
        model.apply(wt_runtime::SourceSnapshot::test_live(
            Some(board),
            wt_runtime::SourceState::Ready,
            wt_core::Domain::Git,
        ));
        model.history.active = true;
        model.output_view(3, 30);
        let output = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 80,
            row: 25,
            modifiers: KeyModifiers::NONE,
        };
        assert!(scroll(&mut model, output, Rect::new(0, 0, 100, 30)));
        assert!(format!("{:?}", model.output_view(3, 30).1).contains("25"));
    }
}
