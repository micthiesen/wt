//! `l`: the move-to-section picker. One list: the Inbox, the sections on
//! screen in board order, then sections used recently that no row is drawn
//! in. Typing filters it, and a name it does not list becomes a new section
//! (the terminal offers that row). Built from the board alone.

use super::LocalMenu;
use crate::{Board, PickerAction, PickerOption, Seen, UiModal};

/// The group label of the sections on screen.
pub const ON_BOARD: &str = "on the board";
/// The group label of sections remembered but not on screen.
pub const RECENT: &str = "recent";

pub(super) fn menu(board: &Board, key: &str) -> LocalMenu {
    let Some(index) = board.rows.iter().position(|row| row.key == key) else {
        return LocalMenu::Notice("worktree is no longer on the board".into());
    };
    let row = &board.rows[index];
    if row.removal.is_some() {
        return LocalMenu::Notice(format!("{} is being removed", row.name()));
    }
    // A landed row is drawn in the Landed block; filing it would change
    // nothing on screen.
    if let Some(block) = board
        .sections
        .iter()
        .find(|section| section.owed_block() && section.rows.contains(&index))
    {
        return LocalMenu::Notice(crate::owed_block_refusal(&block.title));
    }
    let current = current_section(board, index);
    let here = |name: Option<&str>| name == current.as_deref();
    let inbox_rows = board
        .sections
        .iter()
        .find(|section| section.key == crate::board::INBOX_SECTION)
        .map_or(0, |section| section.rows.len());
    let mut options = vec![option(
        None,
        "Inbox".into(),
        None,
        detail(here(None), inbox_rows),
    )];
    let on_board: Vec<&crate::BoardSection> = board
        .sections
        .iter()
        .filter(|section| !section.key.starts_with('\0') && section.drawn())
        .collect();
    options.extend(on_board.iter().map(|section| {
        option(
            Some(section.key.clone()),
            section.title.clone(),
            Some(ON_BOARD),
            detail(here(Some(&section.key)), section.rows.len()),
        )
    }));
    options.extend(
        board
            .recent_sections
            .iter()
            .filter(|recent| !on_board.iter().any(|section| section.key == recent.name))
            .map(|recent| {
                option(
                    Some(recent.name.clone()),
                    wt_core::sanitize_terminal_text(&recent.name),
                    Some(RECENT),
                    Some(if here(Some(&recent.name)) {
                        "here".into()
                    } else {
                        recent.used.clone()
                    }),
                )
            }),
    );
    let selected = options
        .iter()
        .position(|choice| !here(choice.value.as_deref()))
        .unwrap_or(0);
    LocalMenu::modal(UiModal::Picker {
        action: PickerAction::Section {
            key: key.to_owned(),
            seen: Some(Seen(current)),
        },
        title: format!("Move {} to section", row.name()),
        options,
        selected,
    })
}

/// The row's own section says so; another says how many rows it draws.
fn detail(here: bool, rows: usize) -> Option<String> {
    if here {
        Some("here".into())
    } else {
        (rows > 0).then(|| size(rows))
    }
}

fn size(rows: usize) -> String {
    match rows {
        1 => "1 worktree".into(),
        n => format!("{n} worktrees"),
    }
}

/// Confirm deleting a section that still has rows: they move to the Inbox.
/// The confirmation carries the rows it listed, as the host's witness.
pub(super) fn delete_confirm(board: &Board, name: &str) -> LocalMenu {
    let Some(section) = board.sections.iter().find(|section| section.key == name) else {
        return LocalMenu::Notice("section is no longer on the board".into());
    };
    let seen = board.section_witness(name);
    // A landed row is filed here and drawn in the Landed block: it moves too, so it is named with where to find it.
    let mut shown = Vec::new();
    let mut elsewhere = std::collections::BTreeMap::<&str, Vec<String>>::new();
    for key in &seen {
        let Some(index) = board.rows.iter().position(|row| &row.key == key) else {
            shown.push(key.clone());
            continue;
        };
        let slug = board.rows[index].name();
        match board
            .sections
            .iter()
            .find(|section| section.key != name && section.rows.contains(&index))
        {
            Some(block) => elsewhere.entry(&block.title).or_default().push(slug),
            None => shown.push(slug),
        }
    }
    let mut lines = vec![format!("Its {} move to the Inbox:", size(seen.len()))];
    lines.extend(shown.iter().take(8).map(|slug| format!("  {slug}")));
    if shown.len() > 8 {
        lines.push(format!("  … and {} more", shown.len() - 8));
    }
    for (title, slugs) in elsewhere {
        lines.push(format!(
            "also filed here, shown under {title}: {}",
            slugs.join(", ")
        ));
    }
    LocalMenu::modal(UiModal::Confirm {
        title: format!("Delete section {}?", section.title),
        lines,
        action: crate::ConfirmAction::DeleteSection {
            section: name.to_owned(),
            seen: Seen(seen),
        },
        cancel_key: None,
    })
}

