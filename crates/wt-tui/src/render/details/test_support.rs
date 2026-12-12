//! Fixtures and screen readers the details pane's tests share.

use std::sync::Arc;

use ratatui::{Terminal, backend::TestBackend};
use wt_core::{OwedKind, OwedPhase, OwedState, VerifyStage, WorkRisk, WorkStatusRecord};

use super::*;
use crate::{Board, DiffStat, GitPresentation, PrCommentView, TitleSource, WorkPresentation};

pub(super) fn group(id: &str, lines: &[&str]) -> PreparedDetailGroup {
    PreparedDetailGroup {
        id: id.into(),
        label: id.into(),
        lines: lines.iter().map(|line| (*line).to_owned()).collect(),
        error: None,
    }
}

pub(super) fn row() -> BoardRow {
    BoardRow {
        key: "one".into(),
        slug: "eng-12-fix".into(),
        title: "Fix the flaky login test".into(),
        title_source: TitleSource::Agent,
        branch: "feature/eng-12".into(),
        path: "/very/long/path/to/the/worktrees/eng-12-fix".into(),
        issue_id: Some("ENG-12".into()),
        issue_status: Some("In Progress".into()),
        work: Some(WorkPresentation {
            record: Some(WorkStatusRecord {
                risk: Some(WorkRisk::Low),
                note: Some("Lead sentence. OPS: none REVERT: safe".into()),
                ..WorkStatusRecord::new(WorkState::Ready, "2026-10-09T00:00:00Z")
            }),
            effective_state: Some(WorkState::Ready),
            age: Some("2h".into()),
            ..Default::default()
        }),
        git: GitPresentation {
            tracked_changes: Some(1),
            untracked_files: Some(0),
            upstream: Some("origin/feature/eng-12".into()),
            ahead: Some(2),
            behind: Some(0),
            base_ahead: Some(3),
            base_behind: Some(1),
            diff: Some(DiffStat {
                files: 2,
                added: 10,
                removed: 4,
            }),
            base_conflicts: Some(vec!["src/login.rs".into()]),
            ..Default::default()
        },
        pr: Some(PrPresentation {
            number: Some(42),
            state: Some("OPEN".into()),
            checks: CheckState::Fail,
            failed_checks: vec!["lint".into()],
            comments: vec![PrCommentView {
                author: "reviewer".into(),
                body: "Please add a test.".into(),
                age: Some("3h".into()),
            }],
            unresolved_threads: 2,
            ..Default::default()
        }),
        detail_groups: vec![
            group("branch", &["feature/eng-12", "main"]),
            group("issue", &[]),
            group("pr", &[]),
            group("claude", &[]),
            group("git", &[]),
        ],
        ..Default::default()
    }
}

pub(super) fn screen(row: BoardRow, width: u16, height: u16) -> Vec<String> {
    let mut model = Model {
        board: Arc::new(Board {
            rows: vec![row],
            display: DisplayPolicy {
                primary_harness: "OpenCode".into(),
                ..Default::default()
            },
            ..Default::default()
        }),
        selected: Some(0),
        ..Model::default()
    };
    model.rebuild_items();
    model.selected = Some(0);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| render(frame, &mut model, frame.area()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect::<String>()
        })
        .collect()
}

pub(super) fn find<'a>(lines: &'a [String], needle: &str) -> &'a str {
    lines
        .iter()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} missing from:\n{}", lines.join("\n")))
}

pub(super) fn waits(key: &str, text: &str, state: WatchTruth) -> WatchConditionView {
    WatchConditionView {
        key: key.into(),
        text: text.into(),
        state,
        ..Default::default()
    }
}

/// Lines as text, with the no-break spaces that hold a mark to its words
/// written as plain ones.
pub(super) fn plain(lines: &[Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.to_string().replace('\u{a0}', " "))
        .collect()
}

pub(super) fn check(stage: VerifyStage, state: OwedState, steps: &str) -> OwedView {
    let mut check = OwedView::new(OwedKind::Check, state, steps);
    check.stage = Some(stage);
    check
}

