//! Modal prompts and overlays: their state, their keymaps, and the shared
//! scroll and picker helpers.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::list_keys::{self, SearchKey};
use super::{InputResult, Model, ToastTone};
use crate::{
    ConfirmAction, LineEditor, PickerAction, PickerOption, TextAction, UiAction,
    cleanup::{self, CleanupPreview},
    editor::EditResult,
};

pub struct TitlePrompt {
    pub key: String,
    pub editor: LineEditor,
}

/// The editor a prompt opens with: free text that may run long (a prompt
/// for an agent, verification steps, a status note) gets the textarea;
/// names, ids, arguments and the create line stay one footer line.
pub(crate) fn prompt_editor(action: &TextAction, initial: &str) -> LineEditor {
    match action {
        TextAction::ActionExtras { .. }
        | TextAction::VerifyAfterMerge { .. }
        | TextAction::Note { .. }
        | TextAction::AnswerPrompt { .. }
        | TextAction::AnswerAsk { .. } => LineEditor::textarea(initial, true),
        // A note is one line wherever it is shown.
        TextAction::StatusNote { .. } => LineEditor::textarea(initial, false),
        TextAction::ActionArg { .. }
        | TextAction::Create { .. }
        | TextAction::RenameSection { .. }
        | TextAction::IssueOverride { .. } => LineEditor::new(initial),
    }
}

pub struct TextPrompt {
    pub action: TextAction,
    pub prompt: String,
    pub editor: LineEditor,
    pub allow_empty: bool,
}

pub struct PickerPrompt {
    pub action: PickerAction,
    pub title: String,
    pub options: Vec<PickerOption>,
    pub selected: usize,
    /// What is typed into a picker that filters as you type.
    pub filter: Option<super::PickerFilter>,
}

pub struct ConfirmPrompt {
    pub action: ConfirmAction,
    pub title: String,
    pub lines: Vec<String>,
    pub selected: usize,
    pub cancel_key: Option<char>,
}

/// The overlay of content its host is still fetching. It is on screen from
/// the keypress, so the keys are its own while it loads.
#[derive(Debug, PartialEq, Eq)]
pub struct LoadingPrompt {
    pub title: String,
    /// The extra key that closes the filled overlay closes this one too.
    pub close_key: Option<char>,
    /// The request that fetches the content, as the key asked for it.
    pub(crate) action: UiAction,
    /// That request's id once the terminal has sent it.
    pub(crate) request: Option<u64>,
    pub(crate) started: tokio::time::Instant,
}

/// The open history modal (`H`). `key` names the row; its lines are rebuilt
/// from the board on every draw.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TimelinePrompt {
    pub key: String,
    pub scroll: usize,
    /// How far the last draw could scroll; bounds the scroll keys.
    pub(crate) max_scroll: usize,
    /// The first entry the last draw showed, its distance below the top
    /// line, and the scroll it was drawn at.
    pub(crate) anchor: Option<(u64, usize, usize)>,
}

/// The open notes inbox (`F`). `key` names the row; its notes are read from
/// the board on every draw.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct NotesPrompt {
    pub key: String,
    /// The note under the cursor, by id: the first when it is gone.
    pub selected: Option<String>,
    /// The note a first `d` named; a second deletes it.
    pub armed: Option<String>,
}

/// The open "What's new" overlay (`U`), drawn from the release notes this
/// build carries and the board's `release`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct WhatsNewView {
    pub scroll: usize,
    /// How far the last draw could scroll; bounds the scroll keys.
    pub(crate) max_scroll: usize,
}

