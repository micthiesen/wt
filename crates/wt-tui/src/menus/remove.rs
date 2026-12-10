//! `d`: review cached checkout facts without waiting for host I/O.
//! The host checks identity and all removal hazards after confirmation.

use super::{LocalMenu, Menu};
use crate::{Board, ConfirmAction, FailedRemovalSeen, RemovalSeen, Seen, UiModal, cleanup};

pub(super) fn menu(board: &Board, key: &str) -> Menu {
    let Some(row) = board.rows.iter().find(|row| row.key == key) else {
        // No key reaches this: `d` names a row the board lists. The owning
        // host still plans a removal asked of it for a row it alone knows.
        return Menu::Host {
            reason: "plans a checkout this board does not list",
        };
    };
    if row.is_main || row.pending_creation || row.key.starts_with('\0') {
        return Menu::Local(LocalMenu::Notice("this checkout cannot be removed".into()));
    }
    if row
        .removal
        .as_ref()
        .is_some_and(|removal| removal.error.is_none())
    {
        return Menu::Local(LocalMenu::Notice(crate::model::REMOVAL_IN_PROGRESS.into()));
    }
    if let Some(removal) = row.removal.as_ref()
        && removal.checkout_absent
        && let Some(error) = removal.error.as_ref()
    {
        return dismiss(row, removal, error, key);
    }
    let title = format!("Remove {}?", row.name());
    let mut lines = vec![format!("Branch {}", row.branch)];
    if let Some(error) = row
        .removal
        .as_ref()
        .and_then(|removal| removal.error.as_ref())
    {
        lines.push(format!("Previous removal failed: {error}"));
        lines.push("Retry repeats the current safety checks.".into());
    }
    if let Some(host) = &row.host {
        lines.push(format!("Host: {host}"));
        if let Some(error) = board.host_errors.get(host) {
            lines.push(format!("Host unavailable: {error}"));
        }
    }
    if let Some(reason) = cleanup::checkout_hold_reason(row, false) {
        lines.push(format!("Last observed: {reason}"));
    }
    if let Some(count) = row.git.tracked_changes.filter(|count| *count > 0) {
        lines.push(format!("Changed tracked files: {count}"));
    }
    if let Some(count) = row.git.untracked_files.filter(|count| *count > 0) {
        lines.push(format!("Untracked files: {count}"));
    }
    if let Some(count) = row.git.ahead.filter(|count| *count > 0) {
        lines.push(format!("Commits ahead of upstream: {count}"));
    } else if row.git.upstream.is_none()
        && row.git.landed_on.is_none()
        && let Some(count) = row.git.base_ahead.filter(|count| *count > 0)
    {
        // Without an upstream the host counts what is not on the base, which
        // removal would lose.
        let base = row.base_branch.as_deref().unwrap_or("its base branch");
        lines.push(format!(
            "Unpushed commits: {count} (no upstream; ahead of {base})"
        ));
    }
    if row.environment_live {
        lines.push("Its dev server is running; removal stops it.".into());
    }
    let Some(head) = row.git.head_sha.as_ref().filter(|head| !head.is_empty()) else {
        lines.push(
            "Checkout identity is not available yet. Reopen after the background refresh.".into(),
        );
        return Menu::Local(LocalMenu::modal(UiModal::Log {
            title,
            lines,
            close_key: Some('d'),
            refresh: None,
        }));
    };
    lines.push(
        "Current safety checks run after confirmation. Any hazards need a separate review.".into(),
    );
    Menu::Local(LocalMenu::modal(UiModal::Confirm {
        title,
        lines,
        action: ConfirmAction::Remove {
            key: key.into(),
            force: false,
            revision: None,
            seen: Some(Box::new(Seen(RemovalSeen {
                path: row.path.clone(),
                branch: row.branch.clone(),
                head: head.clone(),
            }))),
        },
        cancel_key: Some('d'),
    }))
}

