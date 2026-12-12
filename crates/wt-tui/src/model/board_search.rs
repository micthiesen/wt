//! The board search ('/'): a query in the footer that moves the cursor to
//! the rows it matches. It only moves the cursor, so it never asks a host.

use crossterm::event::KeyEvent;

use super::list_keys::{ListSearch, SearchKey, Step};
use super::{InputResult, Model, VisualItem};

/// The open search and the cursor it started from, which Esc restores.
#[derive(Clone, Debug)]
pub struct BoardSearch {
    pub search: ListSearch,
    origin: Option<usize>,
    /// The query matches nothing on the board; the footer says so.
    pub no_match: bool,
}

impl Model {
    pub(super) fn open_board_search(&mut self) -> InputResult {
        self.board_search = Some(BoardSearch {
            search: ListSearch::started(),
            origin: self.selected,
            no_match: false,
        });
        self.toast = None;
        InputResult::Draw
    }

    /// Whether a row's ID, slug, title or branch contains the query.
    fn row_matches(&self, row: usize, search: &ListSearch) -> bool {
        self.board.rows.get(row).is_some_and(|row| {
            [&row.name(), &row.slug, &row.title, &row.branch]
                .iter()
                .any(|text| search.matches(text))
        })
    }

    /// The cursor stops whose rows match, in order. A folded section's
    /// header stands for the rows it hides.
    pub(crate) fn board_search_matches(&self, search: &ListSearch) -> Vec<usize> {
        if search.is_empty() {
            return Vec::new();
        }
        (0..self.item_count())
            .filter(|&index| match self.item(index) {
                Some(VisualItem::Row(row)) => self.row_matches(row, search),
                Some(VisualItem::Section(section)) => {
                    self.board.sections.get(section).is_some_and(|section| {
                        section.folded
                            && section
                                .rows
                                .iter()
                                .any(|&row| self.row_matches(row, search))
                    })
                }
                None => false,
            })
            .collect()
    }

