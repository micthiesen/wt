//! The automations overlay's `r`: run, pause or resume a routine.

use wt_core::routine::RoutineState;

use super::LocalMenu;
use crate::{Board, PickerAction, PickerOption, RoutineChange, UiModal};

pub(super) fn menu(board: &Board) -> LocalMenu {
    let routines: Vec<_> = board
        .automations_view
        .routines
        .iter()
        .filter(|routine| routine.state != RoutineState::NotLoaded)
        .collect();
    if routines.is_empty() {
        return LocalMenu::Notice("no routine is loaded".into());
    }
    let mut options = Vec::new();
    for routine in &routines {
        let mut offer = |change: RoutineChange, label: String| {
            options.push(PickerOption {
                value: Some(format!("{}:{}", change.as_str(), routine.id)),
                label,
                detail: Some(routine.state.text().to_owned()),
                chord: None,
                note: None,
                verify_after_merge: None,
                verify_in: None,
                group: None,
            });
        };
        let held = routine.seen.paused || routine.seen.stopped;
        if held {
            offer(RoutineChange::Resume, format!("Resume {}", routine.id));
        }
        if routine.seen.open.is_none() {
            offer(RoutineChange::Run, format!("Run {} now", routine.id));
        }
        if !held {
            offer(RoutineChange::Pause, format!("Pause {}", routine.id));
        }
    }
    LocalMenu::modal(UiModal::Picker {
        action: PickerAction::Routines {
            seen: routines
                .iter()
                .map(|routine| (routine.id.clone(), routine.seen.clone()))
                .collect(),
        },
        title: "Routines".into(),
        options,
        selected: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RoutineSeen, RoutineView};

    #[test]
    fn a_routine_offers_only_what_its_state_allows() {
        assert!(matches!(menu(&Board::default()), LocalMenu::Notice(_)));
        let routine = |id: &str, seen| RoutineView {
            id: id.into(),
            seen,
            ..RoutineView::default()
        };
        let mut board = Board::default();
        board.automations_view.routines = vec![
            routine("a", RoutineSeen::default()),
            routine(
                "b",
                RoutineSeen {
                    stopped: true,
                    ..RoutineSeen::default()
                },
            ),
            routine(
                "c",
                RoutineSeen {
                    open: Some("c-dec23".into()),
                    ..RoutineSeen::default()
                },
            ),
        ];
        let LocalMenu::Modal { modal, .. } = menu(&board) else {
            panic!("a picker opens");
        };
        let UiModal::Picker { options, .. } = *modal else {
            panic!("a picker opens");
        };
        let values: Vec<_> = options
            .iter()
            .filter_map(|option| option.value.as_deref())
            .collect();
        assert_eq!(values, ["run:a", "pause:a", "resume:b", "run:b", "pause:c"]);
        assert_eq!(
            RoutineChange::parse_choice("resume:b"),
            Some((RoutineChange::Resume, "b"))
        );
    }
}