#[derive(Default)]
pub enum Interaction {
    #[default]
    None,
    Text(TextPrompt),
    Picker(PickerPrompt),
    Confirm(ConfirmPrompt),
    Log {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
    /// The automations overlay. Its lists come from the live board.
    Automations {
        scroll: usize,
    },
    Timeline(TimelinePrompt),
    Notes(NotesPrompt),
    WhatsNew(WhatsNewView),
    Decision(super::DecisionPrompt),
    Loading(LoadingPrompt),
    /// A wt command's output, in the panel along the bottom.
    Output(super::OutputPanel),
}

impl Model {
    pub(super) fn interaction_input(
        &mut self,
        key: KeyEvent,
        mut interaction: Interaction,
        height: usize,
    ) -> InputResult {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let code = key.code;
        if matches!(&interaction, Interaction::Picker(picker) if matches!(picker.action, PickerAction::Section { .. }))
        {
            let Interaction::Picker(picker) = interaction else {
                unreachable!()
            };
            return self.section_picker_input(key, picker);
        }
        match &mut interaction {
            Interaction::None => InputResult::Unchanged,
            // Its keys are handled before any other dispatch; see
            // `Model::loading_input`.
            Interaction::Loading(_) => {
                self.interaction = interaction;
                InputResult::Unchanged
            }
            Interaction::Output(_) => {
                let Interaction::Output(panel) = interaction else {
                    unreachable!()
                };
                self.output_input(key, panel)
            }
            Interaction::Log {
                title,
                lines,
                scroll,
            } => {
                if code == KeyCode::Char('V')
                    && !control
                    && *title == cleanup::LOG_TITLE
                    && self.toggle_cleanup_review(None)
                {
                    self.interaction = interaction;
                    return InputResult::Draw;
                }
                // The cleanup review drawn in this overlay is not a log to
                // search.
                if *title != cleanup::LOG_TITLE {
                    let shown = lines
                        .iter()
                        .filter(|line| self.log_search.matches(line))
                        .count();
                    let maximum = shown.saturating_sub(1);
                    match super::overlay_search(&mut self.log_search, key, scroll, maximum, height)
                    {
                        Some(super::OverlaySearch::Took(changed)) => {
                            self.interaction = interaction;
                            return if changed {
                                InputResult::Draw
                            } else {
                                InputResult::Unchanged
                            };
                        }
                        Some(super::OverlaySearch::Close) => {
                            self.log_close_key = None;
                            self.log_refresh = None;
                            return InputResult::Draw;
                        }
                        None => {}
                    }
                }
                let close_key = self
                    .log_close_key
                    .is_some_and(|close| !control && code == KeyCode::Char(close));
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
                    || (control && key.code == KeyCode::Char('c'))
                    || close_key
                {
                    self.log_close_key = None;
                    self.log_refresh = None;
                    return InputResult::Draw;
                }
                let shown = lines
                    .iter()
                    .filter(|line| self.log_search.matches(line))
                    .count();
                let moved = overlay_scroll(key, scroll, shown.saturating_sub(1), height);
                self.interaction = interaction;
                if moved {
                    InputResult::Draw
                } else {
                    InputResult::Unchanged
                }
            }
            Interaction::Automations { scroll } => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'Q'))
                    || (control && key.code == KeyCode::Char('c'))
                {
                    return InputResult::Draw;
                }
                if code == KeyCode::Char('A') && !control {
                    let paused = self.board.automations_paused;
                    self.interaction = interaction;
                    return InputResult::Action(UiAction::ToggleAutomations {
                        key: None,
                        seen: Some(crate::Seen(paused)),
                    });
                }
                if code == KeyCode::Char('c') && !control {
                    self.interaction = interaction;
                    return InputResult::Action(UiAction::CancelAutomations);
                }
                if code == KeyCode::Char('r') && !control {
                    self.interaction = interaction;
                    return InputResult::Action(UiAction::PrepareRoutines);
                }
                let maximum = crate::render::automation_line_count(&self.board).saturating_sub(1);
                let moved = overlay_scroll(key, scroll, maximum, height);
                self.interaction = interaction;
                if moved {
                    InputResult::Draw
                } else {
                    InputResult::Unchanged
                }
            }
            Interaction::WhatsNew(view) => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'U'))
                    || (control && key.code == KeyCode::Char('c'))
                {
                    return InputResult::Draw;
                }
                let maximum = view.max_scroll;
                let moved = overlay_scroll(key, &mut view.scroll, maximum, height);
                self.interaction = interaction;
                if moved {
                    InputResult::Draw
                } else {
                    InputResult::Unchanged
                }
            }
            Interaction::Timeline(view) => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'H'))
                    || (control && key.code == KeyCode::Char('c'))
                {
                    return InputResult::Draw;
                }
                let maximum = view.max_scroll;
                let moved = overlay_scroll(key, &mut view.scroll, maximum, height);
                self.interaction = interaction;
                if moved {
                    InputResult::Draw
                } else {
                    InputResult::Unchanged
                }
            }
            Interaction::Notes(_) => {
                let Interaction::Notes(view) = interaction else {
                    unreachable!("matched above")
                };
                self.notes_input(key, view)
            }
            Interaction::Decision(_) => {
                let Interaction::Decision(open) = interaction else {
                    unreachable!("matched above")
                };
                self.decision_overlay_input(key, open, height)
            }
            Interaction::Text(prompt) => {
                // Backspace on an empty extras prompt is a no-op, as in TS:
                // the prompt is easy to clear by accident while editing.
                if matches!(prompt.action, TextAction::ActionExtras { .. })
                    && code == KeyCode::Backspace
                    && prompt.editor.text().is_empty()
                {
                    self.interaction = interaction;
                    return InputResult::Unchanged;
                }
                let result = prompt.editor.input(key);
                match result {
                    EditResult::Cancel => {
                        self.toast = None;
                        if let TextAction::Note { key } = &prompt.action {
                            self.back_to_notes(key);
                        }
                        self.closed_answer(&prompt.action);
                        InputResult::Draw
                    }
                    EditResult::Changed => {
                        self.interaction = interaction;
                        InputResult::Draw
                    }
                    EditResult::Unchanged => {
                        self.interaction = interaction;
                        InputResult::Unchanged
                    }
                    EditResult::Submit => {
                        let text = prompt.editor.text();
                        if !prompt.allow_empty && text.trim().is_empty() {
                            self.interaction = interaction;
                            return InputResult::Unchanged;
                        }
                        self.toast = None;
                        if matches!(
                            prompt.action,
                            TextAction::AnswerPrompt { .. } | TextAction::AnswerAsk { .. }
                        ) {
                            let Interaction::Text(prompt) = interaction else {
                                unreachable!("matched above")
                            };
                            return self.own_words(prompt);
                        }
                        let action = match &prompt.action {
                            TextAction::AnswerPrompt { .. } | TextAction::AnswerAsk { .. } => {
                                unreachable!("answered above")
                            }
                            TextAction::ActionArg { surface, id, seen } => {
                                return self.action_arg(surface, id, seen.clone(), text);
                            }
                            TextAction::ActionExtras {
                                surface,
                                id,
                                arg,
                                seen,
                            } => UiAction::RunAction {
                                surface: surface.clone(),
                                id: id.clone(),
                                arg: arg.clone(),
                                extras: text,
                                seen: seen.clone(),
                            },
                            TextAction::Create { placement } => UiAction::Create {
                                placement: placement.clone(),
                                input: text,
                            },
                            TextAction::RenameSection { old } => UiAction::RenameSection {
                                old: old.clone(),
                                new: text,
                            },
                            TextAction::IssueOverride { key } => UiAction::SetIssueOverride {
                                key: key.clone(),
                                issue_id: (!text.is_empty()).then_some(text),
                            },
                            TextAction::Note { key } => {
                                // The inbox stays open on what was written.
                                self.interaction = Interaction::Notes(NotesPrompt {
                                    key: key.clone(),
                                    ..NotesPrompt::default()
                                });
                                UiAction::AddNote {
                                    key: key.clone(),
                                    text,
                                }
                            }
                            TextAction::StatusNote { key, state, seen } => UiAction::SetStatus {
                                key: key.clone(),
                                state: Some(state.clone()),
                                note: Some(text),
                                verify_after_merge: clear_verification_for(state),
                                verify_in: None,
                                seen: seen.clone(),
                            },
                            TextAction::VerifyAfterMerge {
                                key,
                                state,
                                stage,
                                seen,
                            } => {
                                let verify_in = (!text.is_empty()).then_some(*stage);
                                UiAction::SetStatus {
                                    key: key.clone(),
                                    state: Some(state.clone()),
                                    note: None,
                                    verify_after_merge: Some(text),
                                    verify_in,
                                    seen: seen.clone(),
                                }
                            }
                        };
                        InputResult::Action(action)
                    }
                }
            }
            Interaction::Confirm(confirm) => {
                if confirm.action == ConfirmAction::Finished {
                    if matches!(
                        code,
                        KeyCode::Enter | KeyCode::Esc | KeyCode::Char('y' | 'q' | 'n')
                    ) || (control && code == KeyCode::Char('c'))
                    {
                        return InputResult::Draw;
                    }
                    self.interaction = interaction;
                    return InputResult::Unchanged;
                }
                if let ConfirmAction::CopyDetails { details } = &confirm.action {
                    if matches!(
                        code,
                        KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q' | 'n')
                    ) || (control && code == KeyCode::Char('c'))
                    {
                        return InputResult::Draw;
                    }
                    if code == KeyCode::Char('c') && !control {
                        return InputResult::Action(UiAction::Copy {
                            value: details.clone(),
                            label: "error details".into(),
                        });
                    }
                    self.interaction = interaction;
                    return InputResult::Unchanged;
                }
                if code == KeyCode::Char('V')
                    && !control
                    && let ConfirmAction::CleanupTargets { targets } = &confirm.action
                    && self.toggle_cleanup_review(Some(targets))
                {
                    self.interaction = interaction;
                    return InputResult::Draw;
                }
                if picker_move(key, &mut confirm.selected, confirm.lines.len()) {
                    self.interaction = interaction;
                    return InputResult::Draw;
                }
                let cancel = matches!(code, KeyCode::Esc | KeyCode::Char('q' | 'n'))
                    || (control && code == KeyCode::Char('c'))
                    || confirm
                        .cancel_key
                        .is_some_and(|ch| code == KeyCode::Char(ch));
                if cancel {
                    return InputResult::Draw;
                }
                if code == KeyCode::Enter || code == KeyCode::Char('y') {
                    if self
                        .confirm_settles_at
                        .is_some_and(|at| tokio::time::Instant::now() < at)
                    {
                        self.interaction = interaction;
                        self.toast = Some((
                            "key ignored: this prompt just appeared".into(),
                            ToastTone::Notice,
                        ));
                        return InputResult::Draw;
                    }
                    // Reopened after a refusal, and still showing what was
                    // refused: committing it again could only be refused
                    // again.
                    if self
                        .stale_hold
                        .as_ref()
                        .is_some_and(|(refused, _)| *refused == confirm.action)
                    {
                        self.interaction = interaction;
                        self.toast = Some((
                            "key ignored: still reading what changed".into(),
                            ToastTone::Notice,
                        ));
                        return InputResult::Draw;
                    }
                    self.committed_confirm = Some(confirm.action.clone());
                    return InputResult::Action(match &confirm.action {
                        ConfirmAction::Finished => return InputResult::Draw,
                        ConfirmAction::CopyDetails { details } => UiAction::Copy {
                            value: details.clone(),
                            label: "error details".into(),
                        },
                        ConfirmAction::HardRefresh => UiAction::HardRefresh,
                        ConfirmAction::DeleteSection { section, seen } => UiAction::DeleteSection {
                            section: section.clone(),
                            seen: seen.clone(),
                        },
                        ConfirmAction::StopTerminal {
                            key,
                            target,
                            session_id,
                            created_at,
                        } => UiAction::StopTerminal {
                            key: key.clone(),
                            target: *target,
                            session_id: session_id.clone(),
                            created_at: *created_at,
                        },
                        ConfirmAction::RestoreRemoved {
                            key,
                            removed_at,
                            branch,
                        } => UiAction::RestoreRemoved {
                            key: key.clone(),
                            removed_at: removed_at.clone(),
                            branch: branch.clone(),
                        },
                        // The confirmation's pin is the PR the prompt described;
                        // the host refuses if its data now names another one.
                        ConfirmAction::Github { key, ship, pin } => {
                            if *ship {
                                UiAction::GithubShip {
                                    key: key.clone(),
                                    pin: pin.clone(),
                                }
                            } else {
                                UiAction::GithubMarkReady {
                                    key: key.clone(),
                                    pin: pin.clone(),
                                }
                            }
                        }
                        ConfirmAction::KillAction { action_key, run_id } => UiAction::KillAction {
                            action_key: action_key.clone(),
                            run_id: run_id.clone(),
                        },
                        ConfirmAction::Remove {
                            key,
                            force,
                            revision,
                            seen,
                        } => UiAction::Remove {
                            key: key.clone(),
                            force: *force,
                            revision: revision.clone(),
                            seen: seen.clone(),
                        },
                        ConfirmAction::DismissFailedRemoval { key, seen } => {
                            UiAction::DismissFailedRemoval {
                                key: key.clone(),
                                seen: seen.clone(),
                            }
                        }
                        ConfirmAction::CleanupTargets { targets } => UiAction::CleanupTargets {
                            targets: targets.clone(),
                        },
                        ConfirmAction::RestackIdle { units } => UiAction::RestackIdle {
                            units: units.clone(),
                        },
                    });
                }
                self.interaction = interaction;
                InputResult::Unchanged
            }
            Interaction::Picker(picker) => {
                let mut code = code;
                if let Some(filter) = picker.filter.as_mut() {
                    let lost = std::mem::take(&mut self.picker_choice_lost);
                    match filter.search.input(key) {
                        SearchKey::Move(step) => {
                            let matches = picker_matches(picker);
                            let at = matches
                                .iter()
                                .position(|&index| index == picker.selected)
                                .unwrap_or(0);
                            if let Some(&next) = matches.get(step.apply(at, matches.len())) {
                                picker.selected = next;
                            }
                            self.interaction = interaction;
                            self.palette_moved();
                            return InputResult::Draw;
                        }
                        SearchKey::Edited => {
                            cursor_to_first_match(picker);
                            self.interaction = interaction;
                            self.palette_moved();
                            return InputResult::Draw;
                        }
                        SearchKey::Cleared => {
                            picker.filter = None;
                            self.interaction = interaction;
                            return InputResult::Draw;
                        }
                        SearchKey::Close => {
                            self.palette_closed();
                            return InputResult::Draw;
                        }
                        SearchKey::Unchanged => {
                            self.interaction = interaction;
                            return InputResult::Unchanged;
                        }
                        SearchKey::Submit if lost => {
                            self.interaction = interaction;
                            self.toast = Some((
                                "key ignored: the highlighted choice changed".into(),
                                ToastTone::Notice,
                            ));
                            return InputResult::Draw;
                        }
                        SearchKey::Submit => {
                            if !picker_matches(picker).contains(&picker.selected) {
                                self.interaction = interaction;
                                return InputResult::Unchanged;
                            }
                            // The highlighted match is chosen as Enter
                            // chooses it below.
                            code = KeyCode::Enter;
                        }
                    }
                } else if list_keys::starts_search(key) {
                    self.picker_choice_lost = false;
                    picker.filter = Some(super::PickerFilter::started());
                    self.interaction = interaction;
                    return InputResult::Draw;
                } else if std::mem::take(&mut self.picker_choice_lost) {
                    let mut probe = picker.selected;
                    let cancel = matches!(code, KeyCode::Esc | KeyCode::Char('q'))
                        || (control && code == KeyCode::Char('c'));
                    // A palette letter acts even where it is also a move.
                    let chord = matches!(picker.action, PickerAction::Actions { .. })
                        && picker
                            .options
                            .iter()
                            .any(|option| option.chord.is_some_and(|ch| code == KeyCode::Char(ch)));
                    if !cancel && (chord || !picker_move(key, &mut probe, picker.options.len())) {
                        self.interaction = interaction;
                        self.toast = Some((
                            "key ignored: the highlighted choice changed".into(),
                            ToastTone::Notice,
                        ));
                        return InputResult::Draw;
                    }
                }
                // Tab moves a session palette's ops to the next harness.
                if code == KeyCode::Tab
                    && !control
                    && let PickerAction::Actions {
                        sessions: Some(ops),
                        ..
                    } = &picker.action
                {
                    let ops = (**ops).clone();
                    let (result, keep_open) =
                        self.session_op(&ops, crate::menus::sessions::OP_HARNESS, None);
                    if keep_open {
                        self.interaction = interaction;
                    }
                    return result;
                }
                let quick_pick = match code {
                    KeyCode::Char(digit @ '1'..='9') if !control => {
                        let wanted = digit as usize - '1' as usize;
                        digit_rows(picker).get(wanted).copied()
                    }
                    _ => None,
                };
                // A palette's letters win over the movement keys: `g` is its
                // continue row, not the top of the list.
                let action_chord = matches!(picker.action, PickerAction::Actions { .. })
                    && picker
                        .options
                        .iter()
                        .any(|option| option.chord.is_some_and(|ch| code == KeyCode::Char(ch)));
                if quick_pick.is_none()
                    && !action_chord
                    && picker_move(key, &mut picker.selected, picker.options.len())
                {
                    self.interaction = interaction;
                    self.palette_moved();
                    return InputResult::Draw;
                }
                if code == KeyCode::Esc
                    || code == KeyCode::Char('q')
                    || (control && code == KeyCode::Char('c'))
                {
                    self.palette_closed();
                    return InputResult::Draw;
                }
                let direct = match code {
                    KeyCode::Char(ch) => picker
                        .options
                        .iter()
                        .position(|option| option.chord == Some(ch)),
                    _ => None,
                };
                if matches!(picker.action, PickerAction::Status { .. })
                    && code == KeyCode::Char('m')
                {
                    let Some(option) = picker.options.get(picker.selected).cloned() else {
                        self.interaction = interaction;
                        return InputResult::Unchanged;
                    };
                    let PickerAction::Status { key, seen } = &picker.action else {
                        unreachable!()
                    };
                    let Some(state) = option.value.clone() else {
                        self.interaction = interaction;
                        return InputResult::Unchanged;
                    };
                    // The note starts empty, as in TS: a new assertion
                    // carries a fresh note.
                    let (action, prompt, initial) = if let Some(steps) = option.verify_after_merge {
                        let stage = wt_core::VerifyStage::or_default(option.verify_in);
                        (
                            TextAction::VerifyAfterMerge {
                                key: key.clone(),
                                state,
                                stage,
                                seen: seen.clone(),
                            },
                            verify_prompt(stage),
                            steps,
                        )
                    } else {
                        (
                            TextAction::StatusNote {
                                key: key.clone(),
                                state,
                                seen: seen.clone(),
                            },
                            "status note: ".into(),
                            String::new(),
                        )
                    };
                    self.interaction = Interaction::Text(TextPrompt {
                        editor: prompt_editor(&action, &initial),
                        action,
                        prompt,
                        allow_empty: true,
                    });
                    return InputResult::Draw;
                }
                let opener = match &picker.action {
                    PickerAction::Host { .. } => KeyCode::Enter,
                    PickerAction::Actions {
                        surface: crate::ActionSurface::Row { .. },
                        sessions: Some(_),
                    } => KeyCode::Char(';'),
                    PickerAction::Actions {
                        surface: crate::ActionSurface::Row { .. },
                        sessions: None,
                    } => KeyCode::Char('a'),
                    PickerAction::Actions {
                        surface: crate::ActionSurface::Manager { .. },
                        ..
                    } => KeyCode::Char('M'),
                    PickerAction::Actions {
                        surface: crate::ActionSurface::Slot { target },
                        ..
                    } => KeyCode::Char(if *target == crate::SessionTarget::Dotfiles {
                        '>'
                    } else {
                        '<'
                    }),
                    PickerAction::Harness { .. } => KeyCode::F(12),
                    PickerAction::ActionArg { .. } => KeyCode::Enter,
                    PickerAction::Status { .. } => KeyCode::Char('u'),
                    PickerAction::Base { .. } => KeyCode::Char('b'),
                    PickerAction::Section { .. } => KeyCode::Char('v'),
                    PickerAction::SetAside { .. } => KeyCode::Char('w'),
                    PickerAction::Routines { .. } => KeyCode::Char('r'),
                    PickerAction::IdleSessions => KeyCode::Char('C'),
                    PickerAction::RestackIdle => KeyCode::Char('S'),
                };
                let pick = if matches!(picker.action, PickerAction::Actions { .. }) {
                    direct.or(quick_pick)
                } else {
                    quick_pick.or(direct)
                };
                // `C C` means this section. With no section under the cursor
                // the board is all that is offered, and widening to it takes
                // its own letter.
                if matches!(
                    picker.action,
                    PickerAction::IdleSessions | PickerAction::RestackIdle
                ) && pick.is_none()
                    && code == opener
                    && picker.options.len() == 1
                    && picker.options[0].value.as_deref()
                        == Some(crate::IdleScope::Board.value().as_str())
                {
                    let what = if matches!(picker.action, PickerAction::RestackIdle) {
                        "restacks idle stacks"
                    } else {
                        "closes idle sessions"
                    };
                    self.interaction = interaction;
                    self.toast = Some((
                        format!("no section here; a {what} on the whole board"),
                        ToastTone::Notice,
                    ));
                    return InputResult::Draw;
                }
                // Enter or the opener re-press confirms; Space never does.
                let chosen = pick.or_else(|| {
                    (code == KeyCode::Enter || code == opener).then_some(picker.selected)
                });
                let Some(option) = chosen.and_then(|index| picker.options.get(index)).cloned()
                else {
                    self.interaction = interaction;
                    return InputResult::Unchanged;
                };
                // Closed by a digit, the picker may uncover a decision that
                // digits answer.
                if super::decision::is_digit(key) {
                    self.decisions.digit_acted();
                }
                match &picker.action {
                    PickerAction::Harness { key } => {
                        if self.removal_active_for(key) {
                            return self.notify(super::input::REMOVAL_IN_PROGRESS);
                        }
                        match option.value.as_deref().and_then(parse_harness) {
                            Some(harness) => InputResult::Action(UiAction::EnterHarness {
                                key: key.clone(),
                                harness,
                            }),
                            None => InputResult::Draw,
                        }
                    }
                    PickerAction::Host { action } => InputResult::Action(UiAction::OnHost {
                        host: option.value,
                        action: action.clone(),
                    }),
                    PickerAction::IdleSessions => {
                        match option
                            .value
                            .as_deref()
                            .and_then(crate::IdleScope::from_value)
                        {
                            // Closing is not confirmed: the picked scope's idle
                            // sessions close now, and a scope with none says why.
                            Some(scope) => match crate::menus::idle::plan(&self.board, &scope) {
                                Ok(sessions) => {
                                    InputResult::Action(UiAction::CloseIdleSessions { sessions })
                                }
                                Err(_) => InputResult::Action(UiAction::PrepareCloseIdleSessions {
                                    scope,
                                }),
                            },
                            None => InputResult::Draw,
                        }
                    }
                    PickerAction::RestackIdle => {
                        match option
                            .value
                            .as_deref()
                            .and_then(crate::IdleScope::from_value)
                        {
                            Some(scope) => {
                                InputResult::Action(UiAction::PrepareRestackIdleConfirm { scope })
                            }
                            None => InputResult::Draw,
                        }
                    }
                    PickerAction::ActionArg { surface, id, seen } => {
                        if let Some(value) = option.value {
                            self.action_arg(surface, id, seen.clone(), value)
                        } else {
                            self.interaction = Interaction::Text(TextPrompt {
                                action: TextAction::ActionArg {
                                    surface: surface.clone(),
                                    id: id.clone(),
                                    seen: seen.clone(),
                                },
                                prompt: picker.title.clone(),
                                editor: LineEditor::new(""),
                                allow_empty: false,
                            });
                            InputResult::Draw
                        }
                    }
                    PickerAction::Actions { surface, sessions } => {
                        use crate::menus::sessions::{OP_UNAVAILABLE, OTHER_SESSION};
                        if let Some(value) = option.value.as_deref().filter(|value| {
                            value.starts_with("op:") || value.starts_with(OTHER_SESSION)
                        }) {
                            let Some(ops) = sessions.as_deref().cloned() else {
                                // Listed with why; the warm read brings them.
                                if value == OP_UNAVAILABLE {
                                    self.reread.domain(wt_core::Domain::Sessions, None);
                                    let why = option
                                        .detail
                                        .as_deref()
                                        .map(|detail| detail.trim_matches(['(', ')']))
                                        .unwrap_or("not available");
                                    self.toast =
                                        Some((format!("sessions: {why}"), ToastTone::Notice));
                                }
                                self.interaction = interaction;
                                return InputResult::Draw;
                            };
                            let cursor = picker
                                .options
                                .get(picker.selected)
                                .and_then(|option| option.value.clone());
                            let (result, keep_open) =
                                self.session_op(&ops, value, cursor.as_deref());
                            if keep_open {
                                self.interaction = interaction;
                            }
                            return result;
                        }
                        let pick = self.pick_action(surface, option.value.as_deref());
                        if pick.keep_open {
                            self.interaction = interaction;
                            self.mark_palette_wait();
                        }
                        pick.result
                    }
                    PickerAction::Routines { seen } => {
                        let choice = option.value.as_deref().unwrap_or_default();
                        match crate::RoutineChange::parse_choice(choice) {
                            Some((change, id)) => InputResult::Action(UiAction::SetRoutine {
                                id: id.to_owned(),
                                change,
                                seen: seen.get(id).cloned().map(crate::Seen),
                            }),
                            None => InputResult::Draw,
                        }
                    }
                    PickerAction::Section { key, seen } => {
                        self.last_section_target = Some(option.value.clone());
                        if let Some(result) = self.defer_creation_move(key, &option.value) {
                            return result;
                        }
                        InputResult::Action(UiAction::MoveSection {
                            key: key.clone(),
                            section: option.value,
                            seen: seen.clone(),
                        })
                    }
                    PickerAction::SetAside { keys } => {
                        match crate::menus::set_aside_choice(option.value.as_deref()) {
                            Some(aside) => InputResult::Action(UiAction::SetLater {
                                keys: keys.clone(),
                                aside: Some(aside),
                            }),
                            None => InputResult::Draw,
                        }
                    }
                    PickerAction::Base { key, seen } => InputResult::Action(UiAction::SetBase {
                        key: key.clone(),
                        base: option.value,
                        seen: seen.clone(),
                    }),
                    PickerAction::Status { key, seen } => {
                        if let Some(steps) = option.verify_after_merge {
                            let stage = wt_core::VerifyStage::or_default(option.verify_in);
                            let action = TextAction::VerifyAfterMerge {
                                key: key.clone(),
                                state: option.value.unwrap_or_else(|| "ready".into()),
                                stage,
                                seen: seen.clone(),
                            };
                            self.interaction = Interaction::Text(TextPrompt {
                                editor: prompt_editor(&action, &steps),
                                action,
                                prompt: verify_prompt(stage),
                                allow_empty: true,
                            });
                            InputResult::Draw
                        } else {
                            let state = option.value;
                            let verify_after_merge = match state.as_deref() {
                                None | Some("verified" | "dropped") => Some(String::new()),
                                _ => None,
                            };
                            InputResult::Action(UiAction::SetStatus {
                                key: key.clone(),
                                state,
                                note: None,
                                verify_after_merge,
                                verify_in: None,
                                seen: seen.clone(),
                            })
                        }
                    }
                }
            }
        }
    }
}

