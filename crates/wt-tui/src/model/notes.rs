//! The notes inbox (`F`): what the person left on a row for its agent. A
//! note waits there until the agent's next prompt carries it; adding one
//! starts nothing and interrupts nothing. The board only lists, adds and
//! deletes; delivery is the harness hook's (`wt _claude-hook`).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::interaction::prompt_editor;
use super::{InputResult, Interaction, Model, NotesPrompt, TextPrompt};
use crate::{NoteView, TextAction, UiAction};

impl Model {
    pub(crate) fn waiting_notes(&self, key: &str) -> &[NoteView] {
        self.board
            .rows
            .iter()
            .find(|row| row.key == key)
            .map_or(&[], |row| row.notes.as_slice())
    }

    /// `F` on the board: the row's inbox, or with nothing in it the
    /// textarea for its first note.
    pub(super) fn open_notes(&mut self) -> InputResult {
        let Some(row) = self.actionable_row() else {
            return self.refuse_menu("select a worktree first");
        };
        let key = row.key.clone();
        self.interaction = if row.notes.is_empty() {
            self.note_prompt(&key)
        } else {
            Interaction::Notes(NotesPrompt {
                key,
                ..NotesPrompt::default()
            })
        };
        InputResult::Draw
    }

    fn note_prompt(&self, key: &str) -> Interaction {
        let action = TextAction::Note {
            key: key.to_owned(),
        };
        Interaction::Text(TextPrompt {
            editor: prompt_editor(&action, ""),
            action,
            prompt: "Note for the agent".into(),
            allow_empty: false,
        })
    }

    /// A note's textarea closed without one: back to the inbox when it has
    /// anything to show.
    pub(super) fn back_to_notes(&mut self, key: &str) {
        if !self.waiting_notes(key).is_empty() {
            self.interaction = Interaction::Notes(NotesPrompt {
                key: key.to_owned(),
                ..NotesPrompt::default()
            });
        }
    }

