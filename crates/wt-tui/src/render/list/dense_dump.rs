//! A dense synthetic board for looking at the list in a real terminal:
//! every badge combination, deep and fanned stacks, long titles, remote,
//! babysat, gated and blocked rows. ANSI renders land in WT_DENSE_DUMP.
//! cargo test -p wt-tui dense_board_dump -- --ignored

use ratatui::{
    Terminal,
    backend::TestBackend,
    style::{Color, Modifier},
};
use wt_core::WorkState;

use crate::{
    Board, BoardRow, BoardSection, CheckState, GitPresentation, LiveSlotView, MergeQueueView,
    Model, PrPresentation, ReviewBotView, ReviewState, SessionView, WorkPresentation,
};

fn row(key: &str, id: &str, title: &str) -> BoardRow {
    BoardRow {
        key: key.into(),
        slug: key.into(),
        title: title.into(),
        // The alphabet has no 0 or 1.
        id: wt_core::WorktreeId::parse(&id.replace('1', "9").replace('0', "8")),
        git: GitPresentation {
            tracked_changes: Some(0),
            untracked_files: Some(0),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn state(mut r: BoardRow, s: WorkState) -> BoardRow {
    r.work = Some(WorkPresentation {
        effective_state: Some(s),
        ..Default::default()
    });
    r
}

fn pr(mut r: BoardRow, checks: CheckState, review: ReviewState, draft: bool) -> BoardRow {
    r.pr = Some(PrPresentation {
        number: Some(4000 + r.key.len() as u64),
        state: Some("OPEN".into()),
        draft,
        checks,
        review,
        ..Default::default()
    });
    r
}

fn session(mut r: BoardRow, word: &str) -> BoardRow {
    r.sessions.push(SessionView {
        id: format!("{}-s", r.key),
        harness: "Claude".into(),
        state: word.into(),
        live: true,
        ..Default::default()
    });
    r.live_sessions.push(LiveSlotView {
        harness: "Claude".into(),
        state: word.into(),
    });
    r
}

fn dirty(mut r: BoardRow) -> BoardRow {
    r.git.tracked_changes = Some(3);
    r
}

pub(crate) fn board() -> Board {
    let mut rows = Vec::new();
    let mut sections = Vec::new();
    let mut push = |section: &mut Vec<usize>, r: BoardRow| {
        section.push(rows.len());
        rows.push(r);
    };
    let mut inbox = Vec::new();
    push(
        &mut inbox,
        session(
            dirty(state(
                row("a1", "A1", "Plain row with a session working on it"),
                WorkState::Working,
            )),
            "working",
        ),
    );
    push(
        &mut inbox,
        state(
            row(
                "a2",
                "A2",
                "A title far too long to fit in any list pane at any of the sizes people actually use",
            ),
            WorkState::Todo,
        ),
    );
    let mut split = state(
        row("a3", "A3", "Split child scopes the brand lookup"),
        WorkState::Review,
    );
    split.split_parent_section = Some("Hold: Verify on Dev".into());
    split.stack_parent = Some("h1".into());
    push(
        &mut inbox,
        pr(
            session(split, "waiting"),
            CheckState::Pending,
            ReviewState::Pending,
            false,
        ),
    );
    let mut remote = state(
        row("box/a4", "", "Remote row on the build box"),
        WorkState::Working,
    );
    remote.host = Some("box".into());
    remote.hosted_id = wt_core::HostedWorktreeId::parse("C7@box");
    push(&mut inbox, session(remote, "working"));
    let mut babysat = state(
        row("a5", "A5", "Babysat row driving its own merge"),
        WorkState::Ready,
    );
    babysat.babysat = true;
    push(
        &mut inbox,
        pr(
            session(babysat, "working"),
            CheckState::Pass,
            ReviewState::Approved,
            false,
        ),
    );
    sections.push(BoardSection {
        key: crate::model::INBOX_SECTION.into(),
        title: "Inbox".into(),
        folded: false,
        rows: inbox,
    });

    let mut active = Vec::new();
    let mut gated = state(
        row("b1", "B1", "Gated ready row waiting on the mobile release"),
        WorkState::Ready,
    );
    gated.work.as_mut().unwrap().blocked = true;
    push(
        &mut active,
        pr(gated, CheckState::Pass, ReviewState::Approved, false),
    );
    let mut queued = state(row("b2", "B2", "Merge-queued row"), WorkState::Ready);
    queued = pr(queued, CheckState::Pass, ReviewState::Approved, false);
    queued.pr.as_mut().unwrap().merge_queue = Some(MergeQueueView {
        position: 2,
        state: "QUEUED".into(),
    });
    push(&mut active, queued);
    let mut every = dirty(session(
        state(
            row(
                "b3",
                "B3",
                "Every badge at once: dirty, rebase conflict, dev server, bot, review, PR, checks",
            ),
            WorkState::NeedsHuman,
        ),
        "asking",
    ));
    every.git.base_conflicts = Some(vec!["notes.md".into()]);
    every.environment_live = true;
    every.action_running = true;
    every = pr(
        every,
        CheckState::Fail,
        ReviewState::ChangesRequested,
        false,
    );
    every.pr.as_mut().unwrap().review_bot = Some(ReviewBotView {
        state: "unresolved".into(),
        unresolved: 3,
        stale: false,
    });
    push(&mut active, every);
    push(
        &mut active,
        pr(
            state(
                row("b4", "B4", "Draft PR, checks pending"),
                WorkState::Working,
            ),
            CheckState::Pending,
            ReviewState::None,
            true,
        ),
    );
    push(
        &mut active,
        pr(
            state(
                row("b5", "B5", "Needs testing with a passing PR"),
                WorkState::NeedsTesting,
            ),
            CheckState::Pass,
            ReviewState::Unrequested,
            false,
        ),
    );
    push(
        &mut active,
        dirty(state(
            row("b6", "B6", "Dirty, no PR yet"),
            WorkState::Working,
        )),
    );
    // A deep chain and a fan, drawn leaf first as the layout draws them.
    for (key, id, title, prefix, lane, s) in [
        (
            "c1",
            "C1",
            "Chain root lays the schema",
            "┌",
            0u8,
            WorkState::Ready,
        ),
        (
            "c2",
            "C2",
            "Chain middle adds the reader with a longer title than most",
            "├",
            0,
            WorkState::Ready,
        ),
        (
            "c3",
            "C3",
            "Chain third adds the writer",
            "│└",
            0,
            WorkState::Review,
        ),
        (
            "c4",
            "C4",
            "Chain sibling wires the cache",
            "└",
            0,
            WorkState::Working,
        ),
        (
            "f1",
            "F1",
            "Fan root extracts the client",
            "┌",
            0,
            WorkState::Ready,
        ),
        (
            "f2",
            "F2",
            "Fan left adds the writer",
            "├",
            1,
            WorkState::Review,
        ),
        ("f4", "F4", "Fan left child", "││└", 1, WorkState::Todo),
        (
            "f5",
            "F5",
            "Fan left grandchild goes deep",
            "│ └",
            1,
            WorkState::Todo,
        ),
        (
            "f3",
            "F3",
            "Fan right adds the reporter",
            "└",
            2,
            WorkState::Working,
        ),
    ] {
        let mut r = pr(
            state(row(key, id, title), s),
            CheckState::Pass,
            ReviewState::Pending,
            false,
        );
        r.stack_prefix = prefix.into();
        r.stack_lane = lane;
        push(&mut active, r);
    }
    sections.push(BoardSection {
        key: "Active".into(),
        title: "Active".into(),
        folded: false,
        rows: active,
    });

    let mut statuses = Vec::new();
    for (i, s) in [
        WorkState::Todo,
        WorkState::Working,
        WorkState::Review,
        WorkState::NeedsTesting,
        WorkState::NeedsHuman,
        WorkState::Ready,
        WorkState::Verified,
        WorkState::Dropped,
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("S{i}");
        push(
            &mut statuses,
            state(
                row(
                    &format!("s{i}"),
                    &id,
                    &format!("Status sample: {}", s.as_str()),
                ),
                s,
            ),
        );
    }
    sections.push(BoardSection {
        key: "Statuses".into(),
        title: "Statuses".into(),
        folded: false,
        rows: statuses,
    });

    let mut folded = Vec::new();
    for i in 0..6 {
        let s = [WorkState::Working, WorkState::Ready, WorkState::NeedsHuman][i % 3];
        let mut r = pr(
            state(row(&format!("d{i}"), &format!("D{i}"), "Folded member"), s),
            if i == 2 {
                CheckState::Fail
            } else {
                CheckState::Pass
            },
            ReviewState::None,
            false,
        );
        if i == 4 {
            r.git.base_conflicts = Some(vec!["x".into()]);
        }
        push(&mut folded, r);
    }
    sections.push(BoardSection {
        key: "Later this week".into(),
        title: "Later this week".into(),
        folded: true,
        rows: folded,
    });
    sections.push(BoardSection {
        key: "Empty shelf".into(),
        title: "Empty shelf".into(),
        folded: false,
        rows: Vec::new(),
    });

    let mut hold = Vec::new();
    let mut parent = pr(
        state(
            row("h1", "H1", "Split parent finishes the gate"),
            WorkState::NeedsTesting,
        ),
        CheckState::Pass,
        ReviewState::Approved,
        false,
    );
    parent.stack_prefix = String::new();
    push(&mut hold, parent);
    sections.push(BoardSection {
        key: "Hold: Verify on Dev".into(),
        title: "Hold: Verify on Dev".into(),
        folded: false,
        rows: hold,
    });

    let mut landed = Vec::new();
    for (i, (phase, block, title)) in [
        (
            wt_core::OwedPhase::Due,
            crate::OwedBlock::Due,
            "Landed work whose proof lives in staging",
        ),
        (
            wt_core::OwedPhase::Waiting,
            crate::OwedBlock::WaitingProduction,
            "Landed, waiting for production",
        ),
        (
            wt_core::OwedPhase::Waiting,
            crate::OwedBlock::WaitingOther,
            "Landed, waiting on other work with a long title",
        ),
        (
            wt_core::OwedPhase::Done,
            crate::OwedBlock::Done,
            "Landed and done",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut r = state(
            row(&format!("l{i}"), &format!("L{i}"), title),
            WorkState::Ready,
        );
        r.git.landed_on = Some(crate::LandingKind::Base);
        r.owed_phase = Some(phase);
        r.owed_block = Some(block);
        if i == 0 {
            let mut item =
                crate::OwedView::new(wt_core::OwedKind::Check, wt_core::OwedState::Due, "x");
            item.stage = Some(wt_core::VerifyStage::Staging);
            r.owes.push(item);
        }
        if i == 3 {
            r = dirty(r);
        }
        push(&mut landed, r);
    }
    sections.push(BoardSection {
        key: crate::LANDED_SECTION.into(),
        title: crate::LANDED_TITLE.into(),
        folded: false,
        rows: landed,
    });
    crate::cleanup::sessions_read(Board {
        rows,
        sections,
        ..Default::default()
    })
}

fn sgr(color: Color, background: bool) -> String {
    let base = if background { 48 } else { 38 };
    match color {
        Color::Rgb(r, g, b) => format!("\x1b[{base};2;{r};{g};{b}m"),
        Color::Indexed(i) => format!("\x1b[{base};5;{i}m"),
        Color::Reset => format!("\x1b[{}m", base + 1),
        _ => String::new(),
    }
}

pub(crate) fn ansi(model: &mut Model, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| crate::render::render(frame, model))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    let mut out = String::from("\x1b[?25l\x1b[H\x1b[2J");
    for y in 0..height {
        let mut skip = 0;
        out.push_str(&format!("\x1b[{};1H", y + 1));
        for x in 0..width {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let cell = &buffer[(x, y)];
            out.push_str("\x1b[0m");
            out.push_str(&sgr(cell.fg, false));
            out.push_str(&sgr(cell.bg, true));
            if cell.modifier.contains(Modifier::BOLD) {
                out.push_str("\x1b[1m");
            }
            if cell.modifier.contains(Modifier::CROSSED_OUT) {
                out.push_str("\x1b[9m");
            }
            if cell.modifier.contains(Modifier::REVERSED) {
                out.push_str("\x1b[7m");
            }
            let symbol = cell.symbol();
            skip = unicode_width::UnicodeWidthStr::width(symbol).saturating_sub(1);
            out.push_str(symbol);
        }
    }
    out.push_str("\x1b[0m");
    out
}

#[test]
#[ignore = "writes renders for review"]
fn dense_board_dump() {
    let dir = std::env::var("WT_DENSE_DUMP").unwrap_or_else(|_| "/tmp/wt-dense".into());
    std::fs::create_dir_all(&dir).unwrap();
    for (width, height) in [(150, 45), (120, 40), (100, 30), (80, 24)] {
        for selected in [0usize, 7] {
            let mut model = Model::default();
            model.apply(wt_runtime::SourceSnapshot::test_live(
                Some(board()),
                wt_runtime::SourceState::Ready,
                wt_core::Domain::Git,
            ));
            model.selected = Some(selected);
            std::fs::write(
                format!("{dir}/{width}x{height}-{selected}.ans"),
                ansi(&mut model, width, height),
            )
            .unwrap();
        }
    }
}

/// Renders the history page and the attention feed with rows that have
/// IDs beside rows that do not, to ANSI in WT_GLYPH_DUMP, for a look in
/// a real terminal: `cargo test -p wt-tui glyph_width_dump -- --ignored`.
#[test]
#[ignore = "writes renders for review"]
fn glyph_width_dump() {
    let dir = std::env::var("WT_GLYPH_DUMP").unwrap_or_else(|_| "/tmp/wt-glyph".into());
    std::fs::create_dir_all(&dir).unwrap();
    let removed = |slug: &str, id: Option<&str>, day: &str, git: &str| crate::RemovedHistoryRow {
        key: slug.into(),
        slug: slug.into(),
        title: format!("Removed {slug}"),
        id: id.and_then(wt_core::WorktreeId::parse),
        day_label: Some(day.into()),
        age: Some("2d".into()),
        git_state: Some(git.into()),
        work_state: Some("ready".into()),
        ..Default::default()
    };
    let mut board = board();
    let mut remote = removed("on-the-box", None, "today", "merged");
    remote.host = Some("box".into());
    remote.hosted_id = wt_core::HostedWorktreeId::parse("C8@box");
    board.removed_history.rows = vec![
        removed("kept-its-id", Some("C4"), "today", "merged"),
        remote,
        removed("before-ids", None, "today", "merged"),
        removed("another-id", Some("C5"), "today", "clean"),
        removed("older-no-id", None, "yesterday", "clean"),
        removed("dropped-id", Some("C6"), "yesterday", "dirty"),
    ];
    let attention = |at: u64, source: &str, id: Option<&str>, level: &str, text: &str| {
        let mut line = crate::AttentionLine::from_text(at, source, level, text);
        line.id = id.and_then(wt_core::WorktreeId::parse);
        line
    };
    let status = |at: u64, id: &str, state: WorkState, note: Option<&str>| {
        let mut line = crate::AttentionLine::of(
            at,
            id.to_ascii_lowercase(),
            wt_core::feed::FeedEvent::Status {
                state,
                risk: None,
                blocked_on: None,
                checks: Vec::new(),
                note: note.map(Into::into),
            },
        );
        line.id = wt_core::WorktreeId::parse(id);
        line
    };
    let event = |at: u64, source: &str, id: Option<&str>, event| {
        let mut line = crate::AttentionLine::of(at, source, event);
        line.id = id.and_then(wt_core::WorktreeId::parse);
        line
    };
    board.attention = vec![
        status(
            500,
            "JB",
            WorkState::NeedsHuman,
            Some("which deploy window?"),
        ),
        status(510, "C3", WorkState::NeedsTesting, None),
        status(520, "HT", WorkState::Review, None),
        status(530, "D4", WorkState::Working, None),
        status(540, "E5", WorkState::Todo, None),
        status(550, "F6", WorkState::Verified, Some("checked on staging")),
        status(560, "G7", WorkState::Dropped, None),
        event(570, "wt", None, wt_core::feed::FeedEvent::ManagerWaiting),
        event(
            580,
            "h8",
            Some("H8"),
            wt_core::feed::FeedEvent::PromptUnconfirmed {
                slug: "h8".into(),
                prompt: wt_core::feed::Prompt::Check {
                    stage: "staging".into(),
                },
            },
        ),
        event(
            590,
            "j9",
            Some("J9"),
            wt_core::feed::FeedEvent::Moved {
                section: Some("Review".into()),
            },
        ),
        event(600, "k2", Some("K2"), wt_core::feed::FeedEvent::Removed),
        event(
            610,
            "l3",
            Some("L3"),
            wt_core::feed::FeedEvent::Status {
                state: WorkState::Ready,
                risk: Some(wt_core::WorkRisk::High),
                blocked_on: None,
                checks: vec![wt_core::feed::OwedCheckLine {
                    stage: "production".into(),
                    headline: "the probe answers".into(),
                }],
                note: Some("ships the cutover".into()),
            },
        ),
        attention(
            620,
            "m4",
            Some("M4"),
            "ERROR",
            "action failed: restack conflict",
        ),
        attention(
            630,
            "config",
            None,
            "WARN",
            "config warning: unknown key ui.foo",
        ),
        attention(
            900,
            "a1",
            Some("A2"),
            "ERROR",
            "action failed: restack conflict",
        ),
        attention(1_000, "a1", Some("A2"), "INFO", "ready: risk low"),
        attention(
            2_000,
            "service",
            None,
            "WARN",
            "service restarted after an update",
        ),
        attention(
            3_000,
            "b6",
            Some("B6"),
            "ERROR",
            "action failed: restack conflict",
        ),
        attention(4_000, "nowhere", None, "INFO", "a line about no worktree"),
        attention(
            5_000,
            "a1",
            Some("A2"),
            "ERROR",
            "action failed: the restack stopped on a conflict in crates/wt-tui/src/feed_lines.rs and handed it to the agent to resolve",
        ),
        attention(6_000, "c3", Some("C3"), "INFO", "ready: risk medium"),
    ];
    board.attention_seen_ms = 1_500;
    board.local_times = board
        .attention
        .iter()
        .map(|line| line.at_ms)
        .chain([1_500])
        .map(|at| (at, "02:29PM".to_owned()))
        .collect();
    let said =
        |at_ms: u64, source: &str, id: Option<&str>, level: &str, text: &str| crate::ActivityLine {
            at_ms,
            level: level.into(),
            channel: "activity".into(),
            source: source.into(),
            id: id.and_then(wt_core::WorktreeId::parse),
            text: text.into(),
            ..Default::default()
        };
    board.activity = vec![
        said(100, "c3", Some("C3"), "INFO", "status working"),
        said(
            200,
            "a1",
            Some("A2"),
            "INFO",
            "status working: wiring the feed mark",
        ),
        said(300, "origin", None, "INFO", "fetched origin"),
        said(400, "b6", Some("B6"), "WARN", "slow refresh"),
        said(500, "a1", Some("A2"), "INFO", "action succeeded: restack"),
        said(600, "d4", Some("D4"), "INFO", "status review"),
        said(
            700,
            "a1",
            Some("A2"),
            "ERROR",
            "action failed: the restack stopped on a conflict and handed it to the agent",
        ),
    ];
    let mut model = crate::Model::default();
    model.apply(wt_runtime::SourceSnapshot::test_live(
        Some(board),
        wt_runtime::SourceState::Ready,
        wt_core::Domain::Git,
    ));
    model.selected = Some(0);
    for (width, height) in [(150, 45), (80, 24)] {
        model.history.active = false;
        std::fs::write(
            format!("{dir}/board-{width}x{height}.ans"),
            ansi(&mut model, width, height),
        )
        .unwrap();
        model.output.toggle_feed();
        std::fs::write(
            format!("{dir}/activity-{width}x{height}.ans"),
            ansi(&mut model, width, height),
        )
        .unwrap();
        model.output.toggle_feed();
        // `x` pending: the watermark is a stamp with no label yet.
        let settled = std::sync::Arc::clone(&model.board);
        std::sync::Arc::make_mut(&mut model.board).attention_seen_ms = 5_500;
        std::fs::write(
            format!("{dir}/seen-pending-{width}x{height}.ans"),
            ansi(&mut model, width, height),
        )
        .unwrap();
        model.board = settled;
        model.history.active = true;
        model.history.selected = 1;
        std::fs::write(
            format!("{dir}/history-{width}x{height}.ans"),
            ansi(&mut model, width, height),
        )
        .unwrap();
    }
}