    pub(super) fn board_search_input(&mut self, key: KeyEvent) -> InputResult {
        let Some(mut open) = self.board_search.take() else {
            return InputResult::Unchanged;
        };
        match open.search.input(key) {
            SearchKey::Submit => InputResult::Draw,
            SearchKey::Close => InputResult::Draw,
            SearchKey::Cleared => {
                // Esc, or Backspace on an empty query: back where it began.
                if let Some(origin) = open.origin {
                    self.select(origin);
                }
                InputResult::Draw
            }
            SearchKey::Unchanged => {
                self.board_search = Some(open);
                InputResult::Unchanged
            }
            SearchKey::Edited => {
                let matches = self.board_search_matches(&open.search);
                open.no_match = !open.search.is_empty() && matches.is_empty();
                match matches.first() {
                    Some(&first) => {
                        self.select(first);
                    }
                    // An emptied query puts the cursor back where it began.
                    None if open.search.is_empty() => {
                        if let Some(origin) = open.origin {
                            self.select(origin);
                        }
                    }
                    None => {}
                }
                self.board_search = Some(open);
                InputResult::Draw
            }
            SearchKey::Move(step) => {
                let matches = self.board_search_matches(&open.search);
                let forward = matches!(step, Step::Down | Step::PageDown | Step::Bottom);
                let current = self.selected.unwrap_or(0);
                let next = if forward {
                    matches
                        .iter()
                        .copied()
                        .find(|&index| index > current)
                        .or(matches.first().copied())
                } else {
                    matches
                        .iter()
                        .rev()
                        .copied()
                        .find(|&index| index < current)
                        .or(matches.last().copied())
                };
                if let Some(next) = next {
                    self.select(next);
                }
                self.board_search = Some(open);
                InputResult::Draw
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use wt_runtime::{SourceSnapshot, SourceState};

    use super::super::{InputResult, Model};
    use crate::{Board, BoardRow, BoardSection};

    /// Inbox: one, two; Later (folded): three.
    fn model() -> Model {
        let rows = ["one", "two", "three"]
            .iter()
            .enumerate()
            .map(|(index, slug)| BoardRow {
                key: (*slug).into(),
                slug: (*slug).into(),
                title: format!("Fix {slug}"),
                branch: format!("feature/{slug}"),
                id: wt_core::WorktreeId::from_index(index as u16),
                ..BoardRow::default()
            })
            .collect();
        let section = |key: &str, rows, folded| BoardSection {
            key: key.into(),
            title: key.into(),
            folded,
            rows,
        };
        let board = Board {
            rows,
            sections: vec![
                section(crate::model::INBOX_SECTION, vec![0, 1], false),
                section("Later", vec![2], true),
            ],
            ..Board::default()
        };
        let mut model = Model::default();
        model.apply(SourceSnapshot::test_live(
            Some(board),
            SourceState::Ready,
            wt_core::Domain::Git,
        ));
        model
    }

    fn press(model: &mut Model, code: KeyCode) -> InputResult {
        model.input(KeyEvent::from(code), 20)
    }

    fn typed(model: &mut Model, text: &str) {
        for letter in text.chars() {
            press(model, KeyCode::Char(letter));
        }
    }

    fn on(model: &Model) -> String {
        match model.selected_item() {
            Some(super::VisualItem::Row(row)) => model.board.rows[row].slug.clone(),
            Some(super::VisualItem::Section(section)) => {
                format!("[{}]", model.board.sections[section].title)
            }
            None => "nothing".into(),
        }
    }

    #[test]
    fn typing_moves_the_cursor_to_the_first_match_and_enter_keeps_it() {
        let mut model = model();
        let start = on(&model);
        press(&mut model, KeyCode::Char('/'));
        typed(&mut model, "TWO");
        assert_eq!(on(&model), "two");
        assert!(press(&mut model, KeyCode::Enter) != InputResult::Unchanged);
        assert!(model.board_search.is_none());
        assert_eq!(on(&model), "two");
        assert_ne!(start, "two");
    }

    #[test]
    fn a_match_in_a_folded_section_selects_its_header() {
        let mut model = model();
        press(&mut model, KeyCode::Char('/'));
        typed(&mut model, "feature/three");
        assert_eq!(on(&model), "[Later]");
        assert!(model.board.sections[1].folded, "searching never unfolds");
    }

    #[test]
    fn arrows_and_ctrl_n_p_step_through_matches() {
        let mut model = model();
        press(&mut model, KeyCode::Char('/'));
        typed(&mut model, "fix");
        assert_eq!(on(&model), "one");
        press(&mut model, KeyCode::Down);
        assert_eq!(on(&model), "two");
        model.input(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL), 20);
        assert_eq!(on(&model), "[Later]");
        model.input(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL), 20);
        assert_eq!(on(&model), "two");
        press(&mut model, KeyCode::Up);
        assert_eq!(on(&model), "one");
        assert_eq!(model.board_search.as_ref().unwrap().search.text(), "fix");
    }

    #[test]
    fn esc_or_backspace_on_empty_restores_the_cursor() {
        let mut model = model();
        let start = on(&model);
        press(&mut model, KeyCode::Char('/'));
        typed(&mut model, "two");
        press(&mut model, KeyCode::Esc);
        assert!(model.board_search.is_none());
        assert_eq!(on(&model), start);

        press(&mut model, KeyCode::Char('/'));
        typed(&mut model, "t");
        press(&mut model, KeyCode::Backspace);
        press(&mut model, KeyCode::Backspace);
        assert!(model.board_search.is_none());
        assert_eq!(on(&model), start);
    }

    #[test]
    fn no_match_leaves_the_cursor_and_says_so() {
        let mut model = model();
        press(&mut model, KeyCode::Char('/'));
        typed(&mut model, "two");
        typed(&mut model, "zzz");
        assert_eq!(on(&model), "two");
        assert!(model.board_search.as_ref().unwrap().no_match);
        model.input(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 20);
        assert!(model.board_search.is_none());
        assert_eq!(on(&model), "two", "Ctrl+C closes where the cursor is");
    }

    #[test]
    fn the_id_finds_its_row() {
        let mut model = model();
        let id = model.board.rows[1].id.unwrap().to_string();
        press(&mut model, KeyCode::Char('/'));
        typed(&mut model, &id.to_lowercase());
        assert_eq!(on(&model), "two");
    }
}
