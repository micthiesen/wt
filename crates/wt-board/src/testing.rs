//! Fixtures for other crates' tests.

use wt_core::{OwedKind, OwedState, VerifyStage, WorkRisk, WorkState, WorkStatusRecord};

use crate::{
    ActivityLine, AttentionLine, Board, BoardRow, BoardSection, CheckState, DiffStat,
    DisplayPolicy, GitPresentation, LANDED_SECTION, OwedView, PrCommentView, PrPresentation,
    PreparedDetailGroup, SessionView, WatchActionKind, WatchConditionView, WatchView,
    WorkPresentation, board::INBOX_SECTION,
};

const NOTE: &str = "Session refresh renews once per tab instead of once per request, and the retry queue drains in order.\nREVERT:   safe\nIF WRONG: sign-in, users bounced to the login page after an expired token\nUNTESTED: the provider's real expiry on production";

const TITLES: [&str; 6] = [
    "Rework session refresh",
    "Cache the avatar lookup",
    "Tidy the settings page",
    "Start the importer",
    "Billing webhook retries",
    "Nightly export for brand",
];

fn group(id: &str, lines: &[&str]) -> PreparedDetailGroup {
    PreparedDetailGroup {
        id: id.into(),
        label: id.into(),
        lines: lines.iter().map(|line| (*line).to_owned()).collect(),
        error: None,
    }
}

