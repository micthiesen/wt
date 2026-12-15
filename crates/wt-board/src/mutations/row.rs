//! Facts about a row (status, title, base, issue, automations pause) and the
//! board-wide settings shown the same way: the automations pause and the
//! primary harness.
use wt_core::Domain;
use wt_runtime::Target;

use super::{Family, target_row, target_row_mut};
use crate::Board;

#[derive(Clone, Debug, PartialEq)]
pub enum RowChange {
    Status {
        state: wt_core::WorkState,
    },
    Title {
        title: String,
    },
    Base {
        base: Option<String>,
    },
    Issue {
        issue_id: Option<String>,
    },
    /// A note left for the row's agent, as the board draws it.
    NoteAdded {
        text: String,
    },
    /// A waiting note deleted, by its id.
    NoteRemoved {
        id: String,
    },
    /// Pauses one row's automations, or the board's when the target names
    /// no row.
    Automations {
        paused: bool,
    },
    /// The controller chooses the next harness; the reply names it.
    Primary {
        harness: Option<String>,
    },
    /// The harness a row or slot uses from now on (`; Tab`), keyed like
    /// `Board::session_harness`.
    SessionHarness {
        menu_key: String,
        harness: wt_core::HarnessId,
    },
    /// Whether a row's or slot's sessions start without permission prompts
    /// (`; p`), keyed like `Board::session_full_permissions`.
    FullPermissions {
        menu_key: String,
        on: bool,
    },
}

impl Family for RowChange {
    fn field(&self) -> String {
        match self {
            Self::Status { .. } => "status",
            Self::Title { .. } => "title",
            Self::Base { .. } => "base",
            Self::Issue { .. } => "issue",
            // Each note is a claim of its own: two written in a row both show.
            Self::NoteAdded { text } => return format!("note:{text}"),
            Self::NoteRemoved { id } => return format!("note-removed:{id}"),
            Self::Automations { .. } => "automations",
            Self::Primary { .. } => "primary",
            Self::SessionHarness { .. } => "session-harness",
            Self::FullPermissions { .. } => "full-permissions",
        }
        .into()
    }

    fn label(&self) -> String {
        match self {
            Self::Status { state } => format!("setting {}", state.as_str()),
            Self::Title { .. } => "retitling".into(),
            Self::Base { .. } => "setting base".into(),
            Self::Issue { .. } => "setting issue".into(),
            Self::NoteAdded { .. } => "saving note".into(),
            Self::NoteRemoved { .. } => "deleting note".into(),
            Self::Automations { paused: true } => "pausing automations".into(),
            Self::Automations { paused: false } => "resuming automations".into(),
            Self::Primary { .. } => "switching harness".into(),
            Self::SessionHarness { .. } => "switching harness".into(),
            Self::FullPermissions { on: true, .. } => "turning on full permissions".into(),
            Self::FullPermissions { on: false, .. } => "turning off full permissions".into(),
        }
    }

    fn domains(&self) -> &'static [Domain] {
        match self {
            Self::Primary { .. } | Self::SessionHarness { .. } | Self::FullPermissions { .. } => {
                &[Domain::Sessions]
            }
            _ => &[Domain::Metadata],
        }
    }

    fn apply(&self, target: &Target, board: &mut Board) {
        match self {
            Self::Automations { paused } if target.key.is_none() => {
                board.automations_pause = wt_core::GlobalPause::toggled(*paused);
                board.automations_paused = *paused;
                board.automations_paused_until = None;
                for row in &mut board.rows {
                    let held = *paused || row.automations_paused;
                    row.watches.iter_mut().for_each(|watch| watch.held = held);
                }
            }
            Self::Primary { harness } => {
                if let Some(harness) = harness {
                    board.display.primary_harness = harness.clone();
                }
            }
            Self::SessionHarness { menu_key, harness } => {
                board.session_harness.insert(menu_key.clone(), *harness);
            }
            Self::FullPermissions { menu_key, on } => {
                if *on {
                    board.session_full_permissions.insert(menu_key.clone());
                } else {
                    board.session_full_permissions.remove(menu_key);
                }
            }
            _ => {
                let paused_everywhere = board.automations_paused;
                let except = board.automations_pause.except.clone();
                let Some(row) = target_row_mut(board, target) else {
                    return;
                };
                let paused_everywhere = paused_everywhere && !except.contains(&row.slug);
                match self {
                    Self::Status { state } => {
                        let work = row.work.get_or_insert_with(Default::default);
                        match &mut work.record {
                            Some(record) => record.state = *state,
                            None => work.record = Some(wt_core::WorkStatusRecord::new(*state, "")),
                        }
                        work.effective_state = Some(*state);
                        work.derived = false;
                    }
                    Self::Title { title } => {
                        row.title = title.clone();
                        row.title_source = crate::TitleSource::User;
                    }
                    Self::Base { base } => row.base_branch = base.clone(),
                    Self::Issue { issue_id } => row.issue_id = issue_id.clone(),
                    Self::NoteAdded { text } => {
                        if !row.notes.iter().any(|note| &note.text == text) {
                            row.notes.push(crate::NoteView {
                                id: String::new(),
                                text: text.clone(),
                                at_ms: 0,
                            });
                        }
                    }
                    Self::NoteRemoved { id } => row.notes.retain(|note| &note.id != id),
                    Self::Automations { paused } => {
                        row.automations_paused = *paused;
                        let held = *paused || paused_everywhere;
                        row.watches.iter_mut().for_each(|watch| watch.held = held);
                    }
                    Self::Primary { .. }
                    | Self::SessionHarness { .. }
                    | Self::FullPermissions { .. } => {}
                }
            }
        }
    }

    fn observed(&self, target: &Target, board: &Board) -> bool {
        let row = target_row(board, target);
        match self {
            Self::Status { state } => row.is_none_or(|row| {
                row.work
                    .as_ref()
                    .and_then(|work| work.record.as_ref())
                    .is_some_and(|record| record.state == *state)
            }),
            Self::Title { title } => row.is_none_or(|row| &row.title == title),
            // The host records a cleared base as the trunk, and both mean
            // no parent: compared as written, a cleared base never showed.
            Self::Base { base } => row.is_none_or(|row| {
                let trunk = board.display.trunk.as_str();
                wt_core::recorded_fork_base(row.base_branch.as_deref(), trunk)
                    == wt_core::recorded_fork_base(base.as_deref(), trunk)
            }),
            Self::Issue { issue_id } => row.is_none_or(|row| &row.issue_id == issue_id),
            Self::NoteAdded { text } => {
                row.is_none_or(|row| row.notes.iter().any(|note| &note.text == text))
            }
            Self::NoteRemoved { id } => {
                row.is_none_or(|row| row.notes.iter().all(|note| &note.id != id))
            }
            Self::Automations { paused } => match target.key {
                Some(_) => row.is_none_or(|row| row.automations_paused == *paused),
                None => board.automations_pause == wt_core::GlobalPause::toggled(*paused),
            },
            Self::Primary { harness } => harness
                .as_deref()
                .is_none_or(|h| h.eq_ignore_ascii_case(&board.display.primary_harness)),
            Self::SessionHarness { menu_key, harness } => {
                board.session_harness.get(menu_key) == Some(harness)
            }
            Self::FullPermissions { menu_key, on } => {
                board.session_full_permissions.contains(menu_key) == *on
            }
        }
    }
}
