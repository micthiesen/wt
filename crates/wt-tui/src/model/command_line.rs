//! The command line (`:`): a wt command typed in the footer and run by the
//! host, its output shown in a panel along the bottom of the board.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{InputResult, Interaction, Model, VisualItem};
use crate::{LineEditor, UiAction, editor::EditResult};

/// The most commands the history keeps.
const HISTORY: usize = 100;

/// The open command line. `recalled` is the history entry on show, and
/// `draft` the line that was being typed before the first recall.
pub struct CommandLine {
    pub editor: LineEditor,
    recalled: Option<usize>,
    draft: String,
    /// Why Enter did not run what is typed; cleared by the next edit.
    pub error: Option<&'static str>,
}

/// A finished command's output, read-only.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct OutputPanel {
    pub title: String,
    pub lines: Vec<String>,
    pub scroll: usize,
    /// How far and by how many rows the last draw could scroll; bound the
    /// scroll keys.
    pub(crate) max_scroll: usize,
    pub(crate) rows: usize,
}

impl OutputPanel {
    pub(crate) fn new(title: String, lines: Vec<String>) -> Self {
        Self {
            title,
            lines,
            ..Self::default()
        }
    }
}

/// Whether `action` runs a wt command, whichever host it is sent to.
pub(crate) fn runs_command(action: &UiAction) -> bool {
    match action {
        UiAction::OnHost { action, .. } => runs_command(action),
        action => matches!(action, UiAction::RunCommand { .. }),
    }
}

/// The arguments of a typed command, split as a shell splits words but
/// with no expansion, and without a leading `wt`.
pub(crate) fn split(text: &str) -> Result<Vec<String>, &'static str> {
    let mut words = shlex::split(text).ok_or("unmatched quote")?;
    if words.first().is_some_and(|word| word == "wt") {
        words.remove(0);
    }
    Ok(words)
}

impl Model {
    pub(super) fn open_command_line(&mut self) -> InputResult {
        self.command_line = Some(CommandLine {
            editor: LineEditor::new(""),
            recalled: None,
            draft: String::new(),
            error: None,
        });
        self.toast = None;
        InputResult::Draw
    }

    /// The checkout a command runs in: the selected row's when it is a
    /// local checkout, else none, which the host reads as the main clone.
    /// A remote row's checkout is not on this machine.
    fn command_directory(&self) -> Option<String> {
        let Some(VisualItem::Row(index)) = self.selected_item() else {
            return None;
        };
        self.board
            .rows
            .get(index)
            .filter(|row| row.host.is_none() && !row.pending_creation && row.removal.is_none())
            .map(|row| row.key.clone())
    }