pub(super) fn step(state: OwedState, what: &str) -> OwedView {
    let mut step = OwedView::new(OwedKind::Step, state, what);
    step.by = Some("eng-12-fix".into());
    step
}

pub(super) fn gate(what: &str) -> OwedView {
    OwedView::new(OwedKind::Gate, OwedState::Waiting, what)
}

pub(super) fn landed(phase: OwedPhase, owes: Vec<OwedView>) -> BoardRow {
    let mut row = row();
    row.git.landed_on = Some(crate::LandingKind::Base);
    row.owed_phase = Some(phase);
    row.owes = owes;
    row
}

/// The status banner, then what the row owes as the pane lists it
/// after the facts.
pub(super) fn banner(row: &BoardRow, times: &Times, width: usize) -> Vec<Line<'static>> {
    let mut lines = work_status_block(row, width);
    lines.extend(owes_block(row, times, width));
    lines
}

pub(super) fn block(row: &BoardRow, width: usize) -> Vec<String> {
    plain(&banner(row, &Times::new(), width))
}

/// The color of the first span holding `needle`.
pub(super) fn color_of(lines: &[Line<'_>], needle: &str) -> Option<ratatui::style::Color> {
    lines
        .iter()
        .flat_map(|line| &line.spans)
        .find(|span| span.content.contains(needle))
        .and_then(|span| span.style.fg)
}

/// A row owing one of everything, as the pane's examples show it.
pub(super) fn owing_row() -> BoardRow {
    let labelled = |key: &str, text: &str, label: &str, state| WatchConditionView {
        label: label.into(),
        ..waits(key, text, state)
    };
    let mut clears = gate("prod secret missing from the vault the worker reads");
    clears.id = Some("gate22".into());
    clears.conditions = vec![waits(
        "#3806:production",
        "#3806 in production",
        WatchTruth::NotYet,
    )];
    let mut merged = step(
        OwedState::Waiting,
        "Before the release carrying #3879: confirm api-prod's add-on route answers 200 for a brand with the add-on, and 404 without it.",
    );
    merged.before_release = true;
    merged.conditions = vec![labelled("merged", "merged", "merged", WatchTruth::NotYet)];
    let mut soon = labelled("at:1800000000000", "17:00", "17:00", WatchTruth::NotYet);
    soon.at_ms = Some(1_800_000_000_000);
    let mut timed = step(OwedState::Waiting, "Run the smoke test against staging");
    timed.by = Some("manager".into());
    timed.conditions = vec![soon];
    timed.next_at_ms = Some(1_800_000_000_000);
    timed.due_in = Some("2h10m".into());
    let mut due = step(
        OwedState::Due,
        "confirm prod logs, then open the PR retiring the old path",
    );
    due.id = Some("93co6q".into());
    due.due_at = Some("11:36".into());
    let mut row = row();
    let work = row.work.as_mut().unwrap();
    work.blocked = true;
    work.record.as_mut().unwrap().blocked_on = Some("prod secret missing".into());
    // A host on an older build still sends the path.
    row.detail_groups.insert(1, group("path", &[]));
    // As the host orders them: due, the gate, then what waits.
    row.owes = vec![
        due,
        clears,
        check(
            VerifyStage::Staging,
            OwedState::Waiting,
            "Chat topic sweep and queue run on the Worker crons. STEPS: 1. post three 50+ char messages in one channel of a brand with topics 2. after the next :07/:22/:37/:52, entity_topics rows exist for the brand and the queue table is empty again 3. the Worker log shows one sweep and no retries",
        ),
        check(
            VerifyStage::Production,
            OwedState::Waiting,
            "STEPS: 1. curl the endpoint 2. read the Worker log",
        ),
        merged,
        timed,
    ];
    row.watches = vec![WatchView {
        id: "tell44".into(),
        by: "human".into(),
        conditions: vec![waits("production", "in production", WatchTruth::NotYet)],
        actions: vec![WatchActionKind::Notify],
        ..Default::default()
    }];
    row
}