impl Model {
    /// A session op chosen on a session palette (`;`, a slot palette, `M`):
    /// the commit the palette prepared for it, sent unchanged so it carries
    /// what the palette showed. `cursor` is the highlighted option's value:
    /// close and kill act on a highlighted other session, else on the slot.
    /// Returns the result and whether the palette stays open. No op asks for
    /// confirmation, kill included: the conversation stays and can be resumed.
    pub(super) fn session_op(
        &mut self,
        ops: &crate::actions::SessionOps,
        value: &str,
        cursor: Option<&str>,
    ) -> (InputResult, bool) {
        use crate::menus::sessions::{
            OP_ATTACH, OP_BACK, OP_CLOSE, OP_FRESH, OP_HARNESS, OP_KILL, OP_PERMISSIONS,
            other_session,
        };
        if value == OP_HARNESS {
            // The palette stays: the switch is projected onto the board and
            // the palette rebuilds on that harness.
            return match ops.next {
                Some(harness) => (
                    InputResult::Action(UiAction::SetSessionHarness {
                        key: ops.key.clone(),
                        target: ops.target,
                        harness,
                    }),
                    true,
                ),
                None => (self.notify("only one agent harness is visible"), true),
            };
        }
        if ops
            .key
            .as_deref()
            .is_some_and(|key| self.removal_active_for(key))
        {
            return (self.notify(super::input::REMOVAL_IN_PROGRESS), false);
        }
        let slot = || ops.own.clone().unwrap_or_else(|| ops.start.clone());
        let action = match value {
            OP_ATTACH => UiAction::SelectSession { selection: slot() },
            OP_FRESH => UiAction::FreshSession { selection: slot() },
            OP_BACK => UiAction::BackSession { selection: slot() },
            OP_PERMISSIONS => UiAction::SetFullPermissions {
                selection: slot(),
                on: !ops.full_permissions,
            },
            OP_CLOSE | OP_KILL => {
                let Some(selection) = cursor
                    .and_then(|cursor| other_session(ops, cursor))
                    .or(ops.own.as_ref())
                    .cloned()
                else {
                    return (self.notify("session isn't live, nothing to close"), true);
                };
                if value == OP_CLOSE {
                    UiAction::StopSession { selection }
                } else {
                    UiAction::KillSession { selection }
                }
            }
            value => match other_session(ops, value) {
                Some(selection) => UiAction::SelectSession {
                    selection: selection.clone(),
                },
                None => return (InputResult::Unchanged, true),
            },
        };
        (InputResult::Action(action), false)
    }
}

