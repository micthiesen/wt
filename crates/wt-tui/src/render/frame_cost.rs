//! Frame cost over a board the size of a busy fleet. The ignored test prints
//! what one cursor step costs; run it with
//! `cargo test -p wt-tui --release frame_cost -- --ignored --nocapture`.

use wt_core::{OwedKind, OwedState, VerifyStage, WorkRisk, WorkState, WorkStatusRecord};

use crate::{
    ActivityLine, AttentionLine, Board, BoardRow, BoardSection, CheckState, DiffStat,
    DisplayPolicy, GitPresentation, LANDED_SECTION, OwedView, PrCommentView, PrPresentation,
    PreparedDetailGroup, SessionView, WatchActionKind, WatchConditionView, WatchView,
    WorkPresentation, model::INBOX_SECTION,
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
#[cfg(test)]
pub(crate) fn busy_model(rows: usize) -> crate::Model {
    let mut model = crate::Model {
        board: std::sync::Arc::new(busy_board(rows)),
        ..crate::Model::default()
    };
    model.rebuild_items();
    model.selected = Some(0);
    model
}

/// The board [`busy_model`] shows.
pub(crate) fn busy_board(rows: usize) -> Board {
    let mut board = Board {
        rows: (0..rows).map(busy_row).collect(),
        display: DisplayPolicy {
            primary_harness: "Claude".into(),
            automations: true,
            ..Default::default()
        },
        activity: (0..500)
            .map(|index| ActivityLine {
                number: None,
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

#[cfg(test)]
mod cost {
    use std::time::{Duration, Instant};

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect};

    use super::busy_model;

    /// A real backend over a byte sink, so the cost includes the cell diff and
    /// the escape sequences a terminal would receive.
    fn terminal(width: u16, height: u16) -> (Terminal<CrosstermBackend<Sink>>, Sink) {
        let sink = Sink::default();
        let terminal = Terminal::with_options(
            CrosstermBackend::new(sink.clone()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
            },
        )
        .unwrap();
        (terminal, sink)
    }

    #[derive(Clone, Default)]
    struct Sink(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn percentile(samples: &mut [Duration], percent: usize) -> Duration {
        samples.sort();
        samples[(samples.len() * percent / 100).min(samples.len() - 1)]
    }

    #[test]
    #[ignore = "prints timings; not an assertion"]
    fn frame_cost_of_holding_a_movement_key() {
        for rows in [60, 150] {
            let mut model = busy_model(rows);
            let (mut terminal, sink) = terminal(200, 60);
            let down = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
            let up = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE);
            terminal
                .draw(|frame| crate::render::render(frame, &mut model))
                .unwrap();
            let (mut input, mut draw, mut bytes) = (Vec::new(), Vec::new(), Vec::new());
            let stops = model.item_count();
            for step in 0..stops * 4 {
                let key = if (step / stops).is_multiple_of(2) {
                    down
                } else {
                    up
                };
                let start = Instant::now();
                model.input(key, 56);
                input.push(start.elapsed());
                sink.0.borrow_mut().clear();
                let start = Instant::now();
                terminal
                    .draw(|frame| crate::render::render(frame, &mut model))
                    .unwrap();
                draw.push(start.elapsed());
                bytes.push(sink.0.borrow().len());
            }
            let moved = |from: usize| -> Vec<Duration> {
                draw.iter()
                    .zip(&bytes)
                    .filter(|(_, bytes)| (**bytes >= 3000) == (from > 0))
                    .map(|(time, _)| *time)
                    .collect()
            };
            let (mut small, mut large) = (moved(0), moved(1));
            println!(
                "  frames under 3000 bytes: {} p50 {:?} p90 {:?}; larger: {} p50 {:?} p90 {:?}",
                small.len(),
                percentile(&mut small, 50),
                percentile(&mut small, 90),
                large.len(),
                percentile(&mut large, 50),
                percentile(&mut large, 90),
            );
            let total: Duration = draw.iter().sum();
            bytes.sort_unstable();
            println!(
                "{rows} rows: {} keys; input p50 {:?} max {:?}; frame p50 {:?} p90 {:?} max {:?} mean {:?}; bytes p50 {} max {}",
                draw.len(),
                percentile(&mut input, 50),
                percentile(&mut input, 100),
                percentile(&mut draw, 50),
                percentile(&mut draw, 90),
                percentile(&mut draw, 100),
                total / draw.len() as u32,
                bytes[bytes.len() / 2],
                bytes[bytes.len() - 1],
            );
            let mut panes = [
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ];
            let mut test = Terminal::new(ratatui::backend::TestBackend::new(200, 60)).unwrap();
            for _ in 0..200 {
                model.input(down, 56);
                test.draw(|frame| {
                    let layout = crate::render::panes(frame.area(), false);
                    let start = Instant::now();
                    crate::render::list::render(frame, &mut model, layout.list);
                    panes[0].push(start.elapsed());
                    let start = Instant::now();
                    crate::render::details::render(frame, &mut model, layout.details);
                    panes[1].push(start.elapsed());
                    let start = Instant::now();
                    let _ = model.output_view(
                        layout.activity.height.saturating_sub(2) as usize,
                        layout.activity.width.saturating_sub(2) as usize,
                    );
                    panes[2].push(start.elapsed());
                    let start = Instant::now();
                    crate::render::header(frame, &model, layout.header);
                    panes[3].push(start.elapsed());
                    let start = Instant::now();
                    crate::render::footer(frame, &model, layout.footer);
                    panes[4].push(start.elapsed());
                    let start = Instant::now();
                    crate::render::overlays::render(frame, &mut model, frame.area());
                    panes[5].push(start.elapsed());
                })
                .unwrap();
                let start = Instant::now();
                test.draw(|frame| crate::render::render(frame, &mut model))
                    .unwrap();
                panes[6].push(start.elapsed());
            }
            println!(
                "  list p50 {:?}; details p50 {:?}; activity p50 {:?}; header {:?}; footer {:?}; overlays {:?}; whole frame on a test backend {:?}",
                percentile(&mut panes[0], 50),
                percentile(&mut panes[1], 50),
                percentile(&mut panes[2], 50),
                percentile(&mut panes[3], 50),
                percentile(&mut panes[4], 50),
                percentile(&mut panes[5], 50),
                percentile(&mut panes[6], 50),
            );
        }
    }

    /// This thread's CPU time: what a frame costs, without the waits a
    /// loaded machine adds to wall time.
    fn cpu() -> Duration {
        let mut spec = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `spec` is a valid, writable timespec for the call.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut spec) };
        Duration::new(spec.tv_sec as u64, spec.tv_nsec as u32)
    }

    /// What each pane costs, the Landed block's pane and both feeds
    /// included, in CPU time.
    #[test]
    #[ignore = "prints timings; not an assertion"]
    fn frame_cost_by_pane() {
        let mut model = busy_model(150);
        let mut test = Terminal::new(ratatui::backend::TestBackend::new(200, 60)).unwrap();
        let mut time = |model: &mut crate::Model, what: &str, pane: u8| {
            let mut samples = Vec::new();
            for _ in 0..300 {
                test.draw(|frame| {
                    let layout = crate::render::panes(frame.area(), false);
                    let start = cpu();
                    match pane {
                        0 => crate::render::list::render(frame, model, layout.list),
                        1 => crate::render::details::render(frame, model, layout.details),
                        2 => {
                            let _ = model.output_view(
                                layout.activity.height.saturating_sub(2) as usize,
                                layout.activity.width.saturating_sub(2) as usize,
                            );
                        }
                        _ => crate::render::render(frame, model),
                    }
                    samples.push(cpu() - start);
                })
                .unwrap();
            }
            let min = *samples.iter().min().unwrap();
            println!("{what}: min {min:?} p50 {:?}", percentile(&mut samples, 50));
        };
        // Folded, so its header is a stop and its pane can be drawn.
        std::sync::Arc::make_mut(&mut model.board).sections[3].folded = true;
        model.rebuild_items();
        model.selected = Some(5);
        time(&mut model, "list", 0);
        time(&mut model, "details of a row", 1);
        time(&mut model, "whole frame on a row", 3);
        for position in 0..model.item_count() {
            if let Some(crate::model::VisualItem::Section(index)) = model.item(position) {
                model.selected = Some(position);
                let name = format!("details of {:?}", model.board.sections[index].title);
                time(&mut model, &name, 1);
            }
        }
        model.selected = Some(5);
        time(&mut model, "attention feed", 2);
        model.output.target = crate::output::OutputTarget::Activity;
        time(&mut model, "activity feed", 2);
        time(&mut model, "whole frame with the activity feed", 3);
    }

    /// Where the bytes of a board frame over the service socket go.
    #[test]
    #[ignore = "prints sizes; not an assertion"]
    fn board_size_by_field() {
        fn largest(value: &serde_json::Value) -> Vec<(String, usize)> {
            let mut fields: Vec<(String, usize)> = value
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), serde_json::to_vec(value).unwrap().len()))
                .collect();
            fields.sort_by_key(|field| std::cmp::Reverse(field.1));
            fields.truncate(8);
            fields
        }
        for rows in [20, 150] {
            let board = super::busy_board(rows);
            let value = serde_json::to_value(&board).unwrap();
            println!(
                "{rows} rows: {} bytes; {:?}",
                value.to_string().len(),
                largest(&value)
            );
            println!(
                "  one row: {:?}",
                largest(&serde_json::to_value(&board.rows[0]).unwrap())
            );
        }
    }
}
