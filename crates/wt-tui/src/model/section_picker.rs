//! The `l` picker's keys. Typing filters the list; a name it does not
//! list is offered as a new section, the one row a miss leaves. Enter moves
//! the row to the choice under the cursor; Esc closes.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{InputResult, Interaction, Model, PickerPrompt, ToastTone};
use crate::{LineEditor, PickerAction, UiAction, editor::EditResult};

/// What the person typed into a filtering picker, and whether the cursor
/// is on the new-name row rather than on a listed option.
#[derive(Clone, Debug, Default)]
pub struct PickerFilter {
    pub editor: LineEditor,
    pub on_create: bool,
}

/// One row of the filtered list: a listed option by index, or a new
/// section by the name typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SectionChoice {
    Listed(usize),
    Create(String),
}

/// The rows the picker shows under its filter, in order: the options whose
/// label contains the typed text (any case), then the typed name as a new
/// section unless an option already has that name.
pub fn section_choices(picker: &PickerPrompt) -> Vec<SectionChoice> {
    let typed = picker
        .filter
        .as_ref()
        .map(|filter| filter.editor.text())
        .unwrap_or_default();
    let name = typed.trim();
    let query = name.to_lowercase();
    let mut choices: Vec<SectionChoice> = picker
        .options
        .iter()
        .enumerate()
        .filter(|(_, option)| option.label.to_lowercase().contains(&query))
        .map(|(index, _)| SectionChoice::Listed(index))
        .collect();
    let listed = picker
        .options
        .iter()
        .any(|option| option.label.trim().to_lowercase() == query);
    if !name.is_empty() && !listed {
        choices.push(SectionChoice::Create(name.to_owned()));
    }
    choices
}

/// The row under the cursor, as a position in `section_choices`: the
/// highlighted option while it is listed, else the first row.
pub fn section_cursor(picker: &PickerPrompt, choices: &[SectionChoice]) -> usize {
    let on_create = picker
        .filter
        .as_ref()
        .is_some_and(|filter| filter.on_create);
    choices
        .iter()
        .position(|choice| match choice {
            SectionChoice::Create(_) => on_create,
            SectionChoice::Listed(index) => !on_create && *index == picker.selected,
        })
        .unwrap_or(0)
}

fn put_cursor(picker: &mut PickerPrompt, choice: Option<&SectionChoice>) {
    let filter = picker.filter.get_or_insert_with(PickerFilter::default);
    match choice {
        Some(SectionChoice::Listed(index)) => {
            filter.on_create = false;
            picker.selected = *index;
        }
        Some(SectionChoice::Create(_)) => filter.on_create = true,
        None => {}
    }
}

impl Model {
    pub(super) fn section_picker_input(
        &mut self,
        key: KeyEvent,
        mut picker: PickerPrompt,
    ) -> InputResult {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let lost = std::mem::take(&mut self.picker_choice_lost);
        let choices = section_choices(&picker);
        let at = section_cursor(&picker, &choices);
        let last = choices.len().saturating_sub(1);
        let moved = match key.code {
            KeyCode::Esc => return self.close_section_picker(),
            KeyCode::Char('c') if control => return self.close_section_picker(),
            KeyCode::Up => Some(at.saturating_sub(1)),
            KeyCode::Char('p' | 'k') if control => Some(at.saturating_sub(1)),
            KeyCode::Down => Some((at + 1).min(last)),
            KeyCode::Char('n' | 'j') if control => Some((at + 1).min(last)),
            KeyCode::PageUp => Some(at.saturating_sub(5)),
            KeyCode::PageDown => Some((at + 5).min(last)),
            _ => None,
        };
        if let Some(next) = moved {
            put_cursor(&mut picker, choices.get(next));
            self.interaction = Interaction::Picker(picker);
            return InputResult::Draw;
        }
        if key.code == KeyCode::Enter {
            // The list changed under the cursor since the person chose.
            if lost {
                self.interaction = Interaction::Picker(picker);
                self.toast = Some((
                    "key ignored: the highlighted choice changed".into(),
                    ToastTone::Notice,
                ));
                return InputResult::Draw;
            }
            let PickerAction::Section { key: row, seen } = &picker.action else {
                unreachable!("only the section picker filters")
            };
            let (section, label) = match choices.get(at) {
                Some(SectionChoice::Listed(index)) => {
                    let option = &picker.options[*index];
                    (option.value.clone(), option.label.clone())
                }
                Some(SectionChoice::Create(name)) => (Some(name.clone()), name.clone()),
                None => {
                    self.interaction = Interaction::Picker(picker);
                    return InputResult::Unchanged;
                }
            };
            if seen.as_ref().is_some_and(|seen| seen.0 == section) {
                self.toast = Some((format!("already in {label}"), ToastTone::Notice));
                return InputResult::Draw;
            }
            self.last_section_target = Some(section.clone());
            if let Some(result) = self.defer_creation_move(row, &section) {
                return result;
            }
            return InputResult::Action(UiAction::MoveSection {
                key: row.clone(),
                section,
                seen: seen.clone(),
            });
        }
        let filter = picker.filter.get_or_insert_with(PickerFilter::default);
        let result = filter.editor.input(key);
        if result == EditResult::Changed {
            let choices = section_choices(&picker);
            put_cursor(&mut picker, choices.first());
        }
        self.interaction = Interaction::Picker(picker);
        if result == EditResult::Changed {
            InputResult::Draw
        } else {
            InputResult::Unchanged
        }
    }

    fn close_section_picker(&mut self) -> InputResult {
        self.palette_closed();
        InputResult::Draw
    }

    /// Paste into an open section picker's filter.
    pub(super) fn paste_into_picker(&mut self, text: &str) -> bool {
        let Interaction::Picker(picker) = &mut self.interaction else {
            return false;
        };
        let Some(filter) = picker.filter.as_mut() else {
            return false;
        };
        filter.editor.paste(text);
        let choices = section_choices(picker);
        put_cursor(picker, choices.first());
        true
    }
}

/// A picker that filters as you type: only the section picker.
pub(super) fn filters(action: &PickerAction) -> Option<PickerFilter> {
    matches!(action, PickerAction::Section { .. }).then(PickerFilter::default)
}
