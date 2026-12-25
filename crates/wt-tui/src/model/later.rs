//! The later view (`W`): rows set aside from the board with `w`, listed on
//! their own under the sections they are filed in. Only the board knows a
//! row is set aside; nothing else about the row changes.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::selection::ItemId;
use super::{BoardSection, InputResult, Model, UiAction, VisualItem};

/// What a key that files, folds, orders or creates answers in the later view.
const NOT_HERE: &str = "not in the later view: w brings a row back, Esc returns to the board";

impl Model {
    /// The sections the list draws: the board's, or the later view's.
    pub(crate) fn sections(&self) -> &[BoardSection] {
        if self.later_view {
            &self.board.later
        } else {
            &self.board.sections
        }
    }

    /// A board that lays out no sections draws its rows as one list.
    pub(crate) fn flat(&self) -> bool {
        !self.later_view && self.board.sections.is_empty()
    }

    /// The keys of the later view, and `w` and `W` on the board. `None`
    /// leaves the key to the board.
    pub(super) fn later_input(&mut self, key: KeyEvent) -> Option<InputResult> {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return None;
        }
        Some(match key.code {
            KeyCode::Char('w') => self.set_later(),
            KeyCode::Char('W') if self.later_view => self.leave_later_view(),
            KeyCode::Char('W') => {
                if self.board.later.is_empty() {
                    return Some(self.notify(
                        "nothing is set aside: w sets the selected worktree aside for later",
                    ));
                }
                self.later_return = self.selected.and_then(|position| self.item_id(position));
                self.later_view = true;
                self.show_list(None)
            }
            _ if !self.later_view => return None,
            KeyCode::Esc => self.leave_later_view(),
            KeyCode::Tab | KeyCode::Char('h' | 'l' | 'J' | 'K') => self.notify(NOT_HERE),
            // Each of these opens a prompt, a picker or a confirmation.
            KeyCode::Char('v' | 'L' | 'D' | 'C' | 'S' | 'n' | 'N') => self.refuse_menu(NOT_HERE),
            _ => return None,
        })
    }

    pub(super) fn leave_later_view(&mut self) -> InputResult {
        self.later_view = false;
        let back = self.later_return.take();
        self.show_list(back)
    }

    /// Draw the other list with the cursor on `at`, or on its first row.
    fn show_list(&mut self, at: Option<ItemId>) -> InputResult {
        self.rebuild_items();
        let position = at
            .and_then(|at| match at {
                ItemId::Row(key) => self.row_position(&key),
                ItemId::Section(key) => self.section_position(&key),
            })
            .unwrap_or(0);
        self.selected = None;
        self.list_anchor = None;
        self.select(position);
        InputResult::Draw
    }

    /// `w`: ask how long to set the selected row aside for, with the rows
    /// stacked on it, or every row of a folded section; in the later view,
    /// bring them back.
    fn set_later(&mut self) -> InputResult {
        let Some(section) = self.selected_section() else {
            return self.refuse_menu("select a worktree first");
        };
        if section.owed_block() {
            let title = section.title.clone();
            return self.refuse_menu(format!(
                "{title} rows stay on the board while they owe something: Tab folds them away, d removes one"
            ));
        }
        let rows = || {
            section
                .rows
                .iter()
                .filter_map(|&index| self.board.rows.get(index))
        };
        let keys: Vec<String> = match self.selected_item() {
            Some(VisualItem::Row(index)) => {
                let Some(row) = self.board.rows.get(index) else {
                    return InputResult::Unchanged;
                };
                if row.pending_creation {
                    return self.refuse_menu("worktree is still being created");
                }
                if row.host.is_some() && !row.other_repository {
                    return self.refuse_menu(
                        "another machine's worktree cannot be set aside from this board",
                    );
                }
                if row.removal.is_some() && !self.later_view {
                    return self.refuse_menu(super::input::REMOVAL_IN_PROGRESS);
                }
                // A parent is drawn before what is stacked on it.
                let mut unit = vec![row.key.clone()];
                for other in rows() {
                    if other
                        .stack_parent
                        .as_ref()
                        .is_some_and(|parent| unit.contains(parent))
                        && !unit.contains(&other.key)
                    {
                        unit.push(other.key.clone());
                    }
                }
                unit
            }
            _ => rows()
                .filter(|row| !row.pending_creation && (row.host.is_none() || row.other_repository))
                .map(|row| row.key.clone())
                .collect(),
        };
        if keys.is_empty() {
            return self.refuse_menu("nothing here can be set aside");
        }
        InputResult::Action(if self.later_view {
            UiAction::SetLater { keys, aside: None }
        } else {
            UiAction::PrepareSetAside { keys }
        })
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent};
    use ratatui::{Terminal, backend::TestBackend};
    use wt_runtime::{SourceSnapshot, SourceState};

    use wt_core::SetAside;

    use super::*;
    use crate::{Board, BoardRow, LATER_PREFIX};

    fn row(key: &str) -> BoardRow {
        BoardRow {
            key: key.into(),
            slug: key.into(),
            title: key.into(),
            ..Default::default()
        }
    }

    fn section(key: &str, rows: Vec<usize>) -> BoardSection {
        BoardSection {
            key: key.into(),
            title: if key == crate::LANDED_SECTION {
                "Landed".into()
            } else {
                key.trim_start_matches(LATER_PREFIX).into()
            },
            folded: false,
            rows,
        }
    }

    /// `one` with `two` stacked on it and `three` on the board; `mcp-a`
    /// and `mcp-b` set aside, the second waiting on the person.
    fn board() -> Board {
        let mut rows: Vec<BoardRow> = ["one", "two", "three", "mcp-a", "mcp-b"]
            .into_iter()
            .map(row)
            .collect();
        rows[1].stack_parent = Some("one".into());
        rows[3].later = Some(SetAside::Open);
        rows[4].later = Some(SetAside::Until(day("2026-12-28")));
        rows[4].needs_attention = true;
        Board {
            rows,
            sections: vec![section("Auth", vec![0, 1, 2])],
            later: vec![
                section(&format!("{LATER_PREFIX}Auth"), vec![3]),
                section(&format!("{LATER_PREFIX}MCP"), vec![4]),
            ],
            today: Some(day("2026-12-25")),
            ..Default::default()
        }
    }

    fn day(text: &str) -> wt_core::Day {
        text.parse().unwrap()
    }

    fn model(board: Board) -> Model {
        let mut model = Model::default();
        show(&mut model, board);
        model
    }

    fn show(model: &mut Model, board: Board) {
        model.apply(SourceSnapshot::test_live(
            Some(board),
            SourceState::Ready,
            wt_core::Domain::Git,
        ));
    }

    fn press(model: &mut Model, code: KeyCode) -> InputResult {
        model.input(KeyEvent::from(code), 20)
    }

    fn ch(model: &mut Model, letter: char) -> InputResult {
        press(model, KeyCode::Char(letter))
    }

    fn on(model: &Model) -> &str {
        model.selected_row().map_or("nothing", |row| &row.key)
    }

    fn toast(model: &Model) -> &str {
        model.toast.as_ref().map_or("", |(text, _)| text)
    }

    fn screen(model: &mut Model) -> String {
        let mut terminal = Terminal::new(TestBackend::new(110, 30)).unwrap();
        terminal
            .draw(|frame| crate::render::render(frame, model))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn aside(keys: &[&str], aside: Option<SetAside>) -> InputResult {
        InputResult::Action(UiAction::SetLater {
            keys: keys.iter().map(|key| (*key).to_owned()).collect(),
            aside,
        })
    }

    /// `w w` on the row the cursor is on, which names the rows it takes.
    fn w_w(model: &mut Model) -> InputResult {
        assert_eq!(ch(model, 'w'), InputResult::Draw, "{}", toast(model));
        ch(model, 'w')
    }

    #[test]
    fn w_sets_a_row_aside_with_what_is_stacked_on_it() {
        let open = Some(SetAside::Open);
        let mut model = model(board());
        assert_eq!(on(&model), "one");
        assert_eq!(w_w(&mut model), aside(&["one", "two"], open));
        ch(&mut model, 'j');
        assert_eq!(w_w(&mut model), aside(&["two"], open));
        ch(&mut model, 'j');
        assert_eq!(w_w(&mut model), aside(&["three"], open));
    }

    /// Two presses for each choice, and the day is the one the menu shows.
    #[test]
    fn each_choice_of_the_menu_is_one_more_key() {
        let mut model = model(board());
        ch(&mut model, 'w');
        let drawn = screen(&mut model);
        for text in [
            "Set 2 worktrees aside",
            "w until I bring it back",
            "3 3 days",
            "Mon Dec 28",
            "t two weeks",
            "Fri Jan 8",
            "m a month",
            "Mon Jan 25",
        ] {
            assert!(drawn.contains(text), "{text}\n{drawn}");
        }
        press(&mut model, KeyCode::Esc);
        for (code, until) in [
            (KeyCode::Enter, None),
            (KeyCode::Char('1'), Some("2026-12-26")),
            (KeyCode::Char('9'), Some("2027-01-03")),
            (KeyCode::Char('t'), Some("2027-01-08")),
            (KeyCode::Char('m'), Some("2027-01-25")),
        ] {
            ch(&mut model, 'w');
            assert_eq!(
                press(&mut model, code),
                aside(
                    &["one", "two"],
                    Some(until.map_or(SetAside::Open, |until| SetAside::Until(day(until))))
                ),
                "{code:?}"
            );
            assert!(matches!(model.interaction, crate::model::Interaction::None));
        }
    }

    #[test]
    fn w_on_a_folded_section_sets_all_its_rows_aside() {
        let mut folded = board();
        folded.sections[0].folded = true;
        let mut model = model(folded);
        assert_eq!(
            w_w(&mut model),
            aside(&["one", "two", "three"], Some(SetAside::Open))
        );
    }

    /// What a row's status says, and whatever it waits for, does not keep it
    /// on the board: only landing, a removal and a creation do.
    #[test]
    fn a_row_in_any_working_state_can_be_set_aside() {
        use wt_core::WorkState;
        for state in [
            WorkState::Todo,
            WorkState::Working,
            WorkState::NeedsHuman,
            WorkState::NeedsTesting,
            WorkState::Review,
            WorkState::Ready,
            WorkState::Verified,
        ] {
            let mut board = board();
            board.rows[2].work = Some(crate::WorkPresentation {
                effective_state: Some(state),
                blocked: state == WorkState::Todo,
                ..Default::default()
            });
            board.rows[2].needs_attention = state == WorkState::NeedsHuman;
            let mut model = model(board);
            ch(&mut model, 'j');
            ch(&mut model, 'j');
            assert_eq!(
                w_w(&mut model),
                aside(&["three"], Some(SetAside::Open)),
                "{state:?}"
            );
        }
    }

    /// The later view and the details pane say when each row is back.
    #[test]
    fn a_row_set_aside_says_the_day_it_is_back() {
        let mut model = model(board());
        ch(&mut model, 'W');
        let drawn = screen(&mut model);
        assert_eq!(drawn.matches("Mon Dec 28").count(), 1, "{drawn}");
        assert!(
            drawn.contains("Set aside until you bring it back"),
            "{drawn}"
        );
        ch(&mut model, 'j');
        let drawn = screen(&mut model);
        assert_eq!(drawn.matches("Mon Dec 28").count(), 2, "{drawn}");
        assert!(drawn.contains("Set aside until Mon Dec 28"), "{drawn}");
    }

    /// The first day back, a row says so and Space stops at it, once.
    #[test]
    fn a_row_back_today_is_marked_and_space_stops_at_it_once() {
        let mut back = board();
        back.rows[2].back_today = true;
        let mut model = model(back.clone());
        let drawn = screen(&mut model);
        assert_eq!(drawn.matches("back today").count(), 1, "{drawn}");
        ch(&mut model, ' ');
        assert_eq!(on(&model), "three");
        ch(&mut model, ' ');
        assert_eq!(toast(&model), "nothing needs you");
        // The next one to come back is stopped at in its turn.
        back.rows[0].back_today = true;
        show(&mut model, back);
        ch(&mut model, ' ');
        assert_eq!(on(&model), "one");
    }

    /// The board draws none of the rows set aside and says only how many
    /// there are; their own view draws only them and says one needs the
    /// person.
    #[test]
    fn the_later_view_lists_only_the_rows_set_aside() {
        let mut model = model(board());
        let drawn = screen(&mut model);
        assert!(
            drawn.contains("─ worktrees · 2 later (W) ─") && !drawn.contains("1 needs you"),
            "{drawn}"
        );
        assert!(
            drawn.contains("three") && !drawn.contains("mcp-a"),
            "{drawn}"
        );

        ch(&mut model, 'j');
        ch(&mut model, 'j');
        assert_eq!(on(&model), "three");
        assert_eq!(ch(&mut model, 'W'), InputResult::Draw);
        assert_eq!(on(&model), "mcp-a");
        let drawn = screen(&mut model);
        assert!(
            drawn.contains("─ later · 2 · 1 needs you · w back · Esc ─"),
            "{drawn}"
        );
        assert!(drawn.contains("Auth") && drawn.contains("MCP"), "{drawn}");
        assert!(
            drawn.contains("mcp-b") && !drawn.contains("three"),
            "{drawn}"
        );

        ch(&mut model, 'j');
        assert_eq!(ch(&mut model, 'w'), aside(&["mcp-b"], None));
        // Filing, folding, ordering and creating belong to the board.
        for key in ['v', 'h', 'J', 'D', 'n', 'S'] {
            model.toast = None;
            model.keys_settle = None;
            assert_eq!(ch(&mut model, key), InputResult::Draw, "{key}");
            assert_eq!(toast(&model), NOT_HERE, "{key}");
        }
        model.keys_settle = None;
        // Esc goes back to the row the cursor left.
        assert_eq!(press(&mut model, KeyCode::Esc), InputResult::Draw);
        assert!(!model.later_view);
        assert_eq!(on(&model), "three");
    }

    /// Bringing the last row back closes the view on that row.
    #[test]
    fn the_view_closes_with_its_last_row_and_follows_it() {
        let mut model = model(board());
        ch(&mut model, 'W');
        ch(&mut model, 'j');
        assert_eq!(on(&model), "mcp-b");
        // One comes back: the cursor stays in the view, on what is left.
        let mut one_left = board();
        one_left.rows[4].later = None;
        one_left.later.pop();
        one_left.sections.push(section("MCP", vec![4]));
        show(&mut model, one_left.clone());
        assert!(model.later_view);
        assert_eq!(on(&model), "mcp-a");
        let mut none_left = one_left;
        none_left.rows[3].later = None;
        none_left.later.clear();
        none_left.sections[0].rows.push(3);
        show(&mut model, none_left);
        assert!(!model.later_view);
        assert_eq!(on(&model), "mcp-a");
    }

    #[test]
    fn rows_that_cannot_be_set_aside_say_why() {
        let mut empty = board();
        empty.later.clear();
        empty.rows[0].host = Some("box".into());
        empty.rows[2].pending_creation = true;
        empty
            .sections
            .push(section(crate::LANDED_SECTION, vec![3, 4]));
        let mut model = model(empty);
        assert_eq!(ch(&mut model, 'W'), InputResult::Draw);
        assert!(toast(&model).starts_with("nothing is set aside"));
        assert!(!model.later_view);
        ch(&mut model, 'w');
        assert_eq!(
            toast(&model),
            "another machine's worktree cannot be set aside from this board"
        );
        // A row of another repository on this board is set aside there.
        std::sync::Arc::make_mut(&mut model.board).rows[0].other_repository = true;
        model.keys_settle = None;
        assert_eq!(
            w_w(&mut model),
            aside(&["one", "two"], Some(SetAside::Open))
        );
        ch(&mut model, 'j');
        ch(&mut model, 'j');
        ch(&mut model, 'w');
        assert_eq!(toast(&model), "worktree is still being created");
        model.keys_settle = None;
        ch(&mut model, 'j');
        ch(&mut model, 'w');
        assert_eq!(
            toast(&model),
            "Landed rows stay on the board while they owe something: Tab folds them away, d removes one"
        );
        assert!(model.keys_settle.is_some());
        model.keys_settle = None;
        // A row being removed is about to go.
        std::sync::Arc::make_mut(&mut model.board).rows[0].removal = Some(Default::default());
        ch(&mut model, 'g');
        ch(&mut model, 'w');
        assert_eq!(toast(&model), crate::model::input::REMOVAL_IN_PROGRESS);
    }
}
