//! `e` / `E` and `f`: marking a pull request ready or shipping it, and
//! reading its failed checks, from the PR the board shows for the row.

use super::{LoadingOverlay, LocalMenu, Menu, row_display};
use crate::{
    Board, BoardRow, CheckState, ConfirmAction, PrFact, PrPin, PrPresentation, UiAction, UiModal,
};

#[derive(Debug, PartialEq, Eq)]
enum GithubPrompt {
    /// Nothing left to do; show this message instead of a confirmation.
    Done(String),
    /// Confirmation title listing only the remaining steps.
    Confirm(String),
}

const ROW_GONE: &str = "worktree is no longer on the board";

/// What every pull-request key and palette entry says on a host whose
/// GitHub reads are switched off.
pub const GITHUB_OFF: &str = "GitHub is switched off by WT_GITHUB=off";

/// The pull request the board shows for a row, with its number.
fn shown_pr(row: &BoardRow) -> Option<(&PrPresentation, u64)> {
    let pr = row.pr.as_ref()?;
    Some((pr, pr.number?))
}

/// The answer for a row whose pull request the board does not show. Its
/// host's last live read of the branch tells a branch without one from a
/// read that has not happened yet. Both ask the sources to read again: a
/// pull request opened since that read is absent only until the next one,
/// and the person pressing the key may know of it.
fn no_shown_pr(board: &Board, row: &BoardRow) -> LocalMenu {
    // Nothing will load, and asking again cannot help.
    if row_display(board, row).github_off {
        return LocalMenu::Notice(GITHUB_OFF.into());
    }
    if let Some(error) = row.pr.as_ref().and_then(|pr| pr.error.as_ref()) {
        return LocalMenu::NotYet(
            format!("GitHub data is unavailable: {error}"),
            Some(wt_core::Domain::Github),
        );
    }
    match row.action_facts.pr {
        // Only this branch's pull request is in doubt: its host reads that
        // from GitHub, not the whole board with its Git sweep.
        PrFact::Absent => LocalMenu::Ask {
            text: "no PR for this branch".into(),
            read: Box::new(UiAction::ReadPullRequest {
                key: row.key.clone(),
            }),
        },
        PrFact::Unknown | PrFact::Present { .. } => LocalMenu::NotYet(
            "GitHub data is still loading for this branch".into(),
            Some(wt_core::Domain::Github),
        ),
    }
}

pub(super) fn menu(board: &Board, key: &str, ship: bool) -> LocalMenu {
    let Some(row) = board.rows.iter().find(|row| row.key == key) else {
        return LocalMenu::Notice(ROW_GONE.into());
    };
    let Some((pr, number)) = shown_pr(row) else {
        return no_shown_pr(board, row);
    };
    // A pin without a head could never match confirmed data.
    let Some(head_sha) = pr.head_sha.as_deref() else {
        return no_shown_pr(board, row);
    };
    if !pr.is_open() {
        return LocalMenu::Notice(format!("PR #{number} is not open"));
    }
    match github_prompt(pr, number, ship) {
        GithubPrompt::Done(text) => LocalMenu::Notice(text),
        GithubPrompt::Confirm(title) => LocalMenu::modal(UiModal::Confirm {
            // The write executes only against this same PR and head.
            action: ConfirmAction::Github {
                key: key.to_owned(),
                ship,
                pin: Some(PrPin {
                    number,
                    head_sha: Some(head_sha.to_owned()),
                }),
            },
            title,
            lines: vec![format!(
                "{}: {}",
                row.name(),
                pr.title.as_deref().unwrap_or_default()
            )],
            cancel_key: Some(if ship { 'E' } else { 'e' }),
        }),
    }
}

