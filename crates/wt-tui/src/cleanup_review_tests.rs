//! The cleanup review over a realistic board: phrases, grouping and the
//! overlay at real terminal sizes.
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Terminal, backend::TestBackend};
use wt_core::{OwedKind, OwedState, VerifyStage, WorkState};

use crate::{
    Board, BoardRow, GitPresentation, LandingKind, LocalStamp, Model, OwedBlock, OwedView,
    PrPresentation, WorkPresentation,
};

const AT_1230: u64 = 1_790_000_000_000;

pub(crate) fn landed(slug: &str, title: &str) -> BoardRow {
    BoardRow {
        key: slug.into(),
        slug: slug.into(),
        title: title.into(),
        path: format!("/worktrees/{slug}"),
        branch: format!("feature/{slug}"),
        base_branch: Some("main".into()),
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

fn pr(number: u64, state: &str) -> Option<PrPresentation> {
    Some(PrPresentation {
        number: Some(number),
        state: Some(state.into()),
        ..Default::default()
    })
}

fn work(state: WorkState) -> Option<WorkPresentation> {
    Some(WorkPresentation {
        record: Some(wt_core::WorkStatusRecord::new(
            state,
            "2026-11-20T00:00:00Z",
        )),
        effective_state: Some(state),
        ..Default::default()
    })
}

pub(crate) fn check(
    state: OwedState,
    stage: VerifyStage,
    block: OwedBlock,
    what: &str,
) -> OwedView {
    let mut item = OwedView::new(OwedKind::Check, state, what);
    item.stage = Some(stage);
    item.block = Some(block);
    item.when = match block {
        OwedBlock::Due => "due since 11:36".into(),
        OwedBlock::Scheduled => "at 12:30".into(),
        _ => format!("in {}", stage.as_str()),
    };
    if block == OwedBlock::Scheduled {
        item.next_at_ms = Some(AT_1230);
    }
    item
}

pub(crate) fn step(state: OwedState, block: OwedBlock, what: &str, when: &str) -> OwedView {
    let mut item = OwedView::new(OwedKind::Step, state, what);
    item.block = Some(block);
    item.when = when.into();
    item
}

/// Six rows to remove and fourteen kept for every reason the board knows,
/// with titles and notes as long as agents write them.
pub(crate) fn board() -> Board {
    use OwedBlock as B;
    use OwedState::{Due, Waiting};
    use VerifyStage::{Production, Staging};
    let mut rows = Vec::new();
    // Removed.
    let mut merged = landed(
        "ship-login",
        "Sign-in remembers the last workspace across devices and browsers",
    );
    merged.pr = pr(4211, "MERGED");
    rows.push(merged);
    let mut prod = landed(
        "prod-fix",
        "Billing export rounds currency the way finance reports it",
    );
    prod.git.landed_on = Some(LandingKind::Production);
    rows.push(prod);
    let mut failed = landed(
        "half-gone",
        "Half-removed checkout from yesterday's cleanup",
    );
    failed.removal = Some(crate::RemovalView {
        error: Some("git worktree remove: Directory not empty: node_modules/.cache".into()),
        ..Default::default()
    });
    rows.push(failed);
    let mut other = landed(
        "other-prs",
        "Settings page split into tabs, with the old branch still open",
    );
    other.other_prs = vec![crate::OtherPrView {
        branch: "settings-tabs-v1".into(),
        number: Some(4100),
        state: wt_core::OtherPrState::Open,
        draft: false,
    }];
    rows.push(other);
    rows.push(landed(
        "old-spike",
        "Spike: try the new query planner on the reporting tables",
    ));
    let mut remote = landed(
        "remote-done",
        "Worker pool drains before deploy on the build host",
    );
    remote.host = Some("builder".into());
    remote.key = wt_core::remote_worktree_ledger_key("builder", "remote-done");
    rows.push(remote);
    // Kept.
    let mut due = landed(
        "health-check",
        "Health endpoint reports queue depth and worker lag for the pager",
    );
    due.owes = vec![check(
        Due,
        Staging,
        B::Due,
        "open /health on staging and confirm queue depth is reported",
    )];
    rows.push(due);
    let mut release = landed(
        "prod-after-release",
        "Invoices: show the tax line for every region we bill in",
    );
    release.owes = vec![check(
        Waiting,
        Production,
        B::WaitingProduction,
        "1. open an invoice in production 2. confirm the tax line",
    )];
    rows.push(release);
    let mut both = landed(
        "staged-both",
        "Notifications: batch digest emails: one per day, not one per event",
    );
    both.owes = vec![
        check(
            Waiting,
            Production,
            B::WaitingProduction,
            "confirm the digest arrives once in production",
        ),
        check(
            Waiting,
            Staging,
            B::Scheduled,
            "confirm the 12:30 digest run on staging",
        ),
    ];
    rows.push(both);
    let mut scheduled = landed("timed", "Nightly export job moves to the new scheduler");
    scheduled.owes = vec![check(
        Waiting,
        Staging,
        B::Scheduled,
        "check the export ran at 12:30",
    )];
    rows.push(scheduled);
    let mut waiting = landed(
        "waits-other",
        "Rename the audit tables once the auth proxy lands",
    );
    waiting.owes = vec![step(
        Waiting,
        B::WaitingOther,
        "rebase the rename after auth-proxy merges",
        "when wt:auth-proxy merged",
    )];
    rows.push(waiting);
    let mut many = landed(
        "many-owed",
        "Search: index attachments and rank by recency, with a backfill job",
    );
    many.owes = vec![
        check(Due, Staging, B::Due, "run the backfill on staging"),
        step(
            Due,
            B::Due,
            "confirm the backfill finished and report counts",
            "due since 09:10",
        ),
        check(
            Waiting,
            Production,
            B::WaitingProduction,
            "run the backfill in production",
        ),
    ];
    rows.push(many);
    let mut dirty = landed(
        "dirty",
        "Onboarding checklist copy edits from design review",
    );
    dirty.git.tracked_changes = Some(2);
    dirty.git.untracked_files = Some(1);
    dirty.other_prs = vec![crate::OtherPrView {
        branch: "onboarding-v0".into(),
        number: Some(3988),
        state: wt_core::OtherPrState::Open,
        draft: true,
    }];
    rows.push(dirty);
    let mut unpushed = landed(
        "unpushed",
        "Retry budget per tenant, with two fixups never pushed",
    );
    unpushed.git.ahead = Some(2);
    rows.push(unpushed);
    let mut rebasing = landed("rebasing", "Mobile: offline queue for comments");
    rebasing.git.rebasing = true;
    rows.push(rebasing);
    let mut dropped = landed(
        "dropped",
        "Experiment: GraphQL gateway in front of the REST API",
    );
    dropped.git.landed_on = None;
    dropped.git.ahead = Some(2);
    dropped.work = work(WorkState::Dropped);
    rows.push(dropped);
    let mut closed = landed("closed", "Replace the date picker with the design system's");
    closed.git.landed_on = None;
    closed.pr = pr(4150, "CLOSED");
    rows.push(closed);
    let mut unproven = landed(
        "squashed",
        "Squash-merged after a rebase: Git cannot see the merge yet",
    );
    unproven.git.landed_on = None;
    unproven.pr = pr(4170, "MERGED");
    rows.push(unproven);
    let mut busy = landed(
        "restacking",
        "Stack: payments retry policy on top of the ledger split",
    );
    busy.busy = Some(crate::BusyView {
        op: "restack".into(),
        label: "restacking".into(),
        age: None,
    });
    rows.push(busy);
    let mut broken = landed("broken", "Git index is locked by a crashed process");
    broken.git.error = Some("fatal: Unable to create '.git/index.lock': File exists".into());
    rows.push(broken);
    let mut down = landed("remote-down", "Load test harness on the build host");
    down.host = Some("loadbox".into());
    down.key = wt_core::remote_worktree_ledger_key("loadbox", "remote-down");
    rows.push(down);
    // Left out: unfinished work is not cleanup's business.
    let mut agent = landed("agent-busy", "Agent still finishing the changelog");
    agent.work = work(WorkState::Working);
    rows.push(agent);
    let mut open = landed("open-pr", "Work in review");
    open.git.landed_on = None;
    open.pr = pr(4222, "OPEN");
    rows.push(open);
    crate::cleanup::sessions_read(Board {
        rows,
        hosts: vec![
            crate::HostChoice {
                id: Some("builder".into()),
                label: "Builder".into(),
                sign_in_needed: Vec::new(),
            },
            crate::HostChoice {
                id: Some("loadbox".into()),
                label: "Loadbox".into(),
                sign_in_needed: Vec::new(),
            },
        ],
        host_errors: [(
            "loadbox".to_owned(),
            "ssh: connect to host loadbox port 22: Connection timed out".to_owned(),
        )]
        .into(),
        history_times: [(
            AT_1230,
            LocalStamp {
                day: "today".into(),
                clock: "12:30".into(),
                terse: "12:30".into(),
            },
        )]
        .into(),
        ..Default::default()
    })
}

/// The screen after pressing `c` on \`board\`.
pub(crate) fn screen(board: Board, width: u16, height: u16, keys: &[char]) -> String {
    let mut model = Model {
        board: Arc::new(board),
        ..Default::default()
    };
    model.input(KeyEvent::from(KeyCode::Char('c')), height as usize);
    for key in keys {
        model.input(KeyEvent::from(KeyCode::Char(*key)), height as usize);
    }
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| crate::render::render(frame, &mut model))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn kept_phrases(review: &crate::cleanup::CleanupReview, title: &str) -> Vec<String> {
    review
        .kept
        .iter()
        .flat_map(|(_, rows)| rows)
        .find(|row| row.title.starts_with(title))
        .unwrap_or_else(|| panic!("{title} is not kept"))
        .phrases
        .clone()
}

#[test]
fn each_owed_item_reads_as_what_and_when() {
    use OwedBlock as B;
    use OwedState::{Due, Waiting};
    use VerifyStage::{Production, Staging};
    let board = board();
    let phrase = |item: &OwedView| crate::cleanup::owed_phrase(item, &board);
    assert_eq!(
        phrase(&check(Due, Staging, B::Due, "x")),
        "staging check due"
    );
    let mut overdue = check(Due, Production, B::Due, "x");
    overdue.overdue = true;
    assert_eq!(phrase(&overdue), "production check overdue");
    assert_eq!(
        phrase(&check(Waiting, Production, B::WaitingProduction, "x")),
        "production check after deploy"
    );
    // A check put off on a stage that already has the change waits for a
    // time, in the host's own words for it.
    assert_eq!(
        phrase(&check(Waiting, Staging, B::Scheduled, "x")),
        "staging check at 12:30"
    );
    let mut unlabelled = check(Waiting, Staging, B::Scheduled, "x");
    unlabelled.next_at_ms = Some(1);
    assert_eq!(phrase(&unlabelled), "staging check scheduled");
    assert_eq!(
        phrase(&step(Waiting, B::WaitingProduction, "x", "")),
        "step after production deploy"
    );
    assert_eq!(phrase(&step(Due, B::Due, "x", "")), "step due");
    assert_eq!(
        phrase(&step(Waiting, B::WaitingOther, "x", "")),
        "step waiting on other work"
    );
    // A host on an older build names no block.
    let mut old = step(Waiting, B::WaitingOther, "x", "");
    old.block = None;
    assert_eq!(phrase(&old), "step waiting");
}

#[test]
fn the_review_groups_kept_rows_by_their_most_blocking_reason() {
    let board = board();
    let (modal, review) = crate::cleanup::open(&board);
    // What confirming removes is decided as before: every row nothing holds.
    let crate::UiModal::Confirm {
        action: crate::ConfirmAction::CleanupTargets { targets },
        lines,
        ..
    } = modal
    else {
        panic!("six rows are ready");
    };
    let keys: Vec<_> = targets.iter().map(|target| target.key.as_str()).collect();
    let expected: Vec<_> = board
        .rows
        .iter()
        .filter(|row| crate::cleanup::hold_reason(&board, row).is_none())
        .map(|row| row.key.as_str())
        .collect();
    assert_eq!(keys, expected);
    assert!(review.belongs_to(Some(&targets)));
    assert!(!review.belongs_to(Some(&targets[1..])));
    assert!(!review.belongs_to(None));
    // The overlay can scroll as far as the expanded review reaches.
    assert_eq!(lines, review.lines());
    assert_eq!(
        review.summary(),
        "6 to remove · 15 kept: 6 still owed, 2 with changes, 1 with another PR, 2 never landed, 1 unproven, 1 in progress, 2 unreadable"
    );
    let groups: Vec<_> = review
        .kept
        .iter()
        .map(|(group, rows)| (*group, rows.len()))
        .collect();
    use crate::cleanup::KeptGroup as G;
    assert_eq!(
        groups,
        [
            (G::Owed, 6),
            (G::Changes, 2),
            (G::OtherPr, 1),
            (G::NeverLands, 2),
            (G::Unproven, 1),
            (G::InProgress, 1),
            (G::Unreadable, 2)
        ]
    );
    // Within a group, what is due comes first.
    let owed: Vec<_> = review.kept[0]
        .1
        .iter()
        .map(|row| row.title.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(
        owed,
        [
            "Health",
            "Search:",
            "Invoices:",
            "Notifications:",
            "Nightly",
            "Rename"
        ]
    );
    assert_eq!(
        kept_phrases(&review, "Search:"),
        [
            "staging check due",
            "step due",
            "production check after deploy"
        ]
    );
    assert_eq!(
        kept_phrases(&review, "Onboarding"),
        [
            "2 files changed + 1 untracked",
            "draft PR #3988 on onboarding-v0"
        ]
    );
    assert_eq!(
        kept_phrases(&review, "Experiment"),
        ["dropped (not on main)", "2 commits ahead of upstream"]
    );
    let experiment = review
        .kept
        .iter()
        .flat_map(|(_, rows)| rows)
        .find(|row| row.title.starts_with("Experiment"))
        .unwrap();
    assert_eq!(
        experiment.details,
        ["dropped, but its commits are not on main: remove it with d"]
    );
    assert_eq!(
        kept_phrases(&review, "Replace the date picker"),
        ["PR #4150 closed unmerged"]
    );
    assert_eq!(kept_phrases(&review, "Stack:"), ["restacking"]);
    // Removal refuses it; the menu does not offer it.
    assert_eq!(
        kept_phrases(&review, "Settings page"),
        ["PR #4100 open on settings-tabs-v1"]
    );
    // Unfinished work is not cleanup's business.
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("Agent still") || line.contains("Work in review"))
    );
    assert_eq!(kept_phrases(&review, "Git index"), ["Git state unknown"]);
    assert_eq!(kept_phrases(&review, "Load test"), ["host unavailable"]);
    let safe: Vec<_> = review
        .remove
        .iter()
        .map(|row| row.phrases[0].as_str())
        .collect();
    assert_eq!(
        safe,
        [
            "PR #4211 merged",
            "in production",
            "finishes a failed removal",
            "landed on main",
            "landed on main",
            "landed on main"
        ]
    );
    // In full, an owed item says what it is and when, without the
    // "still owes" its group heading already says; a detail that repeats
    // its phrase is left out.
    let health = &review.kept[0].1[0];
    assert_eq!(
        health.details,
        ["check: open /health on staging and confirm queue depth is reported (due since 11:36)"]
    );
}

#[test]
fn other_branch_prs_are_kept_and_unpushed_counts_are_left_to_the_host() {
    let mut unpushed = landed("unpushed", "Unpushed");
    unpushed.git.ahead = Some(1);
    let mut other = landed("other", "Other");
    other.other_prs = vec![crate::OtherPrView {
        branch: "old".into(),
        number: None,
        state: wt_core::OtherPrState::Unknown,
        draft: false,
    }];
    let mut answered = landed("answered", "Answered");
    answered.other_prs = vec![crate::OtherPrView {
        branch: "old".into(),
        number: Some(3),
        state: wt_core::OtherPrState::Merged,
        draft: false,
    }];
    let board = crate::cleanup::sessions_read(Board {
        rows: vec![unpushed, other, answered],
        ..Default::default()
    });
    let (modal, review) = crate::cleanup::open(&board);
    let crate::UiModal::Confirm {
        action: crate::ConfirmAction::CleanupTargets { targets },
        ..
    } = modal
    else {
        panic!("one row is ready");
    };
    assert_eq!(
        targets
            .iter()
            .map(|target| target.key.as_str())
            .collect::<Vec<_>>(),
        // The board's count is against the upstream, which removal does not
        // use: the host decides, and refuses what it would lose.
        ["unpushed", "answered"]
    );
    assert_eq!(kept_phrases(&review, "Other"), ["PR unknown on old"]);
    let other = &board.rows[1];
    assert_eq!(
        crate::cleanup::hold_reason(&board, other).as_deref(),
        Some(wt_core::unknown_pr_hazard("old").as_str())
    );
    // The remove menu leaves it to the host, which plans it as a hazard.
    for row in &board.rows[..2] {
        assert_eq!(crate::cleanup::checkout_hold_reason(row, false), None);
    }
}

#[test]
fn a_title_with_colons_is_never_split_into_a_reason() {
    let mut row = landed("colons", "Fix: auth: token refresh");
    row.git.untracked_files = Some(2);
    let board = crate::cleanup::sessions_read(Board {
        rows: vec![row],
        ..Default::default()
    });
    let (_, review) = crate::cleanup::open(&board);
    let kept = &review.kept[0].1[0];
    assert_eq!(kept.title, "Fix: auth: token refresh");
    assert_eq!(kept.phrases, ["2 untracked files"]);
}

#[test]
fn v_changes_only_what_is_shown_never_what_enter_removes() {
    let board = board();
    let crate::UiModal::Confirm {
        action: crate::ConfirmAction::CleanupTargets { targets },
        ..
    } = crate::cleanup::menu(&board)
    else {
        panic!("six rows are ready");
    };
    let mut model = Model {
        board: Arc::new(board),
        ..Default::default()
    };
    model.input(KeyEvent::from(KeyCode::Char('c')), 40);
    assert_eq!(
        model.input(KeyEvent::from(KeyCode::Char('V')), 40),
        crate::model::InputResult::Draw
    );
    assert!(
        model
            .cleanup_review
            .as_ref()
            .is_some_and(|review| review.expanded)
    );
    assert_eq!(
        model.input(KeyEvent::from(KeyCode::Enter), 40),
        crate::model::InputResult::Action(crate::UiAction::CleanupTargets { targets })
    );
}

#[test]
fn closing_the_menu_drops_its_review() {
    let mut model = Model {
        board: Arc::new(board()),
        ..Default::default()
    };
    model.input(KeyEvent::from(KeyCode::Char('c')), 40);
    assert!(model.cleanup_review.is_some());
    model.input(KeyEvent::from(KeyCode::Char('j')), 40);
    assert!(
        model.cleanup_review.is_some(),
        "scrolling keeps the menu open"
    );
    model.input(KeyEvent::from(KeyCode::Esc), 40);
    assert!(model.cleanup_review.is_none());
}

/// Prints the review at the sizes people use:
/// `cargo test -p wt-tui render_dump -- --ignored --nocapture`.
#[test]
#[ignore = "prints renders for review"]
fn render_dump() {
    for (width, height) in [(200, 50), (100, 30)] {
        println!(
            "=== {width}x{height} ===\n{}\n",
            screen(board(), width, height, &[])
        );
    }
    println!("=== 200x50, V ===\n{}\n", screen(board(), 200, 50, &['V']));
    let mut kept = board();
    kept.rows
        .retain(|row| row.slug.contains("owed") || row.slug == "dirty");
    println!(
        "=== 100x30, nothing to remove ===\n{}\n",
        screen(kept, 100, 30, &[])
    );
}
