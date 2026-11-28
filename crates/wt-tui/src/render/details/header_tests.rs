//! Folded section headers: fixtures at realistic sizes, and how their
//! details pane reads.

use std::sync::Arc;

use ratatui::{Terminal, backend::TestBackend};
use wt_core::{OwedKind, OwedPhase, OwedState, VerifyStage, WorkRisk, WorkStatusRecord};

use super::*;
use crate::{
    Board, BusyView, GitPresentation, LandingKind, OwedBlock, RemovalView, WorkPresentation,
};
use ratatui::style::Modifier;

fn work(state: WorkState, note: Option<&str>) -> WorkPresentation {
    WorkPresentation {
        record: Some(WorkStatusRecord {
            note: note.map(Into::into),
            ..WorkStatusRecord::new(state, "2026-10-09T00:00:00Z")
        }),
        effective_state: Some(state),
        age: Some("2h".into()),
        ..Default::default()
    }
}

fn base(slug: &str, title: &str) -> BoardRow {
    BoardRow {
        key: slug.into(),
        slug: slug.into(),
        title: title.into(),
        git: GitPresentation {
            tracked_changes: Some(0),
            untracked_files: Some(0),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn owed(kind: OwedKind, state: OwedState, stage: Option<VerifyStage>, headline: &str) -> OwedView {
    let mut item = OwedView::new(kind, state, headline);
    item.stage = stage;
    item.headline = headline.into();
    item
}

const LONG_NOTE: &str = "Moves the import preview behind the new flag and drops the old path. REVERT: safe IF WRONG: the preview pane shows a blank card for CSV imports with more than 200 rows UNTESTED: Safari";

fn landed_row(slug: &str, title: &str, block: OwedBlock, owes: Vec<OwedView>) -> BoardRow {
    let phase = match block {
        OwedBlock::Due => OwedPhase::Due,
        OwedBlock::Done => OwedPhase::Done,
        _ => OwedPhase::Waiting,
    };
    let mut row = base(slug, title);
    row.git.landed_on = Some(LandingKind::Base);
    row.owed_phase = Some(phase);
    row.owed_block = Some(block);
    row.owes = owes;
    row.work = Some(work(WorkState::Ready, Some(LONG_NOTE)));
    row
}

/// Seventeen landed rows: due on each stage (one overdue), a due step,
/// rows waiting on staging, production, a time and other work, rows on
/// their way out, a failed removal, and rows that owe nothing.
pub(super) fn landed_rows() -> Vec<BoardRow> {
    use crate::OwedBlock::*;
    let check = |stage, state, text: &str| owed(OwedKind::Check, state, Some(stage), text);
    let step = |state, text: &str| owed(OwedKind::Step, state, None, text);
    let mut overdue = check(
        VerifyStage::Production,
        OwedState::Due,
        "Open /health on api-prod and confirm the add-on route answers 200",
    );
    overdue.overdue = true;
    let mut due_step = step(
        OwedState::Due,
        "confirm prod logs, then open the PR retiring the old import path",
    );
    due_step.due_at_ms = Some(1_000);
    let mut timed = step(OwedState::Waiting, "rerun the renewal check");
    timed.next_at_ms = Some(2_000);
    let mut other = step(OwedState::Waiting, "rebase the follow-up");
    other.conditions = vec![WatchConditionView {
        label: "u-work merged".into(),
        key: "u-work".into(),
        text: "u-work merged".into(),
        state: WatchTruth::NotYet,
        ..Default::default()
    }];
    let mut rows = vec![
        landed_row(
            "csv-preview",
            "Import preview renders CSV files with more than two hundred rows",
            Due,
            vec![
                check(
                    VerifyStage::Staging,
                    OwedState::Due,
                    "Import preview renders",
                ),
                check(
                    VerifyStage::Production,
                    OwedState::Waiting,
                    "Import preview renders in prod",
                ),
            ],
        ),
        landed_row(
            "addon-route",
            "Add-on route answers for brands with the add-on",
            Due,
            vec![overdue],
        ),
        landed_row(
            "retire-path",
            "Retire the old import path",
            Due,
            vec![due_step],
        ),
        landed_row(
            "login-flake",
            "Fix the flaky login test",
            WaitingStaging,
            vec![check(
                VerifyStage::Staging,
                OwedState::Waiting,
                "log in on staging",
            )],
        ),
        landed_row(
            "rate-limit",
            "Back off on GitHub secondary rate limits",
            WaitingStaging,
            vec![check(VerifyStage::Staging, OwedState::Waiting, "x")],
        ),
        landed_row(
            "tz-fix",
            "Show reminder times in the member's timezone",
            WaitingStaging,
            vec![check(VerifyStage::Staging, OwedState::Waiting, "x")],
        ),
        landed_row(
            "push-copy",
            "Push notification copy for cancelled sessions",
            WaitingProduction,
            vec![check(VerifyStage::Production, OwedState::Waiting, "x")],
        ),
        landed_row(
            "billing-retry",
            "Retry failed card charges once after an hour",
            WaitingProduction,
            vec![check(VerifyStage::Production, OwedState::Waiting, "x")],
        ),
        landed_row(
            "avatar-cache",
            "Cache avatars at the edge",
            WaitingProduction,
            vec![check(VerifyStage::Production, OwedState::Waiting, "x")],
        ),
        landed_row("renewal", "Renewal reminders", Scheduled, vec![timed]),
        landed_row(
            "followup-gate",
            "Split the settings screen into tabs",
            WaitingOther,
            vec![other],
        ),
        landed_row("old-banner", "Remove the holiday banner", Done, Vec::new()),
        landed_row(
            "docs-typo",
            "Docs typo in the setup guide",
            Done,
            Vec::new(),
        ),
        landed_row(
            "lint-rule",
            "Turn on the unused-import lint",
            Done,
            Vec::new(),
        ),
    ];
    let mut verified = landed_row(
        "verified-one",
        "Verified: calendar sync for shared calendars",
        Done,
        Vec::new(),
    );
    verified.work = Some(work(WorkState::Verified, Some(LONG_NOTE)));
    rows.push(verified);
    let mut removing = landed_row("going", "Drop the legacy webhook", Done, Vec::new());
    removing.removal = Some(RemovalView {
        landed: true,
        ..Default::default()
    });
    rows.push(removing);
    let mut checking = landed_row("checking", "Dedupe calendar invites", Done, Vec::new());
    checking.busy = Some(BusyView {
        op: "remove".into(),
        label: "checking removal".into(),
        age: None,
    });
    rows.push(checking);
    let mut failed = landed_row("stuck", "Old onboarding experiment", Done, Vec::new());
    failed.removal = Some(RemovalView {
        error: Some("unpushed commits".into()),
        landed: true,
        ..Default::default()
    });
    rows.push(failed);
    rows
}

fn pr(number: u64, checks: CheckState) -> Option<PrPresentation> {
    Some(PrPresentation {
        number: Some(number),
        state: Some("OPEN".into()),
        checks,
        ..Default::default()
    })
}

fn session(state: &str) -> Vec<SessionView> {
    vec![SessionView {
        id: "s".into(),
        harness: "Claude".into(),
        name: "s".into(),
        state: state.into(),
        live: true,
        ..Default::default()
    }]
}

/// A working section of a dozen rows in every state, with PRs, checks,
/// sessions, a needs-human ask and a merge gate with long notes.
pub(super) fn section_rows() -> Vec<BoardRow> {
    let with = |slug: &str, title: &str, state: WorkState, risk: Option<WorkRisk>| {
        let mut row = base(slug, title);
        let mut presented = work(state, Some(LONG_NOTE));
        presented.record.as_mut().unwrap().risk = risk;
        row.work = Some(presented);
        row
    };
    let mut ready = with(
        "ready-low",
        "Calendar sync for shared calendars",
        WorkState::Ready,
        Some(WorkRisk::Low),
    );
    ready.pr = pr(3801, CheckState::Pass);
    let mut medium = with(
        "ready-med",
        "Retry failed card charges once after an hour",
        WorkState::Ready,
        Some(WorkRisk::Medium),
    );
    medium.pr = pr(3802, CheckState::Pass);
    let mut gated = with(
        "gated",
        "Mobile deep links for invites",
        WorkState::Ready,
        Some(WorkRisk::High),
    );
    gated.pr = pr(3803, CheckState::Pass);
    gated.work.as_mut().unwrap().blocked = true;
    gated
        .work
        .as_mut()
        .unwrap()
        .record
        .as_mut()
        .unwrap()
        .blocked_on = Some(
        "mobile release 4.12 must reach the stores first, then the force-update floor moves".into(),
    );
    let mut asking = with(
        "asking",
        "Import members from a CSV upload",
        WorkState::NeedsHuman,
        None,
    );
    asking.work.as_mut().unwrap().record.as_mut().unwrap().note = Some("ASK: Which column should win when a CSV has both email and phone and they disagree with the existing member? RECOMMEND: email wins. WHY: email is the login identity.".into());
    asking.sessions = session("waiting");
    let mut testing = with(
        "testing",
        "Push notification copy for cancelled sessions",
        WorkState::NeedsTesting,
        None,
    );
    testing.pr = pr(3805, CheckState::Pending);
    let mut review = with(
        "review",
        "Back off on GitHub secondary rate limits",
        WorkState::Review,
        None,
    );
    review.pr = pr(3806, CheckState::Fail);
    review.sessions = session("working");
    let mut working = with(
        "working",
        "Show reminder times in the member's timezone",
        WorkState::Working,
        None,
    );
    working.sessions = session("working");
    working.git.tracked_changes = Some(3);
    let mut working2 = with(
        "working-2",
        "Split the settings screen into tabs",
        WorkState::Working,
        None,
    );
    working2.sessions = session("idle");
    let todo = with(
        "todo",
        "Dark mode for the admin dashboard",
        WorkState::Todo,
        None,
    );
    let mut stale = with(
        "stale",
        "Cache avatars at the edge",
        WorkState::Working,
        None,
    );
    stale.work.as_mut().unwrap().stale = Some(true);
    let unset = base("unset", "Spike: replace the cron runner");
    let mut draft = with(
        "draft",
        "Draft: weekly digest email",
        WorkState::Working,
        None,
    );
    draft.pr = pr(3810, CheckState::None);
    draft.pr.as_mut().unwrap().draft = true;
    let mut long = with(
        "long-title",
        "Make the folded section header pane list one line per worktree with aligned columns, glyphs, and a short summary at the top",
        WorkState::NeedsTesting,
        None,
    );
    long.pr = pr(3811, CheckState::Pass);
    // Branches that will not rebase cleanly onto their base wear the red
    // conflict glyph; so does nothing else here.
    let mut unset = unset;
    for row in [&mut ready, &mut testing, &mut draft, &mut unset, &mut long] {
        row.git.base_conflicts = Some(vec!["notes.md".into()]);
    }
    vec![
        ready, medium, gated, asking, testing, review, working, working2, todo, stale, unset,
        draft, long,
    ]
}

pub(super) fn archived_rows() -> Vec<BoardRow> {
    section_rows()
        .into_iter()
        .take(4)
        .map(|mut row| {
            row.archived = true;
            row
        })
        .collect()
}

/// The pane as drawn with only `section` on the board, its folded
/// header selected; `width` and `height` are the pane's own.
pub(super) fn header_pane(
    key: &str,
    title: &str,
    rows: Vec<BoardRow>,
    width: u16,
    height: u16,
) -> Vec<String> {
    header_pane_with(key, title, rows, width, height, false)
}

/// [`header_pane`] with `[branch] production` configured or not.
pub(super) fn header_pane_with(
    key: &str,
    title: &str,
    rows: Vec<BoardRow>,
    width: u16,
    height: u16,
    production: bool,
) -> Vec<String> {
    let count = rows.len();
    let mut board = Board {
        rows,
        sections: vec![BoardSection {
            key: key.into(),
            title: title.into(),
            folded: true,
            rows: (0..count).collect(),
        }],
        display: DisplayPolicy {
            primary_harness: "Claude".into(),
            production,
            ..Default::default()
        },
        ..Default::default()
    };
    for (at_ms, terse) in [(1_000, "19:34"), (2_000, "Fri 09:00")] {
        board.history_times.insert(
            at_ms,
            LocalStamp {
                terse: terse.into(),
                ..Default::default()
            },
        );
    }
    let mut model = Model {
        board: Arc::new(board),
        ..Model::default()
    };
    model.rebuild_items();
    model.selected = Some(0);
    assert!(
        model.selected_row().is_none(),
        "the folded header is selected"
    );
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| render(frame, &mut model, frame.area()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// Prints every header kind at realistic sizes; run with
/// `--ignored --nocapture` to look at them.
#[test]
#[ignore = "prints renders for review"]
fn print_header_renders() {
    type Rows = fn() -> Vec<BoardRow>;
    let kinds: [(&str, &str, Rows); 4] = [
        (crate::LANDED_SECTION, crate::LANDED_TITLE, landed_rows),
        ("To Merge", "To Merge", section_rows),
        (ARCHIVED_SECTION, "Archived", archived_rows),
        (crate::model::INBOX_SECTION, "Inbox", section_rows),
    ];
    let sizes = [
        (44u16, 16u16),
        (64, 24),
        (94, 40),
        (44, 40),
        (120, 48),
        (60, 18),
        (60, 9),
    ];
    for (key, title, rows) in kinds {
        for (width, height) in sizes {
            println!(
                "=== {title} {}x{} (content {} cols)",
                width,
                height,
                width - 4
            );
            for line in header_pane(key, title, rows(), width, height) {
                println!("{line}");
            }
            println!();
        }
    }
    for (width, height) in [(64u16, 24u16), (94, 40)] {
        println!(
            "=== Landed production {width}x{height} (content {} cols)",
            width - 4
        );
        let pane = header_pane_with(
            crate::LANDED_SECTION,
            crate::LANDED_TITLE,
            landed_rows(),
            width,
            height,
            true,
        );
        for line in pane {
            println!("{line}");
        }
        println!();
    }
}

fn find_line<'a>(lines: &'a [String], needle: &str) -> &'a str {
    lines
        .iter()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} missing from:\n{}", lines.join("\n")))
}

/// The pane's content rows, without the border and padding.
fn inner(lines: &[String]) -> Vec<String> {
    lines[1..lines.len() - 1]
        .iter()
        .map(|line| {
            let cells: String = line.chars().skip(2).collect();
            cells.trim_end_matches(['│', '┃']).trim_end().to_owned()
        })
        .collect()
}

#[test]
fn the_landed_pane_gives_each_row_one_line_and_what_it_waits_for() {
    let lines = inner(&header_pane(
        crate::LANDED_SECTION,
        crate::LANDED_TITLE,
        landed_rows(),
        94,
        40,
    ));
    for row in landed_rows() {
        // Long titles are cut at the title column, half the pane.
        let title: String = row.title.chars().take(40).collect();
        let line = find_line(&lines, &title);
        assert_eq!(lines.iter().filter(|line| line.contains(&title)).count(), 1);
        assert!(
            line.starts_with(&format!(
                "{}  ",
                badges::marker(&row, &DisplayPolicy::default()).glyph
            )),
            "{line}"
        );
    }
    // What each row owes stays in its own pane.
    let text = lines.join("\n");
    assert!(!text.contains("Open /health"), "{text}");
    assert!(!text.contains("confirm prod logs"), "{text}");
    // Due first, a failed removal beside it, a removal in flight last; the
    // words in one column.
    let at = |needle: &str| lines.iter().position(|line| line.contains(needle)).unwrap();
    assert!(at("due staging") < at("Fix the flaky login test"));
    assert!(at("removal failed") < at("Fix the flaky login test"));
    assert!(at("Remove the holiday banner") < at("Drop the legacy webhook"));
    let column = |row: &str, word: &str| {
        let line = find_line(&lines, row);
        line[..line.find(word).unwrap()].width()
    };
    let at_due = column("Import preview", "due staging");
    assert_eq!(column("Renewal reminders", "Fri 09:00"), at_due);
    assert_eq!(column("Drop the legacy", "removing"), at_due);
    // Beside the titles, not across the pane.
    assert!(at_due <= 3 + TITLE_COLUMN_MAX + 2, "{at_due}");
    // One summary line, counting the rows on their way out as well.
    assert_eq!(
        lines[1].replace('\u{a0}', " "),
        format!(
            "{dot} 3 due · {dot} 8 waiting · {merge} 4 done · {conflict} 1 removal failed · {trash} 2 removing",
            dot = glyphs::DOT,
            merge = glyphs::MERGE,
            conflict = glyphs::CONFLICT,
            trash = glyphs::TRASH,
        )
    );
}

#[test]
fn a_short_pane_folds_the_rows_it_cannot_show_and_keeps_its_keys() {
    let lines = inner(&header_pane(
        crate::LANDED_SECTION,
        crate::LANDED_TITLE,
        landed_rows(),
        44,
        16,
    ));
    // 14 content rows: the blank, the counts over two lines, a blank,
    // 7 rows, +11 more, a blank, the keys on the bottom edge.
    assert_eq!(lines.len(), 14, "{}", lines.join("\n"));
    assert_eq!(lines[11], "+11 more");
    assert_eq!(lines[13], "TAB expand · y yank · c cleans up");
    find_line(&lines, "due production");
    assert!(!lines.join("\n").contains("Docs typo"));
    // Too narrow for one line, the counts keep their words over two.
    assert!(
        lines[1].starts_with(glyphs::DOT) && lines[1].contains("due"),
        "{}",
        lines[1]
    );
    assert!(lines[2].contains("removing"), "{}", lines[2]);
    // A short pane has no line to spare: the glyphs alone.
    let tiny = inner(&header_pane(
        crate::LANDED_SECTION,
        crate::LANDED_TITLE,
        landed_rows(),
        44,
        10,
    ));
    assert!(
        tiny[1].starts_with(glyphs::DOT) && !tiny[1].contains("due"),
        "{}",
        tiny[1]
    );
    for line in &lines {
        assert!(line.width() <= 40, "{line}");
    }
}

#[test]
fn a_row_being_removed_is_crossed_out_as_in_the_list() {
    let rows = landed_rows();
    let board = Board {
        sections: vec![BoardSection {
            key: crate::LANDED_SECTION.into(),
            title: crate::LANDED_TITLE.into(),
            folded: true,
            rows: (0..rows.len()).collect(),
        }],
        rows,
        ..Default::default()
    };
    let model = Model {
        board: Arc::new(board),
        ..Model::default()
    };
    let lines = section_lines(&model.board.sections[0], &model, 60, usize::MAX);
    let style = |needle: &str| {
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.contains(needle))
            .map(|span| span.style)
            .unwrap()
    };
    let crossed = |needle| style(needle).add_modifier.contains(Modifier::CROSSED_OUT);
    assert!(crossed("Dedupe calendar invites"));
    assert!(!crossed("Remove the holiday banner"));
}

#[test]
fn blockers_take_one_line_each_and_give_way_to_rows() {
    let lines = inner(&header_pane("To Merge", "To Merge", section_rows(), 94, 40));
    let you = lines
        .iter()
        .position(|line| line.contains("blocked on you"))
        .unwrap();
    // With room to spare, the ask (without its label) over two lines under
    // its own start, cut with an ellipsis.
    assert!(
        lines[you + 1].starts_with("   asking  Which column should win"),
        "{}",
        lines[you + 1]
    );
    assert!(
        lines[you + 2].starts_with("           with the existing member"),
        "{}",
        lines[you + 2]
    );
    assert!(
        lines[you + 2].ends_with(crate::render::text::ELLIPSIS),
        "{}",
        lines[you + 2]
    );
    assert_eq!(lines[you + 3], "");
    // With less, one line each, beside rows folded to keep them.
    let mid = inner(&header_pane("To Merge", "To Merge", section_rows(), 64, 24));
    let you = mid
        .iter()
        .position(|line| line.contains("blocked on you"))
        .unwrap();
    assert!(
        mid[you + 1].ends_with(crate::render::text::ELLIPSIS),
        "{}",
        mid[you + 1]
    );
    assert_eq!(mid[you + 2], "");
    assert!(
        mid.iter()
            .any(|line| line.starts_with('+') && line.ends_with(" more")),
        "{}",
        mid.join("\n")
    );
    // Each row once; the states on one line that never starts with a
    // separator.
    for row in section_rows() {
        let title: String = row.title.chars().take(40).collect();
        assert_eq!(
            lines.iter().filter(|line| line.contains(&title)).count(),
            1,
            "{}",
            row.title
        );
    }
    for line in &lines {
        assert!(!line.trim_start().starts_with('·'), "{line}");
    }
    // Short of room, the first five rows outrank the notes and the facts,
    // and what is blocked is still counted.
    let short = inner(&header_pane("To Merge", "To Merge", section_rows(), 44, 16));
    find_line(&short, "+7 more");
    let more = find_line(&short, "blocked on you").replace('\u{a0}', " ");
    assert!(
        more.contains("1 blocked on you") && more.contains("1 gated"),
        "{more}"
    );
    // With room for a line of its own but not the notes, a count line.
    let archived = inner(&header_pane(
        ARCHIVED_SECTION,
        "Archived",
        archived_rows(),
        44,
        16,
    ));
    let count = find_line(&archived, "blocked on you").replace('\u{a0}', " ");
    assert!(
        count.starts_with(glyphs::CONFLICT) && count.contains("1 gated"),
        "{count}"
    );
    // Keys are dropped whole, never cut.
    assert_eq!(short.last().unwrap(), "TAB expand · y yank · L rename");
}

#[test]
fn blockers_outrank_rows_past_the_fifth_and_fold_to_a_count() {
    // Two-line notes (8 lines, never at a row's cost), one-line notes (6)
    // and the count line (2).
    let options = [(8, false), (6, true), (2, true)];
    assert_eq!(fold_rows(4, &options, 20), (Some(0), 4));
    assert_eq!(fold_rows(4, &options, 10), (Some(1), 4));
    // Rows shrink to five and a +N line beside the one-line notes.
    assert_eq!(fold_rows(12, &options, 12), (Some(1), 5));
    // Not even five fit beside them: the count line takes their place.
    assert_eq!(fold_rows(12, &options, 10), (Some(2), 7));
    assert_eq!(fold_rows(4, &options, 7), (Some(2), 4));
    // The first five rows outrank even the count.
    assert_eq!(fold_rows(12, &options, 5), (None, 4));
    // A pane with no room still shows a row and lets the rest scroll.
    assert_eq!(fold_rows(12, &options, 0), (None, 1));
    assert_eq!(
        fold_rows(0, &[(0, false), (0, true), (0, true)], 0),
        (Some(0), 0)
    );
}

/// Every kind at every tiny size: nothing panics, no line is wider than
/// the pane, and the pane draws only inside its area.
#[test]
fn tiny_panes_draw_without_panicking() {
    type Rows = fn() -> Vec<BoardRow>;
    let kinds: [(&str, &str, Rows); 3] = [
        (crate::LANDED_SECTION, crate::LANDED_TITLE, landed_rows),
        ("To Merge", "To Merge", section_rows),
        (ARCHIVED_SECTION, "Archived", archived_rows),
    ];
    for (key, title, rows) in kinds {
        for width in 0..=14u16 {
            for height in 0..=7u16 {
                let lines = header_pane(key, title, rows(), width, height);
                assert_eq!(lines.len(), usize::from(height));
                assert!(lines.iter().all(|line| line.width() <= usize::from(width)));
            }
        }
        // The content itself at widths 1..10 and heights 0..3.
        let board = Board {
            sections: vec![BoardSection {
                key: key.into(),
                title: title.into(),
                folded: true,
                rows: (0..rows().len()).collect(),
            }],
            rows: rows(),
            ..Default::default()
        };
        let model = Model {
            board: Arc::new(board),
            ..Model::default()
        };
        for width in 1..=10 {
            for height in 0..=3 {
                let lines = section_lines(&model.board.sections[0], &model, width, height);
                assert!(
                    lines.iter().all(|line| line.width() <= width),
                    "{title} {width}x{height}"
                );
                // A row, its +N line, and the keys always say something.
                assert!(
                    lines.iter().any(|line| line.width() > 0),
                    "{title} {width}x{height}"
                );
            }
        }
    }
}

/// The pane renders on every frame: its work grows with the rows, not
/// with their square.
#[test]
fn a_huge_section_stays_cheap() {
    let many = |count: usize| {
        let rows: Vec<BoardRow> = landed_rows().into_iter().cycle().take(count).collect();
        let board = Board {
            sections: vec![BoardSection {
                key: crate::LANDED_SECTION.into(),
                title: crate::LANDED_TITLE.into(),
                folded: true,
                rows: (0..count).collect(),
            }],
            rows,
            ..Default::default()
        };
        Model {
            board: Arc::new(board),
            ..Model::default()
        }
    };
    let time = |model: &Model| {
        (0..3)
            .map(|_| {
                let start = std::time::Instant::now();
                for _ in 0..20 {
                    std::hint::black_box(section_lines(&model.board.sections[0], model, 60, 40));
                }
                start.elapsed()
            })
            .min()
            .unwrap()
    };
    let (small, large) = (many(500), many(4000));
    let lines = section_lines(&large.board.sections[0], &large, 60, 40);
    assert!(lines.len() <= 40, "{}", lines.len());
    assert!(plain_text(&lines).contains("more"));
    // Eight times the rows: linear work takes about eight times as long,
    // quadratic work sixty-four.
    let (small, large) = (time(&small), time(&large));
    assert!(
        large < small * 30,
        "500 rows {small:?}, 4000 rows {large:?}"
    );
}

fn plain_text(lines: &[Line<'_>]) -> String {
    lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The pane counts the conflict glyph its rows wear, from the rule that
/// draws it: a branch that will not rebase cleanly, not only one mid-rebase.
#[test]
fn the_pane_counts_the_conflicts_its_rows_show() {
    let policy = DisplayPolicy::default();
    let rows = section_rows();
    let shown = rows
        .iter()
        .filter(|row| {
            badges::cluster(row, &policy)
                .iter()
                .any(|slot| slot.span(2).content.contains(glyphs::CONFLICT))
        })
        .count();
    assert_eq!(shown, 5);
    let lines = inner(&header_pane("To Merge", "To Merge", rows, 120, 48));
    find_line(&lines, &format!("{}\u{a0}5 conflicting", glyphs::CONFLICT));
}

/// Each badge kind keeps one column, so reading down it answers which rows
/// wear it.
#[test]
fn each_badge_kind_has_its_own_column() {
    let lines = inner(&header_pane(
        "To Merge",
        "To Merge",
        section_rows(),
        120,
        48,
    ));
    let columns: Vec<usize> = lines
        .iter()
        .filter(|line| line.contains("  ") && !line.contains("blocked"))
        .filter_map(|line| line.find(glyphs::CONFLICT).map(|at| line[..at].width()))
        .collect();
    assert_eq!(columns.len(), 5, "{}", lines.join("\n"));
    assert!(
        columns.windows(2).all(|pair| pair[0] == pair[1]),
        "{columns:?}"
    );
}

/// A long title is cut at the title column so statuses sit beside the
/// short ones too.
#[test]
fn one_long_title_does_not_push_every_status_away() {
    let lines = inner(&header_pane(
        "To Merge",
        "To Merge",
        section_rows(),
        200,
        50,
    ));
    let line = find_line(&lines, "Calendar sync");
    let risk = line[..line.find("low").unwrap()].width();
    assert!(risk <= 3 + TITLE_COLUMN_MAX + 2, "{risk}");
    assert!(find_line(&lines, "Make the folded section").contains(crate::render::text::ELLIPSIS));
}

/// However short the pane, a section with rows shows one of them or its
/// `+N more` line, and the keys.
#[test]
fn a_short_pane_still_shows_a_row() {
    for height in 4..=12u16 {
        let lines = inner(&header_pane(
            "To Merge",
            "To Merge",
            section_rows(),
            100,
            height,
        ));
        let text = lines.join("\n");
        assert!(
            text.contains("Calendar sync") || text.contains(" more"),
            "{height}:\n{text}"
        );
        assert!(
            lines.last().unwrap().starts_with("TAB expand"),
            "{height}:\n{text}"
        );
    }
    // The facts give way before the rows drop below five.
    assert_eq!(
        section_layout(13, 2, 3, 14),
        SectionLayout {
            states: true,
            facts: false,
            gaps: true,
            room: 8
        }
    );
    assert_eq!(section_layout(13, 2, 3, 6).room, 2);
    assert_eq!(section_layout(13, 2, 3, 3).room, 2);
}

/// Every landed count wears the glyph and colour its rows wear in the list,
/// with or without a production branch.
#[test]
fn landed_counts_wear_the_markers_of_their_rows() {
    for production in [false, true] {
        let policy = DisplayPolicy {
            production,
            ..Default::default()
        };
        let rows = landed_rows();
        let board = Board {
            sections: vec![BoardSection {
                key: crate::LANDED_SECTION.into(),
                title: crate::LANDED_TITLE.into(),
                folded: true,
                rows: (0..rows.len()).collect(),
            }],
            rows,
            display: policy.clone(),
            ..Default::default()
        };
        let model = Model {
            board: Arc::new(board),
            ..Model::default()
        };
        let lines = section_lines(&model.board.sections[0], &model, 120, usize::MAX);
        let counts = &lines[0].spans;
        let mark_of = |word: &str| {
            let at = counts
                .iter()
                .position(|span| span.content.ends_with(word))
                .unwrap();
            (counts[at - 1].content.to_string(), counts[at - 1].style.fg)
        };
        let row = |slug: &str| {
            let row = model
                .board
                .rows
                .iter()
                .find(|row| row.slug == slug)
                .unwrap();
            let badge = badges::marker(row, &policy);
            (badge.glyph.to_owned(), Some(badge.color))
        };
        assert_eq!(mark_of("\u{a0}due"), row("addon-route"), "{production}");
        assert_eq!(mark_of("waiting"), row("login-flake"), "{production}");
        assert_eq!(mark_of("done"), row("old-banner"), "{production}");
        // Owing nothing is green in both vocabularies.
        assert_eq!(row("old-banner").1, Some(theme::OK));
    }
}