pub(super) fn parse_harness(value: &str) -> Option<wt_core::HarnessId> {
    wt_core::HarnessId::ALL
        .into_iter()
        .find(|harness| harness.as_str() == value)
}

pub(super) fn clear_verification_for(state: &str) -> Option<String> {
    matches!(state, "verified" | "dropped").then(String::new)
}

/// Shared overlay scroll keymap: j/k, arrows,
/// Ctrl+J/K/E/Y step three lines; PgUp/PgDn and Ctrl+U/D move half a page;
/// g/G and Home/End jump to the edges.
pub(crate) fn overlay_scroll(
    key: KeyEvent,
    scroll: &mut usize,
    maximum: usize,
    height: usize,
) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let half = (height / 2).max(1);
    let next = match key.code {
        KeyCode::Down | KeyCode::Char('j') => scroll.saturating_add(3),
        KeyCode::Char('e') if control => scroll.saturating_add(3),
        KeyCode::Up | KeyCode::Char('k') => scroll.saturating_sub(3),
        KeyCode::Char('y') if control => scroll.saturating_sub(3),
        KeyCode::PageDown => scroll.saturating_add(half),
        KeyCode::Char('d') if control => scroll.saturating_add(half),
        KeyCode::PageUp => scroll.saturating_sub(half),
        KeyCode::Char('u') if control => scroll.saturating_sub(half),
        KeyCode::Home => 0,
        KeyCode::Char('g') if !control => 0,
        KeyCode::End => maximum,
        KeyCode::Char('G') if !control => maximum,
        _ => return false,
    };
    *scroll = next.min(maximum);
    true
}