/// A failed record whose checkout left Git inventory has nothing to retry.
/// Dismissal forgets only that record; files and branches stay as they are.
fn dismiss(row: &crate::BoardRow, removal: &crate::RemovalView, error: &str, key: &str) -> Menu {
    let mut lines = vec![
        format!("Branch {}", row.branch),
        format!("Removal failed: {error}"),
        format!("Checkout {} is no longer in Git inventory.", row.path),
    ];
    if let Some(host) = &row.host {
        lines.push(format!("Host: {host}"));
    }
    lines.push(
        "Dismissing deletes the leftover directory only if it is empty, and no branch; a \
         remaining branch stays in Git. A directory with files in it keeps the record until you \
         delete it."
            .into(),
    );
    Menu::Local(LocalMenu::modal(UiModal::Confirm {
        title: format!("Dismiss the failed removal of {}?", row.name()),
        lines,
        action: ConfirmAction::DismissFailedRemoval {
            key: key.into(),
            seen: Seen(FailedRemovalSeen {
                job_id: removal.job_id.clone(),
                path: row.path.clone(),
                branch: row.branch.clone(),
            }),
        },
        cancel_key: Some('d'),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoardRow, GitPresentation, LandingKind, UiAction};

    #[test]
    fn active_removal_cannot_be_submitted_again_and_failure_retries_with_a_witness() {
        let mut row = clean("one");
        row.removal = Some(crate::RemovalView::default());
        let mut board = Board {
            rows: vec![row],
            ..Board::default()
        };
        assert!(matches!(
            menu(&board, "one"),
            Menu::Local(LocalMenu::Notice(_))
        ));
        board.rows[0].removal.as_mut().unwrap().error = Some("denied".into());
        let (_, lines, action) = confirm(menu(&board, "one"));
        assert!(lines.iter().any(|line| line.contains("denied")));
        assert!(matches!(
            action,
            ConfirmAction::Remove {
                seen: Some(_),
                revision: None,
                ..
            }
        ));
    }

    #[test]
    fn only_a_failed_removal_without_a_checkout_offers_dismissal() {
        let mut row = BoardRow {
            git: GitPresentation::default(),
            ..clean("one")
        };
        row.removal = Some(crate::RemovalView {
            error: Some("delete /q/one manually".into()),
            job_id: "1-a".into(),
            checkout_absent: true,
            ..Default::default()
        });
        let mut board = Board {
            rows: vec![row],
            ..Board::default()
        };
        let (title, lines, action) = confirm(menu(&board, "one"));
        assert_eq!(title, "Dismiss the failed removal of one?");
        assert!(
            lines
                .iter()
                .any(|line| line.contains("delete /q/one manually"))
        );
        assert_eq!(
            action,
            ConfirmAction::DismissFailedRemoval {
                key: "one".into(),
                seen: Seen(FailedRemovalSeen {
                    job_id: "1-a".into(),
                    path: "/worktrees/one".into(),
                    branch: "feature/one".into(),
                }),
            }
        );

        // An active record, even without a checkout, cannot be dismissed.
        board.rows[0].removal.as_mut().unwrap().error = None;
        assert!(matches!(
            menu(&board, "one"),
            Menu::Local(LocalMenu::Notice(_))
        ));
        // A failed record whose checkout is still listed reviews a retry.
        board.rows[0] = clean("one");
        board.rows[0].removal = Some(crate::RemovalView {
            error: Some("denied".into()),
            job_id: "1-a".into(),
            checkout_absent: false,
            ..Default::default()
        });
        assert!(matches!(
            confirm(menu(&board, "one")).2,
            ConfirmAction::Remove { seen: Some(_), .. }
        ));
    }

    fn clean(slug: &str) -> BoardRow {
        BoardRow {
            key: slug.into(),
            slug: slug.into(),
            path: format!("/worktrees/{slug}"),
            branch: format!("feature/{slug}"),
            git: GitPresentation {
                head_sha: Some("head".into()),
                landed_on: Some(LandingKind::Base),
                tracked_changes: Some(0),
                untracked_files: Some(0),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn confirm(menu: Menu) -> (String, Vec<String>, ConfirmAction) {
        let Menu::Local(LocalMenu::Modal { modal, .. }) = menu else {
            panic!("clean rows confirm from the board");
        };
        let UiModal::Confirm {
            title,
            lines,
            action,
            cancel_key,
        } = *modal
        else {
            panic!("confirmation expected");
        };
        assert_eq!(cancel_key, Some('d'));
        (title, lines, action)
    }

    #[test]
    fn clean_row_confirms_from_the_board_with_its_witness() {
        let board = Board {
            rows: vec![clean("one")],
            ..Default::default()
        };
        let (title, lines, action) = confirm(menu(&board, "one"));
        assert_eq!(title, "Remove one?");
        assert_eq!(lines[0], "Branch feature/one");
        assert_eq!(
            action,
            ConfirmAction::Remove {
                key: "one".into(),
                force: false,
                revision: None,
                seen: Some(Box::new(Seen(RemovalSeen {
                    path: "/worktrees/one".into(),
                    branch: "feature/one".into(),
                    head: "head".into(),
                }))),
            }
        );
    }

    #[test]
    fn hazards_and_remote_rows_still_open_locally_without_authorizing_force() {
        let cases: &[fn(&mut BoardRow)] = &[
            |row| row.git.tracked_changes = Some(1),
            |row| row.git.tracked_changes = None,
            |row| row.git.untracked_files = Some(2),
            |row| row.git.rebasing = true,
            |row| row.git.conflict_files = vec!["a".into()],
            |row| row.git.error = Some("boom".into()),
            |row| row.path_missing = true,
            |row| row.busy = Some(Default::default()),
            |row| {
                row.owes = vec![crate::OwedView::new(
                    wt_core::OwedKind::Check,
                    wt_core::OwedState::Waiting,
                    "check prod",
                )]
            },
            |row| row.environment_live = true,
            |row| row.host = Some("builder".into()),
        ];
        for case in cases {
            let mut row = clean("one");
            case(&mut row);
            let board = Board {
                rows: vec![row],
                ..Default::default()
            };
            let (_, _, action) = confirm(menu(&board, "one"));
            assert!(matches!(
                action,
                ConfirmAction::Remove {
                    force: false,
                    revision: None,
                    seen: Some(_),
                    ..
                }
            ));
        }
    }

    #[test]
    fn missing_head_shows_a_local_menu_without_a_removal_commit() {
        let mut row = clean("one");
        row.git.head_sha = None;
        let board = Board {
            rows: vec![row],
            ..Default::default()
        };
        assert!(
            matches!(menu(&board, "one"), Menu::Local(LocalMenu::Modal { modal, .. })
            if matches!(*modal, UiModal::Log { close_key: Some('d'), refresh: None, .. }))
        );
    }

    #[test]
    fn remote_dirty_menu_preserves_identity_and_lists_cached_hazards() {
        let mut row = clean("one");
        row.host = Some("builder".into());
        row.key = wt_core::remote_worktree_ledger_key("builder", "one");
        row.git.tracked_changes = Some(2);
        row.git.ahead = Some(3);
        let key = row.key.clone();
        let board = Board {
            rows: vec![row],
            ..Default::default()
        };
        let (_, lines, action) = confirm(menu(&board, &key));
        assert!(lines.contains(&"Host: builder".into()));
        assert!(lines.contains(&"Changed tracked files: 2".into()));
        assert!(lines.contains(&"Commits ahead of upstream: 3".into()));
        assert!(
            matches!(action, ConfirmAction::Remove { key: selected, force: false, revision: None, seen: Some(seen) }
            if selected == key && seen.0.head == "head" && seen.0.path == "/worktrees/one")
        );
    }

    #[test]
    fn commits_ahead_of_the_base_show_when_the_branch_has_no_upstream() {
        let mut row = clean("one");
        row.git.landed_on = None;
        row.git.tracked_changes = Some(1);
        row.git.base_ahead = Some(1);
        row.base_branch = Some("main".into());
        let mut board = Board {
            rows: vec![row],
            ..Default::default()
        };
        let (_, lines, _) = confirm(menu(&board, "one"));
        assert!(
            lines.contains(&"Unpushed commits: 1 (no upstream; ahead of main)".into()),
            "{lines:?}"
        );
        // With an upstream the count is against it, as before.
        board.rows[0].git.upstream = Some("origin/feature/one".into());
        board.rows[0].git.ahead = Some(0);
        let (_, lines, _) = confirm(menu(&board, "one"));
        assert!(
            !lines.iter().any(|line| line.contains("Unpushed")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_row_the_board_does_not_show_is_planned_by_the_host() {
        assert!(matches!(menu(&Board::default(), "gone"), Menu::Host { .. }));
        // The host must still answer `d`, so the empty board is not a board menu.
        assert!(!UiAction::PrepareRemove { key: "gone".into() }.is_board_menu());
    }
}