    pub(super) fn command_line_input(&mut self, key: KeyEvent) -> InputResult {
        let Some(mut line) = self.command_line.take() else {
            return InputResult::Unchanged;
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let older = matches!(key.code, KeyCode::Up) || (control && key.code == KeyCode::Char('p'));
        let newer =
            matches!(key.code, KeyCode::Down) || (control && key.code == KeyCode::Char('n'));
        if older || newer {
            let moved = self.recall(&mut line, older);
            self.command_line = Some(line);
            return if moved {
                InputResult::Draw
            } else {
                InputResult::Unchanged
            };
        }
        match line.editor.input(key) {
            EditResult::Cancel => InputResult::Draw,
            EditResult::Unchanged => {
                self.command_line = Some(line);
                InputResult::Unchanged
            }
            EditResult::Changed => {
                line.error = None;
                self.command_line = Some(line);
                InputResult::Draw
            }
            EditResult::Submit => {
                let text = line.editor.text().trim().to_owned();
                let args = match split(&text) {
                    Ok(args) if args.is_empty() => {
                        self.command_line = Some(line);
                        return InputResult::Unchanged;
                    }
                    Ok(args) => args,
                    Err(error) => {
                        line.error = Some(error);
                        self.command_line = Some(line);
                        return InputResult::Draw;
                    }
                };
                if self.command_history.last() != Some(&text) {
                    self.command_history.push(text);
                    if self.command_history.len() > HISTORY {
                        self.command_history.remove(0);
                    }
                }
                InputResult::Action(UiAction::RunCommand {
                    key: self.command_directory(),
                    args,
                })
            }
        }
    }

    /// Show the next older or newer history entry; past the newest, the
    /// line being typed before the first recall comes back.
    fn recall(&self, line: &mut CommandLine, older: bool) -> bool {
        let history = &self.command_history;
        let next = match (line.recalled, older) {
            (None, true) if !history.is_empty() => Some(history.len() - 1),
            (Some(index), true) if index > 0 => Some(index - 1),
            (Some(index), false) if index + 1 < history.len() => Some(index + 1),
            (Some(_), false) => None,
            _ => return false,
        };
        if line.recalled.is_none() {
            line.draft = line.editor.text();
        }
        line.recalled = next;
        line.editor = LineEditor::new(next.map_or(&line.draft, |index| &history[index]));
        line.error = None;
        true
    }

    /// Keys of the output panel: scroll, copy, a new command, or close.
    pub(super) fn output_input(&mut self, key: KeyEvent, mut panel: OutputPanel) -> InputResult {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') if !control => InputResult::Draw,
            KeyCode::Char('c') if control => InputResult::Draw,
            KeyCode::Char(':') if !control => self.open_command_line(),
            KeyCode::Char('y') if !control => {
                if panel.lines.is_empty() {
                    self.interaction = Interaction::Output(panel);
                    return self.notify("nothing to copy");
                }
                let value = panel.lines.join("\n");
                self.interaction = Interaction::Output(panel);
                InputResult::Action(UiAction::Copy {
                    value,
                    label: "output".into(),
                })
            }
            _ => {
                let (maximum, rows) = (panel.max_scroll, panel.rows);
                let moved = super::overlay_scroll(key, &mut panel.scroll, maximum, rows);
                self.interaction = Interaction::Output(panel);
                if moved {
                    InputResult::Draw
                } else {
                    InputResult::Unchanged
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use wt_runtime::{SourceSnapshot, SourceState};

    use super::super::{InputResult, Interaction, Model};
    use super::{OutputPanel, split};
    use crate::{Board, BoardRow, BoardSection, UiAction, UiModal, UiReply};

    /// Inbox: one, two (on another host).
    fn model() -> Model {
        let row = |slug: &str, host: Option<&str>| BoardRow {
            key: slug.into(),
            slug: slug.into(),
            host: host.map(str::to_owned),
            ..BoardRow::default()
        };
        let board = Board {
            rows: vec![row("one", None), row("two", Some("cachy"))],
            sections: vec![BoardSection {
                key: crate::model::INBOX_SECTION.into(),
                title: "Inbox".into(),
                folded: false,
                rows: vec![0, 1],
            }],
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

    fn line(model: &Model) -> String {
        model.command_line.as_ref().unwrap().editor.text()
    }

    /// Type a command after `:` and press Enter.
    fn run(model: &mut Model, text: &str) -> InputResult {
        press(model, KeyCode::Char(':'));
        typed(model, text);
        press(model, KeyCode::Enter)
    }

    #[test]
    fn words_split_as_a_shell_splits_them_without_the_program() {
        assert_eq!(split("wt doctor").unwrap(), ["doctor"]);
        assert_eq!(
            split(r#"ls --json 'two words' "and $HOME""#).unwrap(),
            ["ls", "--json", "two words", "and $HOME"]
        );
        assert_eq!(split("orphans | head").unwrap(), ["orphans", "|", "head"]);
        assert!(split("   ").unwrap().is_empty());
        assert!(split("wt").unwrap().is_empty());
        assert_eq!(split("ls 'open"), Err("unmatched quote"));
    }

    #[test]
    fn enter_runs_the_command_in_the_selected_rows_checkout() {
        let mut model = model();
        let InputResult::Action(action) = run(&mut model, "wt doctor --fix") else {
            panic!("Enter sends the command")
        };
        assert_eq!(
            action,
            UiAction::RunCommand {
                key: Some("one".into()),
                args: vec!["doctor".into(), "--fix".into()],
            }
        );
        assert!(model.command_line.is_none());
        let Interaction::Loading(loading) = &model.interaction else {
            panic!("the panel opens with the key")
        };
        assert_eq!(loading.title, "wt doctor --fix");
    }

    #[test]
    fn a_remote_row_runs_the_command_in_the_main_clone() {
        let mut model = model();
        press(&mut model, KeyCode::Char('j'));
        let InputResult::Action(UiAction::RunCommand { key, .. }) = run(&mut model, "ls") else {
            panic!("Enter sends the command")
        };
        assert_eq!(key, None);
    }

    #[test]
    fn empty_or_unparsable_input_runs_nothing() {
        let mut model = model();
        assert_eq!(run(&mut model, "  "), InputResult::Unchanged);
        assert!(model.command_line.is_some());
        press(&mut model, KeyCode::Esc);
        assert!(model.command_line.is_none());
        assert_eq!(run(&mut model, "ls 'open"), InputResult::Draw);
        assert_eq!(
            model.command_line.as_ref().unwrap().error,
            Some("unmatched quote")
        );
        assert!(model.command_history.is_empty());
    }

    #[test]
    fn up_and_down_walk_the_history_and_bring_back_the_typed_line() {
        let mut model = model();
        for command in ["ls", "doctor", "doctor"] {
            run(&mut model, command);
            model.interaction = Interaction::None;
        }
        assert_eq!(model.command_history, ["ls", "doctor"], "repeats kept once");
        press(&mut model, KeyCode::Char(':'));
        typed(&mut model, "or");
        press(&mut model, KeyCode::Up);
        assert_eq!(line(&model), "doctor");
        model.input(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL), 20);
        assert_eq!(line(&model), "ls");
        assert_eq!(press(&mut model, KeyCode::Up), InputResult::Unchanged);
        assert_eq!(line(&model), "ls");
        model.input(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL), 20);
        assert_eq!(line(&model), "doctor");
        press(&mut model, KeyCode::Down);
        assert_eq!(line(&model), "or");
        assert_eq!(press(&mut model, KeyCode::Down), InputResult::Unchanged);
        // A recalled line runs as typed.
        press(&mut model, KeyCode::Up);
        let InputResult::Action(UiAction::RunCommand { args, .. }) =
            press(&mut model, KeyCode::Enter)
        else {
            panic!("Enter sends the recalled command")
        };
        assert_eq!(args, ["doctor"]);
    }

    #[test]
    fn the_reply_fills_the_panel_and_closing_it_while_running_cancels() {
        let mut model = model();
        let InputResult::Action(action) = run(&mut model, "ls") else {
            panic!()
        };
        let generation = model.ui_generation;
        model.begin_action(7, &action);
        model.reply(UiReply {
            operation_id: Some(7),
            ui_generation: Some(generation),
            modal: Some(UiModal::Log {
                title: "wt ls · exit 0 · 0.2s".into(),
                lines: vec!["one".into(), "two".into()],
                close_key: None,
                refresh: None,
            }),
            ..Default::default()
        });
        let Interaction::Output(panel) = &model.interaction else {
            panic!("the output fills the panel, not a log overlay")
        };
        assert_eq!(panel.title, "wt ls · exit 0 · 0.2s");
        assert_eq!(panel.lines, ["one", "two"]);

        model.interaction = Interaction::None;
        let InputResult::Action(action) = run(&mut model, "doctor") else {
            panic!()
        };
        model.begin_action(8, &action);
        let token = tokio_util::sync::CancellationToken::new();
        model.pending_request.as_mut().unwrap()._cancel_on_drop = Some(token.clone().drop_guard());
        assert_eq!(press(&mut model, KeyCode::Esc), InputResult::Draw);
        assert!(token.is_cancelled(), "closing left the command running");
        assert!(matches!(model.interaction, Interaction::None));
    }

    fn panel(model: &mut Model, lines: usize) {
        let mut panel = OutputPanel::new(
            "wt ls".into(),
            (0..lines).map(|line| format!("line {line}")).collect(),
        );
        panel.rows = 5;
        panel.max_scroll = lines.saturating_sub(5);
        model.interaction = Interaction::Output(panel);
    }

    fn scroll(model: &Model) -> usize {
        match &model.interaction {
            Interaction::Output(panel) => panel.scroll,
            _ => panic!("the panel closed"),
        }
    }

    #[test]
    fn the_panel_scrolls_copies_and_closes() {
        let mut model = model();
        panel(&mut model, 20);
        assert_eq!(press(&mut model, KeyCode::Char('j')), InputResult::Draw);
        assert_eq!(scroll(&model), 3);
        press(&mut model, KeyCode::Char('G'));
        assert_eq!(scroll(&model), 15);
        model.input(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), 20);
        assert_eq!(scroll(&model), 13);
        press(&mut model, KeyCode::Char('g'));
        assert_eq!(scroll(&model), 0);
        assert_eq!(press(&mut model, KeyCode::Char('k')), InputResult::Draw);
        assert_eq!(scroll(&model), 0);
        // Keys meant for the board do nothing under the panel.
        assert_eq!(
            press(&mut model, KeyCode::Char('d')),
            InputResult::Unchanged
        );

        let InputResult::Action(UiAction::Copy { value, label }) =
            press(&mut model, KeyCode::Char('y'))
        else {
            panic!("y copies the output")
        };
        assert_eq!(value.lines().count(), 20);
        assert!(value.starts_with("line 0\nline 1\n"));
        assert_eq!(label, "output");
        assert!(matches!(model.interaction, Interaction::Output(_)));

        for close in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Enter] {
            panel(&mut model, 2);
            assert_eq!(press(&mut model, close), InputResult::Draw);
            assert!(matches!(model.interaction, Interaction::None), "{close:?}");
            assert!(!model.layer_open());
        }

        panel(&mut model, 2);
        press(&mut model, KeyCode::Char(':'));
        assert!(matches!(model.interaction, Interaction::None));
        assert!(model.command_line.is_some(), ": starts another command");
    }

    #[test]
    fn empty_output_has_nothing_to_copy() {
        let mut model = model();
        panel(&mut model, 0);
        assert_eq!(press(&mut model, KeyCode::Char('y')), InputResult::Draw);
        assert!(matches!(model.interaction, Interaction::Output(_)));
        assert_eq!(model.toast.as_ref().unwrap().0, "nothing to copy");
    }
}