/// The section a row is filed under, or `None` for the Inbox. Derived groups
/// (the Inbox and any reserved `\0` key) are not named sections.
fn current_section(board: &Board, index: usize) -> Option<String> {
    board
        .sections
        .iter()
        .find(|section| section.rows.contains(&index))
        .map(|section| section.key.as_str())
        .filter(|key| !key.starts_with('\0'))
        .map(str::to_owned)
}

fn option(
    value: Option<String>,
    label: String,
    group: Option<&str>,
    detail: Option<String>,
) -> PickerOption {
    PickerOption {
        value,
        label,
        chord: None,
        note: None,
        verify_after_merge: None,
        verify_in: None,
        detail,
        group: group.map(str::to_owned),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoardRow, BoardSection, RecentSection};

    fn row(key: &str, removing: bool) -> BoardRow {
        BoardRow {
            key: key.into(),
            slug: key.into(),
            removal: removing.then(crate::RemovalView::default),
            ..Default::default()
        }
    }

    fn section(key: &str, rows: Vec<usize>) -> BoardSection {
        BoardSection {
            key: key.into(),
            title: key.trim_start_matches('\0').into(),
            rows,
            ..Default::default()
        }
    }

    /// `one` sits in `placed_in` (or the Inbox) and `two` in Busy. Shelf
    /// is stored but has no row on screen; Old and Busy were used recently.
    fn board(removing: bool, placed_in: Option<&str>) -> Board {
        let mut sections = vec![section("Busy", vec![1])];
        match placed_in {
            Some(name) => {
                sections.insert(0, section("\0inbox", vec![]));
                sections.push(section(name, vec![0]));
            }
            None => sections.insert(0, section("\0inbox", vec![0])),
        }
        Board {
            rows: vec![row("one", removing), row("two", false)],
            sections,
            section_order: vec!["Busy".into(), "Shelf".into()],
            recent_sections: vec![
                RecentSection {
                    name: "Old".into(),
                    used: "3d ago".into(),
                },
                RecentSection {
                    name: "Busy".into(),
                    used: "1h ago".into(),
                },
            ],
            ..Default::default()
        }
    }

    /// Value, label, group, detail.
    type Choice = (Option<String>, String, Option<String>, Option<String>);

    fn picker(menu: LocalMenu) -> (PickerAction, Vec<Choice>, String, usize) {
        let LocalMenu::Modal { modal, .. } = menu else {
            panic!("expected a modal")
        };
        let UiModal::Picker {
            action,
            title,
            options,
            selected,
        } = *modal
        else {
            panic!("expected a picker")
        };
        (
            action,
            options
                .into_iter()
                .map(|option| (option.value, option.label, option.group, option.detail))
                .collect(),
            title,
            selected,
        )
    }

    fn choice(value: Option<&str>, group: Option<&str>, detail: Option<&str>) -> Choice {
        (
            value.map(str::to_owned),
            value.unwrap_or("Inbox").to_owned(),
            group.map(str::to_owned),
            detail.map(str::to_owned),
        )
    }

    #[test]
    fn empty_board_and_unknown_rows_get_a_notice() {
        assert!(matches!(
            menu(&Board::default(), "one"),
            LocalMenu::Notice(_)
        ));
        assert!(matches!(
            menu(&board(false, None), "gone"),
            LocalMenu::Notice(_)
        ));
    }

    #[test]
    fn the_inbox_then_sections_on_screen_then_recent_ones() {
        let (action, options, title, selected) = picker(menu(&board(false, None), "one"));
        assert_eq!(title, "Move one to section");
        assert_eq!(
            action,
            PickerAction::Section {
                key: "one".into(),
                seen: Some(Seen(None)),
            }
        );
        // Shelf is stored but not on screen and not recent: not offered.
        // Busy is recent and on screen: listed once, on the board.
        assert_eq!(
            options,
            [
                choice(None, None, Some("here")),
                choice(Some("Busy"), Some(ON_BOARD), Some("1 worktree")),
                choice(Some("Old"), Some(RECENT), Some("3d ago")),
            ]
        );
        // The cursor starts on the first choice that moves the row.
        assert_eq!(selected, 1);
    }

    #[test]
    fn a_row_in_a_section_sees_it_marked_and_the_inbox_first() {
        let (action, options, _, selected) = picker(menu(&board(false, Some("Review")), "one"));
        assert_eq!(
            action,
            PickerAction::Section {
                key: "one".into(),
                seen: Some(Seen(Some("Review".into()))),
            }
        );
        assert_eq!(
            options,
            [
                choice(None, None, None),
                choice(Some("Busy"), Some(ON_BOARD), Some("1 worktree")),
                choice(Some("Review"), Some(ON_BOARD), Some("here")),
                choice(Some("Old"), Some(RECENT), Some("3d ago")),
            ]
        );
        assert_eq!(selected, 0);
    }

    #[test]
    fn the_picker_is_built_from_the_board_alone() {
        let board = board(false, Some("Review"));
        assert_eq!(
            picker(menu(&board, "one")),
            picker(menu(&board.clone(), "one"))
        );
        // A board with nothing laid out still offers the Inbox.
        let bare = Board {
            rows: vec![row("one", false)],
            ..Default::default()
        };
        let (_, options, _, _) = picker(menu(&bare, "one"));
        assert_eq!(options, [choice(None, None, Some("here"))]);
    }

    #[test]
    fn rows_being_removed_refuse_with_a_notice() {
        let LocalMenu::Notice(text) = menu(&board(true, Some("Review")), "one") else {
            panic!("rows being removed must not open a picker")
        };
        assert_eq!(text, "one is being removed");
    }

    #[test]
    fn deleting_a_section_names_the_rows_filed_in_it_and_drawn_elsewhere() {
        let row = |key: &str, filed: Option<&str>| BoardRow {
            key: key.into(),
            slug: key.into(),
            filed_in: filed.map(str::to_owned),
            ..Default::default()
        };
        let section = |key: &str, title: &str, rows: Vec<usize>| BoardSection {
            key: key.into(),
            title: title.into(),
            rows,
            ..Default::default()
        };
        // "landed" and "waiting" are filed in Batch and drawn in the Landed
        // block.
        let board = Board {
            rows: vec![
                row("open", Some("Batch")),
                row("landed", Some("Batch")),
                row("waiting", Some("Batch")),
                row("other", Some("Busy")),
            ],
            sections: vec![
                section("Batch", "Batch", vec![0]),
                section("Busy", "Busy", vec![3]),
                section(crate::LANDED_SECTION, "Landed", vec![1, 2]),
            ],
            section_order: vec!["Batch".into(), "Busy".into()],
            ..Default::default()
        };
        let LocalMenu::Modal { modal, .. } = delete_confirm(&board, "Batch") else {
            panic!("a section with rows asks first")
        };
        let UiModal::Confirm { lines, action, .. } = *modal else {
            panic!("expected a confirmation")
        };
        assert_eq!(
            lines,
            [
                "Its 3 worktrees move to the Inbox:",
                "  open",
                "also filed here, shown under Landed: landed, waiting",
            ]
        );
        assert_eq!(
            action,
            crate::ConfirmAction::DeleteSection {
                section: "Batch".into(),
                seen: Seen(vec!["landed".into(), "open".into(), "waiting".into()]),
            }
        );
    }
}
