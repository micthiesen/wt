//! The `l` picker's keys. It opens on the list, where the standard keys
//! move; `/` searches, and a name the search does not list is offered as a
//! new section, the one row a miss leaves. Enter moves the row to the
//! choice under the cursor; Esc leaves a search, then closes.

use crossterm::event::{KeyCode, KeyEvent};

use super::list_keys::{self, ListSearch, SearchKey};
use super::{InputResult, Interaction, Model, PickerPrompt, ToastTone};
use crate::{PickerAction, UiAction};

/// A picker's open search, and in the `l` picker whether the cursor is on
/// the new-name row rather than on a listed option.
#[derive(Clone, Debug, Default)]
pub struct PickerFilter {
    pub search: ListSearch,
    pub on_create: bool,
}

impl PickerFilter {
    pub fn started() -> Self {
        Self {
            search: ListSearch::started(),
            on_create: false,
        }
    }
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
        .map(|filter| filter.search.text())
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
    match choice {
        Some(SectionChoice::Listed(index)) => {
            if let Some(filter) = picker.filter.as_mut() {
                filter.on_create = false;
            }
            picker.selected = *index;
        }
        // Only a search offers the new-name row.
        Some(SectionChoice::Create(_)) => {
            if let Some(filter) = picker.filter.as_mut() {
                filter.on_create = true;
            }
        }
        None => {}
    }
}

impl Model {
    pub(super) fn section_picker_input(
        &mut self,
        key: KeyEvent,
        mut picker: PickerPrompt,
    ) -> InputResult {
        let lost = std::mem::take(&mut self.picker_choice_lost);
        let choices = section_choices(&picker);
        let at = section_cursor(&picker, &choices);
        let (moved, choose) = match picker.filter.as_mut() {
            Some(filter) => match filter.search.input(key) {
                SearchKey::Move(step) => (Some(step), false),
                SearchKey::Submit => (None, true),
                SearchKey::Close => return self.close_section_picker(),
                SearchKey::Cleared => {
                    picker.filter = None;
                    self.interaction = Interaction::Picker(picker);
                    return InputResult::Draw;
                }
                SearchKey::Edited => {
                    let choices = section_choices(&picker);
                    put_cursor(&mut picker, choices.first());
                    self.interaction = Interaction::Picker(picker);
                    return InputResult::Draw;
                }
                SearchKey::Unchanged => {
                    self.interaction = Interaction::Picker(picker);
                    return InputResult::Unchanged;
                }
            },
            None if list_keys::closes(key) => return self.close_section_picker(),
            None if list_keys::starts_search(key) => {
                picker.filter = Some(PickerFilter::started());
                self.interaction = Interaction::Picker(picker);
                return InputResult::Draw;
            }
            None => (list_keys::step(key), key.code == KeyCode::Enter),
        };
        if let Some(step) = moved {
            put_cursor(&mut picker, choices.get(step.apply(at, choices.len())));
            self.interaction = Interaction::Picker(picker);
            return InputResult::Draw;
        }
        if choose {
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
                unreachable!("only the section picker comes here")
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
        self.interaction = Interaction::Picker(picker);
        InputResult::Unchanged
    }

    fn close_section_picker(&mut self) -> InputResult {
        self.palette_closed();
        InputResult::Draw
    }

    /// Paste into an open picker's search, starting one: in the `l` picker
    /// a pasted name is a section to find or make.
    pub(super) fn paste_into_picker(&mut self, text: &str) -> bool {
        let Interaction::Picker(picker) = &mut self.interaction else {
            return false;
        };
        picker
            .filter
            .get_or_insert_with(PickerFilter::started)
            .search
            .paste(text);
        if matches!(picker.action, PickerAction::Section { .. }) {
            let choices = section_choices(picker);
            put_cursor(picker, choices.first());
        } else {
            super::interaction::cursor_to_first_match(picker);
        }
        true
    }
}
