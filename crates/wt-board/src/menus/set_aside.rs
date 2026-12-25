//! `w` on the board: how long to set rows aside for. Each choice names the
//! day the row is back, counted from the board's today, and its value is
//! that day: a menu left open over midnight stores the day it showed.

use wt_core::SetAside;

use super::LocalMenu;
use crate::{Board, PickerAction, PickerOption, UiModal};

pub(super) fn menu(board: &Board, keys: &[String]) -> LocalMenu {
    let landed = |index: usize| {
        board
            .sections
            .iter()
            .any(|section| section.owed_block() && section.rows.contains(&index))
    };
    let rows: Vec<&crate::BoardRow> = keys
        .iter()
        .filter_map(|key| board.rows.iter().position(|row| row.key == *key))
        .filter(|&index| !landed(index))
        .map(|index| &board.rows[index])
        .filter(|row| row.later.is_none() && row.removal.is_none())
        .collect();
    let what = match rows.as_slice() {
        [] => return LocalMenu::Notice("nothing here can be set aside".into()),
        [row] => row.name(),
        rows => format!("{} worktrees", rows.len()),
    };
    let mut options = vec![option('w', "until I bring it back".into(), SetAside::Open)];
    if let Some(today) = board.today {
        options.extend((1..=9u8).map(|days| {
            option(
                char::from(b'0' + days),
                match days {
                    1 => "tomorrow".into(),
                    days => format!("{days} days"),
                },
                SetAside::Until(today.plus_days(days.into())),
            )
        }));
        options.push(option(
            't',
            "two weeks".into(),
            SetAside::Until(today.plus_days(14)),
        ));
        options.push(option(
            'm',
            "a month".into(),
            SetAside::Until(today.next_month()),
        ));
    }
    LocalMenu::modal(UiModal::Picker {
        action: PickerAction::SetAside {
            keys: rows.iter().map(|row| row.key.clone()).collect(),
        },
        title: format!("Set {what} aside"),
        options,
        selected: 0,
    })
}

fn option(chord: char, label: String, aside: SetAside) -> PickerOption {
    PickerOption {
        value: aside.until().map(|day| day.to_string()),
        label,
        chord: Some(chord),
        note: None,
        verify_after_merge: None,
        verify_in: None,
        detail: aside.until().map(wt_core::Day::label),
        group: None,
    }
}

/// What a choice of the menu stands for; `None` for a value it never offers.
pub fn chosen(value: Option<&str>) -> Option<SetAside> {
    match value {
        None => Some(SetAside::Open),
        Some(day) => day.parse().ok().map(SetAside::Until),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoardRow, BoardSection, RemovalView};

    fn board() -> Board {
        Board {
            rows: ["one", "two", "away", "going", "done"]
                .map(|key| BoardRow {
                    key: key.into(),
                    slug: key.into(),
                    later: (key == "away").then_some(SetAside::Open),
                    removal: (key == "going").then(RemovalView::default),
                    ..Default::default()
                })
                .into(),
            sections: vec![BoardSection {
                key: crate::LANDED_SECTION.into(),
                title: "Landed".into(),
                folded: false,
                rows: vec![4],
            }],
            today: "2026-12-25".parse().ok(),
            ..Default::default()
        }
    }

    #[test]
    fn every_choice_is_one_key_and_says_the_day_the_row_is_back() {
        let LocalMenu::Modal { modal, .. } = menu(&board(), &["one".to_owned()]) else {
            panic!()
        };
        let UiModal::Picker {
            options, selected, ..
        } = *modal
        else {
            panic!()
        };
        let shown: Vec<(char, &str, Option<&str>)> = options
            .iter()
            .map(|option| {
                (
                    option.chord.unwrap(),
                    option.label.as_str(),
                    option.detail.as_deref(),
                )
            })
            .collect();
        assert_eq!(shown[selected], ('w', "until I bring it back", None));
        assert_eq!(shown[1], ('1', "tomorrow", Some("Sat Dec 26")));
        assert_eq!(shown[3], ('3', "3 days", Some("Mon Dec 28")));
        assert_eq!(shown[10], ('t', "two weeks", Some("Fri Jan 8")));
        assert_eq!(shown[11], ('m', "a month", Some("Mon Jan 25")));
        assert_eq!(
            chosen(options[3].value.as_deref()),
            Some(SetAside::Until("2026-12-28".parse().unwrap()))
        );
        assert_eq!(chosen(options[0].value.as_deref()), Some(SetAside::Open));
    }

    /// The menu is rebuilt while it is open: a row that landed, was set
    /// aside or is being removed meanwhile leaves it.
    #[test]
    fn only_rows_still_on_the_board_are_set_aside() {
        let all = ["one", "two", "away", "going", "done", "gone"].map(str::to_owned);
        let LocalMenu::Modal { modal, .. } = menu(&board(), &all) else {
            panic!()
        };
        let UiModal::Picker { action, title, .. } = *modal else {
            panic!()
        };
        assert_eq!(title, "Set 2 worktrees aside");
        assert_eq!(
            action,
            PickerAction::SetAside {
                keys: vec!["one".into(), "two".into()]
            }
        );
        assert!(matches!(menu(&board(), &all[2..]), LocalMenu::Notice(_)));
    }
}