fn busy_row(index: usize) -> BoardRow {
    let waits = |text: &str| WatchConditionView {
        key: text.into(),
        text: text.into(),
        label: text.into(),
        ..Default::default()
    };
    let mut check = OwedView::new(
        OwedKind::Check,
        OwedState::Waiting,
        "Chat topic sweep and queue run on the Worker crons. STEPS: 1. post three 50+ char messages in one channel of a brand with topics 2. after the next :07/:22/:37/:52, entity_topics rows exist for the brand and the queue table is empty again 3. the Worker log shows one sweep and no retries",
    );
    check.stage = Some(VerifyStage::Staging);
    let mut step = OwedView::new(
        OwedKind::Step,
        OwedState::Due,
        "confirm prod logs, then open the PR retiring the old path",
    );
    step.by = Some(format!("row-{index}"));
    step.due_at = Some("11:36".into());
    let mut gate = OwedView::new(
        OwedKind::Gate,
        OwedState::Waiting,
        "prod secret missing from the vault the worker reads",
    );
    gate.conditions = vec![waits("#3806 in production")];
    BoardRow {
        key: format!("row-{index}"),
        slug: format!("eng-{index}-session-refresh"),
        title: format!(
            "{} {index} so an expired token is renewed once per tab and the retry queue drains in order",
            TITLES[index % TITLES.len()]
        ),
        branch: format!("feature/eng-{index}"),
        path: format!("/very/long/path/to/the/worktrees/eng-{index}-session-refresh"),
        issue_id: Some(format!("ENG-{index}")),
        issue_status: Some("In Progress".into()),
        needs_attention: index.is_multiple_of(5),
        work: Some(WorkPresentation {
            record: Some(WorkStatusRecord {
                risk: Some(WorkRisk::Low),
                note: Some(NOTE.into()),
                ..WorkStatusRecord::new(WorkState::Ready, "2026-10-09T00:00:00Z")
            }),
            effective_state: Some(WorkState::Ready),
            age: Some("2h".into()),
            ..Default::default()
        }),
        git: GitPresentation {
            tracked_changes: Some(1),
            untracked_files: Some(0),
            upstream: Some(format!("origin/feature/eng-{index}")),
            ahead: Some(2),
            behind: Some(0),
            base_ahead: Some(3),
            base_behind: Some(1),
            diff: Some(DiffStat {
                files: 12,
                added: 340,
                removed: 87,
            }),
            base_conflicts: Some(vec!["src/login.rs".into(), "src/session/refresh.rs".into()]),
            ..Default::default()
        },
        pr: Some(PrPresentation {
            number: Some(3000 + index as u64),
            state: Some("OPEN".into()),
            checks: CheckState::Fail,
            failed_checks: vec!["lint".into(), "e2e (chromium)".into()],
            comments: (0..4)
                .map(|comment| PrCommentView {
                    author: format!("reviewer-{comment}"),
                    body: "Please add a test for the path where the token expires while two tabs are open; the queue ordering is not covered and I could not convince myself the retry is idempotent.".into(),
                    age: Some("3h".into()),
                })
                .collect(),
            unresolved_threads: 2,
            ..Default::default()
        }),
        babysat: index.is_multiple_of(3),
        detail_groups: vec![
            group("branch", &["feature/eng-12", "main"]),
            group("issue", &[]),
            group("pr", &[]),
            group("claude", &[]),
            group("git", &[]),
        ],
        sessions: vec![SessionView {
            id: format!("session-{index}"),
            harness: "Claude".into(),
            name: "main".into(),
            state: "idle".into(),
            live: true,
            summary: Some("Renewal now happens in the tab's shared worker; the request interceptor waits on one promise and replays in arrival order. Remaining: the provider's own expiry cannot be forced locally.".into()),
            output: (0..40).map(|line| format!("output line {line} of the session transcript")).collect(),
            ..Default::default()
        }],
        owes: vec![step, gate, check],
        watches: vec![WatchView {
            id: "tell44".into(),
            by: "human".into(),
            conditions: vec![waits("in production")],
            actions: vec![WatchActionKind::Notify],
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// A fleet of `rows` worktrees in the inbox, two named sections, the
/// Landed block and a folded named section, with full activity and attention feeds.
pub fn busy_board(rows: usize) -> Board {
    let mut board = Board {
        rows: (0..rows).map(busy_row).collect(),
        display: DisplayPolicy {
            primary_harness: "Claude".into(),
            automations: true,
            ..Default::default()
        },
        activity: (0..500)
            .map(|index| ActivityLine {
                id: None,
                at_ms: 1_800_000_000_000 + index * 1000,
                level: "info".into(),
                channel: "activity".into(),
                source: format!("eng-{}-session-refresh", index % 40),
                text:
                    "checks passed; review requested from the configured bot and one human reviewer"
                        .into(),
                event: None,
                folded: 0,
            })
            .collect(),
        attention: (0..200)
            .map(|index| {
                // Every structured kind, so a populated board carries each
                // across the socket.
                let event = match index % 4 {
                    0 => wt_core::feed::FeedEvent::Status {
                        state: wt_core::WorkState::Ready,
                        risk: Some(wt_core::WorkRisk::Medium),
                        blocked_on: Some("API deploy 4.2".into()),
                        checks: vec![wt_core::feed::OwedCheckLine {
                            stage: "staging".into(),
                            headline: "the retry fires on a failed webhook".into(),
                        }],
                        note: Some(
                            "the staging check is due and the gate it waited for has cleared"
                                .into(),
                        ),
                    },
                    1 => wt_core::feed::FeedEvent::Action {
                        outcome: wt_core::feed::ActionOutcome::Conflict,
                        label: wt_core::feed::CONFLICT_LABEL.into(),
                        worktree: format!("eng-{}-session-refresh", index % 40),
                        name: "Restack stack".into(),
                        detail: Some("a conflict; handed to its agent".into()),
                    },
                    2 => wt_core::feed::FeedEvent::Moved {
                        section: Some("Review".into()),
                    },
                    _ => wt_core::feed::FeedEvent::notice(
                        "WARN",
                        "Deploy probe for staging is failing: exit 1",
                    ),
                };
                AttentionLine::of(
                    1_800_000_000_000 + index * 1000,
                    format!("eng-{}-session-refresh", index % 40),
                    event,
                )
            })
            .collect(),
        ..Default::default()
    };
    let cuts = [
        0,
        rows * 3 / 10,
        rows * 5 / 10,
        rows * 7 / 10,
        rows * 9 / 10,
        rows,
    ];
    let keys = [INBOX_SECTION, "Auth", "Importer", LANDED_SECTION, "Parked"];
    for (section, key) in keys.into_iter().enumerate() {
        board.sections.push(BoardSection {
            key: key.into(),
            title: key.trim_start_matches('\0').into(),
            folded: key == "Parked",
            rows: (cuts[section]..cuts[section + 1]).collect(),
        });
    }
    for &row in &board.sections[3].rows {
        board.rows[row].git.landed_on = Some(crate::LandingKind::Base);
        board.rows[row].owed_phase = Some(wt_core::OwedPhase::Waiting);
    }
    board
}