/// The standard move keys over a list of `count`; whether the key moved.
pub(super) fn picker_move(key: KeyEvent, selected: &mut usize, count: usize) -> bool {
    let Some(step) = list_keys::step(key) else {
        return false;
    };
    *selected = step.apply(*selected, count);
    true
}

/// The options a picker's search leaves, in order; every option when it
/// has no search.
pub(crate) fn picker_matches(picker: &PickerPrompt) -> Vec<usize> {
    let search = picker.filter.as_ref().map(|filter| &filter.search);
    (0..picker.options.len())
        .filter(|&index| search.is_none_or(|search| search.matches(&picker.options[index].label)))
        .collect()
}

/// Put the cursor on the first option the search leaves, when any does.
pub(super) fn cursor_to_first_match(picker: &mut PickerPrompt) {
    if let Some(&first) = picker_matches(picker).first() {
        picker.selected = first;
    }
}

/// Picker rows that digits select, in order. Digits count real entries only
/// (TS list-picker): session rows and saved argument values; palettes are
/// picked by their letters.
pub(crate) fn digit_rows(picker: &PickerPrompt) -> Vec<usize> {
    (0..picker.options.len())
        .filter(|&index| match &picker.action {
            PickerAction::Actions { .. } => false,
            PickerAction::ActionArg { .. } => picker.options[index].value.is_some(),
            // A row with its own letter keeps the letter, as in TS.
            _ => picker.options[index].chord.is_none(),
        })
        .take(9)
        .collect()
}

fn verify_prompt(stage: wt_core::VerifyStage) -> String {
    format!("verify in {}: ", stage.as_str())
}

impl Model {
    /// `V` in the cleanup menu: show every kept row with its reasons in
    /// full, or collapse them again. Only the review this menu was opened
    /// with; `false` when there is none or nothing more to show.
    fn toggle_cleanup_review(&mut self, targets: Option<&[crate::CleanupTarget]>) -> bool {
        let Some(review) = self
            .cleanup_review
            .as_mut()
            .filter(|review| review.belongs_to(targets) && review.expandable())
        else {
            return false;
        };
        review.expanded = !review.expanded;
        true
    }

    /// The cleanup menu's decisions while it is open.
    pub(crate) fn cleanup_preview(&self) -> Option<CleanupPreview<'_>> {
        match &self.interaction {
            Interaction::Confirm(ConfirmPrompt {
                action: ConfirmAction::CleanupTargets { targets },
                ..
            }) => Some(CleanupPreview::new(
                targets.iter().map(|target| target.key.as_str()),
            )),
            Interaction::Log { title, .. } if title == cleanup::LOG_TITLE => {
                Some(CleanupPreview::new([]))
            }
            _ => None,
        }
    }
}