/// `e` / `E` pre-checks from the TS keymap: mark-ready refuses a PR that is
/// already ready, and ship lists only the steps still needed.
fn github_prompt(pr: &PrPresentation, number: u64, ship: bool) -> GithubPrompt {
    if !ship {
        return if pr.draft {
            GithubPrompt::Confirm(format!("Mark PR #{number} ready for review?"))
        } else {
            GithubPrompt::Done(format!("PR #{number} is already ready"))
        };
    }
    let mut steps = Vec::new();
    if pr.draft {
        steps.push("mark ready".to_owned());
    }
    if !pr.auto_merge_armed {
        steps.push("arm auto-merge".to_owned());
    }
    if steps.is_empty() {
        GithubPrompt::Done(format!("#{number} already shipped"))
    } else {
        GithubPrompt::Confirm(format!("Ship PR #{number}: {}?", steps.join(", ")))
    }
}

/// `f`: the log of the row's failing CI run. The board says whether a check
/// is failing; the log itself is fetched from GitHub by the row's host, into
/// an overlay that is open while it loads.
pub(super) fn failed_checks(board: &Board, key: &str) -> Menu {
    let overlay = |branch: &str| {
        Menu::Overlay(LoadingOverlay {
            title: format!("Failed checks: {branch}"),
            close_key: Some('f'),
        })
    };
    // A request a host can answer says so for the empty board, which is
    // what `UiAction::is_board_menu` asks; the host then names the row.
    let Some(row) = board.rows.iter().find(|row| row.key == key) else {
        return overlay("pull request");
    };
    let Some((pr, number)) = shown_pr(row) else {
        return Menu::Local(no_shown_pr(board, row));
    };
    if !pr.is_open() {
        return Menu::Local(LocalMenu::Notice(format!("PR #{number} is not open")));
    }
    if pr.checks != CheckState::Fail {
        return Menu::Local(LocalMenu::Notice("no failing checks".into()));
    }
    overlay(&row.branch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ActionFacts, DisplayPolicy};

    fn pr(draft: bool, reviewers: &[&str], armed: bool) -> PrPresentation {
        PrPresentation {
            number: Some(7),
            head_sha: Some("head".into()),
            state: Some("OPEN".into()),
            draft,
            title: Some("Title".into()),
            reviewers: reviewers.iter().map(|login| (*login).to_owned()).collect(),
            auto_merge_armed: armed,
            ..Default::default()
        }
    }

    fn board(pr: Option<PrPresentation>) -> Board {
        Board {
            rows: vec![BoardRow {
                key: "one".into(),
                branch: "feature/one".into(),
                pr,
                ..Default::default()
            }],
            display: DisplayPolicy {
                reviewers: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn notice(menu: LocalMenu) -> String {
        match menu {
            LocalMenu::Notice(text) => text,
            other => panic!("expected a notice, got {other:?}"),
        }
    }

    #[test]
    fn prompts_list_only_the_steps_still_needed() {
        assert_eq!(
            github_prompt(&pr(false, &[], false), 7, false),
            GithubPrompt::Done("PR #7 is already ready".into())
        );
        assert_eq!(
            github_prompt(&pr(true, &[], false), 7, false),
            GithubPrompt::Confirm("Mark PR #7 ready for review?".into())
        );
        assert_eq!(
            github_prompt(&pr(true, &[], false), 7, true),
            GithubPrompt::Confirm("Ship PR #7: mark ready, arm auto-merge?".into())
        );
        // Ship never requests a reviewer, whoever is already requested.
        assert_eq!(
            github_prompt(&pr(false, &[], false), 7, true),
            GithubPrompt::Confirm("Ship PR #7: arm auto-merge?".into())
        );
        assert_eq!(
            github_prompt(&pr(false, &[], true), 7, true),
            GithubPrompt::Done("#7 already shipped".into())
        );
    }

    #[test]
    fn confirmation_pins_the_pr_and_head_the_board_showed() {
        let board = board(Some(pr(true, &[], false)));
        let LocalMenu::Modal { modal, .. } = menu(&board, "one", true) else {
            panic!("expected a confirmation");
        };
        let UiModal::Confirm {
            action,
            title,
            lines,
            cancel_key,
        } = *modal
        else {
            panic!("expected a confirmation");
        };
        assert_eq!(title, "Ship PR #7: mark ready, arm auto-merge?");
        assert_eq!(lines, vec![format!("{}: Title", board.rows[0].name())]);
        assert_eq!(cancel_key, Some('E'));
        assert_eq!(
            action,
            ConfirmAction::Github {
                key: "one".into(),
                ship: true,
                pin: Some(PrPin {
                    number: 7,
                    head_sha: Some("head".into()),
                }),
            }
        );
    }

    #[test]
    fn closed_and_ready_prs_are_notices() {
        let merged = PrPresentation {
            state: Some("MERGED".into()),
            ..pr(false, &[], false)
        };
        assert_eq!(
            notice(menu(&board(Some(merged)), "one", false)),
            "PR #7 is not open"
        );
        assert_eq!(
            notice(menu(&board(Some(pr(false, &[], false))), "one", false)),
            "PR #7 is already ready"
        );
    }

    /// The host used to hold the key for up to twelve seconds to tell these
    /// apart. The board carries its host's last live read of the branch.
    #[test]
    fn a_row_without_a_shown_pr_is_answered_at_once() {
        let facts = |pr| ActionFacts {
            pr,
            ..Default::default()
        };
        let mut absent = board(None);
        absent.rows[0].action_facts = facts(PrFact::Absent);
        let mut failed = board(Some(PrPresentation {
            error: Some("gh failed".into()),
            ..Default::default()
        }));
        failed.rows[0].action_facts = facts(PrFact::Absent);
        // A live read that found a PR the display stage has not drawn yet.
        let mut arriving = board(None);
        arriving.rows[0].action_facts = facts(PrFact::Present {
            open: true,
            draft: true,
        });
        for ship in [false, true] {
            assert_eq!(
                menu(&absent, "one", ship),
                // Answered at once, with one read of that branch behind it.
                LocalMenu::Ask {
                    text: "no PR for this branch".into(),
                    read: Box::new(UiAction::ReadPullRequest { key: "one".into() }),
                }
            );
            assert_eq!(
                menu(&board(None), "one", ship),
                LocalMenu::NotYet(
                    "GitHub data is still loading for this branch".into(),
                    Some(wt_core::Domain::Github)
                )
            );
            assert_eq!(
                menu(&arriving, "one", ship),
                LocalMenu::NotYet(
                    "GitHub data is still loading for this branch".into(),
                    Some(wt_core::Domain::Github)
                )
            );
            assert_eq!(
                menu(&failed, "one", ship),
                LocalMenu::NotYet(
                    "GitHub data is unavailable: gh failed".into(),
                    Some(wt_core::Domain::Github)
                )
            );
            assert_eq!(
                menu(&Board::default(), "one", ship),
                LocalMenu::Notice(ROW_GONE.into())
            );
        }
        assert_eq!(
            failed_checks(&absent, "one"),
            Menu::Local(menu(&absent, "one", false))
        );
    }

    #[test]
    fn failed_checks_fetch_only_what_the_board_shows_failing() {
        let failing = PrPresentation {
            checks: CheckState::Fail,
            ..pr(false, &[], false)
        };
        assert_eq!(
            failed_checks(&board(Some(failing.clone())), "one"),
            Menu::Overlay(LoadingOverlay {
                title: "Failed checks: feature/one".into(),
                close_key: Some('f'),
            })
        );
        assert_eq!(
            failed_checks(&board(Some(pr(false, &[], false))), "one"),
            Menu::Local(LocalMenu::Notice("no failing checks".into()))
        );
        let merged = PrPresentation {
            state: Some("MERGED".into()),
            ..failing
        };
        assert_eq!(
            failed_checks(&board(Some(merged)), "one"),
            Menu::Local(LocalMenu::Notice("PR #7 is not open".into()))
        );
        // The host answers for a row this board does not list, so the
        // request is never mistaken for a board menu.
        assert!(matches!(
            failed_checks(&Board::default(), "one"),
            Menu::Overlay(_)
        ));
    }
}