    pub(super) fn notes_input(&mut self, key: KeyEvent, mut view: NotesPrompt) -> InputResult {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        // A named note is deleted by the second `d` and kept by anything
        // else, which does nothing more.
        if let Some(armed) = view.armed.take() {
            let still_there = self
                .waiting_notes(&view.key)
                .iter()
                .any(|note| note.id == armed);
            let delete = key.code == KeyCode::Char('d') && !control && still_there;
            let row = view.key.clone();
            self.interaction = Interaction::Notes(view);
            return if delete {
                InputResult::Action(UiAction::DeleteNote {
                    key: row,
                    id: armed,
                })
            } else {
                InputResult::Draw
            };
        }
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'F'))
            || (control && key.code == KeyCode::Char('c'))
        {
            return InputResult::Draw;
        }
        if control {
            self.interaction = Interaction::Notes(view);
            return InputResult::Unchanged;
        }
        let notes = self.waiting_notes(&view.key);
        let at: usize = view
            .selected
            .as_ref()
            .and_then(|id| notes.iter().position(|note| &note.id == id))
            .unwrap_or(0);
        let last = notes.len().saturating_sub(1);
        let to = match key.code {
            KeyCode::Char('j') | KeyCode::Down => Some((at + 1).min(last)),
            KeyCode::Char('k') | KeyCode::Up => Some(at.saturating_sub(1)),
            KeyCode::Char('g') | KeyCode::Home => Some(0),
            KeyCode::Char('G') | KeyCode::End => Some(last),
            _ => None,
        };
        if let Some(to) = to {
            let moved = to != at;
            view.selected = notes.get(to).map(|note| note.id.clone());
            self.interaction = Interaction::Notes(view);
            return if moved {
                InputResult::Draw
            } else {
                InputResult::Unchanged
            };
        }
        match key.code {
            KeyCode::Char('a') => {
                self.interaction = self.note_prompt(&view.key);
                InputResult::Draw
            }
            KeyCode::Char('d') => {
                let refusal = match notes.get(at) {
                    None => Some("no note to delete: a writes one"),
                    // Its id is the store's, which the board has not read yet.
                    Some(note) if note.id.is_empty() => Some("that note is still being saved"),
                    Some(note) => {
                        view.selected = Some(note.id.clone());
                        view.armed = Some(note.id.clone());
                        None
                    }
                };
                self.interaction = Interaction::Notes(view);
                match refusal {
                    Some(refusal) => self.notify(refusal),
                    None => InputResult::Draw,
                }
            }
            _ => {
                self.interaction = Interaction::Notes(view);
                InputResult::Unchanged
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent};
    use ratatui::{Terminal, backend::TestBackend};
    use wt_runtime::{SourceSnapshot, SourceState};

    use super::*;
    use crate::{Board, BoardRow};

    fn note(id: &str, text: &str) -> NoteView {
        NoteView {
            id: id.into(),
            text: text.into(),
            at_ms: 1,
        }
    }

    /// `plain` with nothing waiting and `noted` with two notes.
    fn model() -> Model {
        let row = |key: &str, notes: Vec<NoteView>| BoardRow {
            key: key.into(),
            slug: key.into(),
            title: key.into(),
            notes,
            ..Default::default()
        };
        let board = Board {
            rows: vec![
                row("plain", Vec::new()),
                row(
                    "noted",
                    vec![
                        note("1", "recaps are being reworked on another branch"),
                        note("2", "ask before touching share"),
                    ],
                ),
            ],
            ..Default::default()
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

    fn ch(model: &mut Model, letter: char) -> InputResult {
        press(model, KeyCode::Char(letter))
    }

    fn open(model: &Model) -> &'static str {
        match &model.interaction {
            Interaction::None => "board",
            Interaction::Notes(_) => "inbox",
            Interaction::Text(_) => "textarea",
            _ => "other",
        }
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

    /// With nothing waiting `F` goes straight to writing; the note is sent
    /// on Enter and the inbox stays open on it.
    #[test]
    fn the_first_note_is_written_at_once_and_the_inbox_stays_open() {
        let mut model = model();
        assert_eq!(ch(&mut model, 'F'), InputResult::Draw);
        assert_eq!(open(&model), "textarea");
        let drawn = screen(&mut model);
        for text in [
            "No notes waiting.",
            "Handed to the agent",
            "Note for the agent",
        ] {
            assert!(drawn.contains(text), "{text}\n{drawn}");
        }
        // Nothing typed, nothing sent.
        assert_eq!(press(&mut model, KeyCode::Enter), InputResult::Unchanged);
        for letter in "hi".chars() {
            ch(&mut model, letter);
        }
        assert_eq!(
            press(&mut model, KeyCode::Enter),
            InputResult::Action(UiAction::AddNote {
                key: "plain".into(),
                text: "hi".into(),
            })
        );
        assert_eq!(open(&model), "inbox");
        press(&mut model, KeyCode::Esc);
        assert_eq!(open(&model), "board");
        // Leaving the first note unwritten leaves no empty inbox behind.
        ch(&mut model, 'F');
        press(&mut model, KeyCode::Esc);
        assert_eq!(open(&model), "board");
    }

    #[test]
    fn a_note_is_deleted_by_a_second_d_and_kept_by_any_other_key() {
        let mut model = model();
        ch(&mut model, 'j');
        ch(&mut model, 'F');
        assert_eq!(open(&model), "inbox");
        let drawn = screen(&mut model);
        for text in [
            "recaps are being reworked on another branch",
            "ask before touching share",
            "d d delete",
        ] {
            assert!(drawn.contains(text), "{text}\n{drawn}");
        }
        ch(&mut model, 'j');
        assert_eq!(ch(&mut model, 'd'), InputResult::Draw);
        assert!(screen(&mut model).contains("d delete this note"));
        // Esc keeps the note and the inbox.
        assert_eq!(press(&mut model, KeyCode::Esc), InputResult::Draw);
        assert_eq!(open(&model), "inbox");
        ch(&mut model, 'd');
        assert_eq!(
            ch(&mut model, 'd'),
            InputResult::Action(UiAction::DeleteNote {
                key: "noted".into(),
                id: "2".into(),
            })
        );
        assert_eq!(open(&model), "inbox");
        // `a` writes another; leaving the textarea returns to the inbox.
        ch(&mut model, 'a');
        assert_eq!(open(&model), "textarea");
        press(&mut model, KeyCode::Esc);
        assert_eq!(open(&model), "inbox");
        ch(&mut model, 'F');
        assert_eq!(open(&model), "board");
    }

    #[test]
    fn the_worktree_pane_says_notes_are_waiting() {
        let mut model = model();
        assert!(!screen(&mut model).contains("for the agent's next prompt"));
        ch(&mut model, 'j');
        let drawn = screen(&mut model);
        assert!(
            drawn.contains("2 notes wait for the agent's next prompt (F)"),
            "{drawn}"
        );
    }
}
