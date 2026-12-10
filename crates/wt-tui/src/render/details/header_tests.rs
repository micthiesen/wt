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
    review.pr.as_mut().unwrap().failed_checks = vec!["lint".into(), "e2e (safari)".into()];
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

pub(super) fn header_pane_with(
    key: &str,
    title: &str,
    rows: Vec<BoardRow>,
    width: u16,
    height: u16,
    production: bool,
) -> Vec<String> {
    header_pane_full(key, title, rows, width, height, production, false)
}

/// [`header_pane`] with `[branch] production` configured or not, and
/// with `V` pressed or not.
pub(super) fn header_pane_full(
    key: &str,
    title: &str,
    rows: Vec<BoardRow>,
    width: u16,
    height: u16,
    production: bool,
    expanded: bool,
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
    model.details_expanded = expanded;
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
    let kinds: [(&str, &str, Rows); 3] = [
        (crate::LANDED_SECTION, crate::LANDED_TITLE, landed_rows),
        ("To Merge", "To Merge", section_rows),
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
    for (width, height) in [(44u16, 16u16), (64, 24), (94, 40)] {
        for expanded in [false, true] {
            let label = if expanded { "expanded" } else { "collapsed" };
            type Rows = fn() -> Vec<BoardRow>;
            let kinds: [(&str, &str, Rows); 3] = [
                ("Gated", "Gated", gated_rows),
                ("To Merge", "To Merge", section_rows),
                (crate::LANDED_SECTION, crate::LANDED_TITLE, landed_rows),
            ];
            for (key, title, rows) in kinds {
                let name = if key == crate::LANDED_SECTION {
                    "Landed"
                } else {
                    title
                };
                println!(
                    "=== {name} {label} {width}x{height} (content {} cols)",
                    width - 4
                );
                for line in header_pane_full(key, title, rows(), width, height, false, expanded) {
                    println!("{line}");
                }
                println!();
            }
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
        // Titles take what the status column leaves.
        let title: String = row.title.chars().take(40).collect();
        let line = find_line(&lines, &title);
        assert_eq!(lines.iter().filter(|line| line.contains(&title)).count(), 1);
        assert!(
            line.starts_with(&format!(
                "{}\u{a0} ",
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
    let at_due = column("Import preview", "due staging") + "due staging".len();
    assert_eq!(
        column("Renewal reminders", "Fri 09:00") + "Fri 09:00".len(),
        at_due
    );
    assert_eq!(
        column("Drop the legacy", "removing") + "removing".len(),
        at_due
    );
    // Right-aligned in one column beside the glyphs, as in the list.
    let ends = |row: &str, word: &str| column(row, word) + word.len();
    assert_eq!(
        ends("Dedupe calendar invites", "checking removal"),
        ends("Import preview", "due staging")
    );
    // One summary line, counting the rows on their way out as well.
    assert_eq!(
        lines[1].replace('\u{a0}', " "),
        format!(
            "{merge} 3 due · {merge} 8 waiting · {merge} 4 done · {conflict} 1 removal failed · {trash} 2 removing",
            merge = glyphs::MERGE,
            conflict = glyphs::CONFLICT,
            trash = glyphs::TRASH,
        )
    );
}

/// A landed row that asks for a person leads the pane and has a count of
/// its own, in the red its marker wears, whatever it owes.
#[test]
fn the_landed_pane_leads_with_the_rows_that_ask_for_a_person() {
    let mut rows = landed_rows();
    for slug in ["login-flake", "old-banner"] {
        let row = rows.iter_mut().find(|row| row.slug == slug).unwrap();
        row.work = Some(work(WorkState::NeedsHuman, Some("Rotate the key")));
    }
    let lines = inner(&header_pane(
        crate::LANDED_SECTION,
        crate::LANDED_TITLE,
        rows,
        94,
        40,
    ));
    assert_eq!(
        lines[1].replace('\u{a0}', " "),
        format!(
            "{merge} 2 need you · {merge} 3 due · {merge} 7 waiting · {merge} 3 done · {conflict} 1 removal failed · {trash} 2 removing",
            merge = glyphs::MERGE,
            conflict = glyphs::CONFLICT,
            trash = glyphs::TRASH,
        )
    );
    let at = |needle: &str| lines.iter().position(|line| line.contains(needle)).unwrap();
    // Both ask before anything is due, in the words the list gives them.
    for title in ["Fix the flaky login test", "Remove the holiday banner"] {
        assert!(at(title) < at("due staging"), "{title}");
        assert!(find_line(&lines, title).ends_with("needs-human"));
    }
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
    assert_eq!(lines[13], "tab expand · V notes · c clean up");
    find_line(&lines, "due production");
    assert!(!lines.join("\n").contains("Docs typo"));
    // Too narrow for one line, the counts keep their words over two.
    assert!(
        lines[1].starts_with(glyphs::MERGE) && lines[1].contains("due"),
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
        tiny[1].starts_with(glyphs::MERGE) && !tiny[1].contains("due"),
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
fn collapsed_the_pane_is_one_line_per_row_and_counts_what_blocks() {
    let lines = inner(&header_pane("To Merge", "To Merge", section_rows(), 94, 40));
    let text = lines.join("\n").replace('\u{a0}', " ");
    // No block of notes under the rows, and no slug column.
    assert!(
        !text.contains("blocked on\n") && !text.contains("asking"),
        "{text}"
    );
    assert!(!text.contains("Which column"), "{text}");
    // The facts count what blocks, and the key line offers the notes.
    assert!(
        text.contains("1 needs you") && text.contains("1 gated"),
        "{text}"
    );
    assert!(lines.last().unwrap().contains("V notes"), "{text}");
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
}

/// The user's kind of section: rows gated on long free-form notes.
pub(super) fn gated_rows() -> Vec<BoardRow> {
    let gate = |slug: &str, title: &str, note: &str| {
        let mut row = base(slug, title);
        let mut presented = work(WorkState::Ready, Some(LONG_NOTE));
        presented.blocked = true;
        let record = presented.record.as_mut().unwrap();
        record.risk = Some(WorkRisk::Medium);
        record.blocked_on = Some(note.into());
        row.work = Some(presented);
        row.pr = pr(4702, CheckState::Pass);
        row
    };
    vec![
        gate(
            "coz-4702-r2-retained-bucket-cleanup",
            "Delete the retained R2 bucket copies",
            "COZ-4702 in prod, r2-only set in prod, 14-day source retention elapsed; recheck all four buckets are empty before deleting the source copies",
        ),
        gate(
            "coz-4703-drop-legacy-uploads",
            "Drop the legacy upload table",
            "COZ-4702 merged and deployed, and two weeks of zero reads on legacy_uploads in the prod query log",
        ),
        gate(
            "coz-4710-mobile-floor",
            "Raise the mobile force-update floor to 2.14",
            "mobile 2.14 shipped to both stores and old builds drained below one percent of sessions",
        ),
        gate(
            "coz-4711-remove-flag",
            "Remove the r2_only feature flag",
            "every brand on r2-only for 14 days with no fallbacks logged; then delete the flag and its admin toggle",
        ),
    ]
}

/// The pane as drawn after `V`.
fn expanded_pane(
    key: &str,
    title: &str,
    rows: Vec<BoardRow>,
    width: u16,
    height: u16,
) -> Vec<String> {
    header_pane_full(key, title, rows, width, height, false, true)
}

#[test]
fn v_shows_each_rows_note_beneath_it_at_full_width() {
    // Wide enough that every title and its risk shield fit whole.
    let lines = inner(&expanded_pane("Gated", "Gated", gated_rows(), 68, 40));
    let text = lines.join("\n").replace('\u{a0}', " ");
    // Beneath each title, under it, the whole gate wrapped, no slug.
    let at = lines
        .iter()
        .position(|line| line.contains("Delete the retained R2"))
        .unwrap();
    assert!(
        lines[at + 1].starts_with("   gate  COZ-4702 in prod"),
        "{text}"
    );
    // Wrapped at the pane's full width, under the title.
    assert!(
        lines[at + 2].starts_with("   ") && !lines[at + 2].starts_with("    "),
        "{text}"
    );
    let joined: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        joined.contains("recheck all four buckets are empty before deleting the source copies"),
        "{text}"
    );
    assert!(!text.contains("coz-4702-r2-retained"), "{text}");
    assert!(!text.contains(crate::render::text::ELLIPSIS), "{text}");
    for line in &lines {
        assert!(line.width() <= 64, "{line}");
    }
    assert!(lines.last().unwrap().contains("V hide notes"), "{text}");
    // A row with nothing to add adds nothing: one line each for the
    // ready rows, the ask beneath the needs-human row.
    let mixed = inner(&expanded_pane(
        "To Merge",
        "To Merge",
        section_rows(),
        94,
        60,
    ));
    let calendar = mixed
        .iter()
        .position(|line| line.contains("Calendar sync"))
        .unwrap();
    assert!(
        mixed[calendar + 1].contains("Retry failed card"),
        "{}",
        mixed.join("\n")
    );
    let asking = mixed
        .iter()
        .position(|line| line.contains("Import members"))
        .unwrap();
    assert!(
        mixed[asking + 1]
            .replace('\u{a0}', " ")
            .starts_with("   asks  Which column"),
        "{}",
        mixed.join("\n")
    );
    let failing = mixed
        .iter()
        .position(|line| line.contains("Back off on GitHub"))
        .unwrap();
    assert!(
        mixed[failing + 1]
            .replace('\u{a0}', " ")
            .starts_with("   failing  lint"),
        "{}",
        mixed.join("\n")
    );
}

#[test]
fn expanded_notes_scroll_when_taller_than_the_pane() {
    let pane = expanded_pane("Gated", "Gated", gated_rows(), 44, 16);
    // The scrollbar's thumb is drawn on the right border.
    assert!(
        pane.iter().any(|line| line.ends_with('┃')),
        "{}",
        pane.join("\n")
    );
    // The keys stay on the bottom row.
    let lines = inner(&pane);
    assert!(
        lines
            .last()
            .unwrap()
            .starts_with("tab expand · V hide notes"),
        "{}",
        lines.join("\n")
    );
    // Landed rows say what they owe and where.
    let landed = inner(&expanded_pane(
        crate::LANDED_SECTION,
        crate::LANDED_TITLE,
        landed_rows(),
        94,
        80,
    ))
    .join("\n")
    .replace('\u{a0}', " ");
    assert!(
        landed.contains("   staging  Import preview renders"),
        "{landed}"
    );
    assert!(
        landed.contains("   removal failed  unpushed commits"),
        "{landed}"
    );
}

#[test]
fn v_toggles_per_cursor_stop_and_says_when_there_is_nothing() {
    use crossterm::event::{KeyCode, KeyEvent};
    let rows = gated_rows();
    let count = rows.len();
    let mut model = Model {
        board: Arc::new(Board {
            sections: vec![
                BoardSection {
                    key: "Gated".into(),
                    title: "Gated".into(),
                    folded: true,
                    rows: (0..count).collect(),
                },
                BoardSection {
                    key: "Quiet".into(),
                    title: "Quiet".into(),
                    folded: true,
                    rows: vec![count],
                },
            ],
            rows: rows
                .into_iter()
                .chain([base("quiet", "Nothing to add")])
                .collect(),
            ..Default::default()
        }),
        ..Model::default()
    };
    model.rebuild_items();
    model.selected = Some(0);
    // `V` answers for the pane as last drawn.
    let draw = |model: &mut Model| {
        let mut terminal = Terminal::new(TestBackend::new(64, 24)).unwrap();
        terminal
            .draw(|frame| render(frame, model, frame.area()))
            .unwrap();
    };
    draw(&mut model);
    let press = |model: &mut Model, code| model.input(KeyEvent::from(code), 20);
    assert_eq!(
        press(&mut model, KeyCode::Char('V')),
        crate::model::InputResult::Draw
    );
    assert!(model.details_expanded);
    assert_eq!(
        press(&mut model, KeyCode::Char('V')),
        crate::model::InputResult::Draw
    );
    assert!(!model.details_expanded);
    press(&mut model, KeyCode::Char('V'));
    // Another stop closes it again, as the earlier `V` did.
    press(&mut model, KeyCode::Char('j'));
    draw(&mut model);
    assert!(!model.details_expanded);
    press(&mut model, KeyCode::Char('V'));
    assert!(!model.details_expanded);
    assert_eq!(
        model.toast.as_ref().map(|(text, _)| text.as_str()),
        Some("nothing more to show here")
    );
}

/// Every kind at every tiny size: nothing panics, no line is wider than
/// the pane, and the pane draws only inside its area.
#[test]
fn tiny_panes_draw_without_panicking() {
    type Rows = fn() -> Vec<BoardRow>;
    let kinds: [(&str, &str, Rows); 2] = [
        (crate::LANDED_SECTION, crate::LANDED_TITLE, landed_rows),
        ("To Merge", "To Merge", section_rows),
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

/// The status columns sit flush against the pane's right edge, each badge
/// kind in its own column, and the title takes all the room left: cut only
/// when it truly does not fit.
#[test]
fn status_columns_sit_flush_right_and_titles_take_the_rest() {
    let lines = inner(&header_pane(
        "To Merge",
        "To Merge",
        section_rows(),
        200,
        50,
    ));
    let long = "Make the folded section header pane list one line per worktree with aligned columns, glyphs, and a short summary at the top";
    let line = find_line(&lines, long);
    let end = |line: &str| line.width();
    // The check glyph's column is the last one; its slot leaves one cell.
    assert_eq!(end(line), 196 - 1, "{line}");
    assert_eq!(end(find_line(&lines, "Calendar sync")), 196 - 1);
    let narrow = inner(&header_pane("To Merge", "To Merge", section_rows(), 64, 24));
    assert!(find_line(&narrow, "Calendar sync for shared calendars").width() == 60 - 1);
    assert!(find_line(&narrow, "Make the folded").contains(crate::render::text::ELLIPSIS));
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
            lines.last().unwrap().starts_with("tab expand"),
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

/// Expanded, the pane still draws at any size and its work stays linear.
#[test]
fn expanded_panes_draw_at_tiny_sizes_and_stay_cheap() {
    for width in 0..=14u16 {
        for height in 0..=7u16 {
            let lines = expanded_pane("Gated", "Gated", gated_rows(), width, height);
            assert_eq!(lines.len(), usize::from(height));
            assert!(lines.iter().all(|line| line.width() <= usize::from(width)));
        }
    }
    let many = |count: usize| {
        let rows: Vec<BoardRow> = gated_rows().into_iter().cycle().take(count).collect();
        let mut model = Model {
            board: Arc::new(Board {
                sections: vec![BoardSection {
                    key: "Gated".into(),
                    title: "Gated".into(),
                    folded: true,
                    rows: (0..count).collect(),
                }],
                rows,
                ..Default::default()
            }),
            ..Model::default()
        };
        model.details_expanded = true;
        model
    };
    let time = |model: &Model| {
        (0..3)
            .map(|_| {
                let start = std::time::Instant::now();
                for _ in 0..5 {
                    std::hint::black_box(section_lines(&model.board.sections[0], model, 60, 40));
                }
                start.elapsed()
            })
            .min()
            .unwrap()
    };
    let (small, large) = (many(500), many(4000));
    // Every row and its note: the pane scrolls rather than folds.
    let lines = section_lines(&small.board.sections[0], &small, 60, 40);
    assert!(lines.len() > 500 * 2, "{}", lines.len());
    let (small, large) = (time(&small), time(&large));
    assert!(
        large < small * 30,
        "500 rows {small:?}, 4000 rows {large:?}"
    );
}

fn notifying_row() -> BoardRow {
    let mut row = base("notify", "Ship the weekly digest");
    row.watches = (0..8)
        .map(|index| WatchView {
            id: format!("tell{index}"),
            by: "human".into(),
            actions: vec![WatchActionKind::Notify],
            headline: Some(format!(
                "check {index}: the digest went out to every brand on the staging list and the unsubscribe link still resolves after the template change"
            )),
            conditions: vec![WatchConditionView {
                key: "merged".into(),
                text: "merged".into(),
                state: WatchTruth::NotYet,
                ..Default::default()
            }],
            ..Default::default()
        })
        .collect();
    row
}

/// `V` on a row lists every notification with its whole headline; closed,
/// six are listed, each cut to its line, and the rest are counted.
#[test]
fn v_lists_every_notification_in_full() {
    let row = notifying_row();
    let text = |lines: Vec<Line<'static>>| plain_text(&lines);
    let closed = text(notify_lines_with(&row, &Times::new(), 60, false));
    assert_eq!(closed.lines().count(), 7, "{closed}");
    assert!(closed.ends_with("  +2 more · V shows all"), "{closed}");
    assert!(!closed.contains("template change"), "{closed}");
    let open = text(notify_lines_with(&row, &Times::new(), 60, true));
    assert!(!open.contains("more"), "{open}");
    assert_eq!(open.matches("template").count(), 8, "{open}");
    assert!(open.lines().all(|line| line.width() <= 60), "{open}");
}

#[test]
#[ignore = "prints renders for review"]
fn print_notification_renders() {
    for all in [false, true] {
        println!(
            "=== Row notifications {} 60 cols",
            if all { "expanded" } else { "collapsed" }
        );
        for line in notify_lines_with(&notifying_row(), &Times::new(), 60, all) {
            println!("{line}");
        }
        println!();
    }
}

/// However short the pane, it says what is blocked on you: on the facts
/// line, on the +N more line once the facts go, or ahead of the keys when
/// every row still fits.
#[test]
fn a_short_pane_still_says_what_is_blocked() {
    for (rows, wanted) in [
        (section_rows as fn() -> Vec<BoardRow>, "1 needs you"),
        (gated_rows, "4 gated"),
    ] {
        for height in 5..=16u16 {
            let lines = inner(&header_pane("S", "S", rows(), 64, height));
            let text = lines.join("\n").replace('\u{a0}', " ");
            assert!(text.contains(wanted), "{height}:\n{text}");
        }
    }
    let short = inner(&header_pane("To Merge", "To Merge", section_rows(), 44, 16));
    let more = find_line(&short, "+").replace('\u{a0}', " ");
    let you = format!("{} 1 needs you", glyphs::DOT);
    assert!(more.contains(&you) && more.contains("1 gated"), "{more}");
}

/// Expanded in a short pane, the notes come first: the head is what that
/// pane keeps collapsed, not every facts line.
#[test]
fn v_in_a_short_pane_puts_the_notes_in_view() {
    let lines = inner(&expanded_pane(
        "To Merge",
        "To Merge",
        section_rows(),
        44,
        16,
    ));
    let first = lines
        .iter()
        .position(|line| line.contains("gate  ") || line.contains("asks"))
        .unwrap();
    assert!(first < 14, "{}", lines.join("\n"));
    assert!(
        !lines.iter().any(|line| line.starts_with("risk ")),
        "{}",
        lines.join("\n")
    );
    assert!(
        lines.last().unwrap().contains("V hide notes"),
        "{}",
        lines.join("\n")
    );
}

/// A narrow pane keeps a title to read: badge columns give way first.
#[test]
fn a_narrow_pane_keeps_a_title_before_its_badges() {
    for width in 20..=40u16 {
        let lines = inner(&header_pane(
            "To Merge",
            "To Merge",
            section_rows(),
            width,
            40,
        ));
        // The title's first cells survive however many badges the row has.
        let line = find_line(&lines, "Calen");
        assert!(line.width() <= usize::from(width) - 4, "{width}: {line}");
    }
}

/// `V` on a row does something visible or says there is nothing more:
/// a short notification has nothing cut; a long one at a narrow width is
/// cut, says so, and `V` shows it whole.
#[test]
fn v_on_a_row_only_when_something_is_cut() {
    use crossterm::event::{KeyCode, KeyEvent};
    let pane = |row: BoardRow, width: u16| {
        let mut model = Model {
            board: Arc::new(Board {
                rows: vec![row],
                ..Default::default()
            }),
            ..Model::default()
        };
        model.rebuild_items();
        model.selected = Some(0);
        let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut model, frame.area()))
            .unwrap();
        model
    };
    let mut short = notifying_row();
    short.watches.truncate(1);
    short.watches[0].headline = Some("ping".into());
    let mut model = pane(short, 100);
    model.input(KeyEvent::from(KeyCode::Char('V')), 20);
    assert!(!model.details_expanded);
    assert_eq!(
        model.toast.as_ref().map(|(text, _)| text.as_str()),
        Some("nothing more to show here")
    );
    let mut long = notifying_row();
    long.watches.truncate(2);
    let lines = plain_text(&notify_lines_with(&long, &Times::new(), 60, false));
    assert!(lines.ends_with("V shows whole headlines"), "{lines}");
    let mut model = pane(long, 64);
    model.input(KeyEvent::from(KeyCode::Char('V')), 20);
    assert!(model.details_expanded);
}

/// `V` shows what a landed row owes in full, not the host's one-line
/// headline.
#[test]
fn v_shows_an_owed_check_in_full() {
    let what = "sign in with Google on staging, revoke the grant, confirm the reconnect prompt appears and the calendar resyncs within a minute";
    let mut check = owed(
        OwedKind::Check,
        OwedState::Due,
        Some(VerifyStage::Staging),
        "sign in with Google on staging, revoke the grant, confirm the reconnect prompt …",
    );
    check.what = what.into();
    let row = landed_row(
        "land-staging",
        "Reconnect Google",
        OwedBlock::Due,
        vec![check],
    );
    let lines = inner(&expanded_pane(
        crate::LANDED_SECTION,
        crate::LANDED_TITLE,
        vec![row],
        100,
        30,
    ));
    let text = lines.join(" ").replace('\u{a0}', " ");
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(joined.contains(what), "{}", lines.join("\n"));
    assert!(
        !text.contains(crate::render::text::ELLIPSIS),
        "{}",
        lines.join("\n")
    );
}

/// With `V` open in a pane too short for every note, the key line still
/// counts what is blocked on you, and still offers `V`.
#[test]
fn v_in_a_short_pane_keeps_the_blocked_count() {
    for height in [17u16, 20, 24] {
        let lines = inner(&expanded_pane(
            "To Merge",
            "To Merge",
            section_rows(),
            100,
            height,
        ));
        let keys = lines.last().unwrap().replace('\u{a0}', " ");
        assert!(
            keys.starts_with("tab expand · V hide notes"),
            "{height}: {keys}"
        );
        assert!(
            keys.contains("1 needs you") && keys.contains("1 gated"),
            "{height}: {keys}"
        );
    }
    // Everything on screen: the facts and notes say it, the keys do not.
    let tall = inner(&expanded_pane(
        "To Merge",
        "To Merge",
        section_rows(),
        100,
        80,
    ));
    assert!(
        !tall.last().unwrap().contains("blocked"),
        "{}",
        tall.join("\n")
    );
}

/// The details pane says each session state in words, in its list colour.
#[test]
fn the_details_pane_says_each_session_state() {
    use wt_core::session_state::{Activity, AskKind, ErrorKind, Pending, PendingWork, WorkKind};
    let state = |activity, pending| wt_core::SessionState {
        activity,
        pending,
        attention: Default::default(),
        source: wt_core::session_state::StateSource::Live,
        as_of: None,
    };
    let cases = [
        (
            state(
                Activity::Working {
                    work: WorkKind::Command {
                        tool: Some("Bash".into()),
                    },
                },
                Pending::NONE,
            ),
            "running Bash",
        ),
        (
            state(
                Activity::AwaitingUser {
                    ask: AskKind::Permission {
                        tool: Some("Write".into()),
                    },
                },
                Pending::NONE,
            ),
            "waiting on an approval: Write",
        ),
        (
            state(
                Activity::Finished,
                Pending::Known(PendingWork {
                    shells: 1,
                    ..PendingWork::NONE
                }),
            ),
            "finished · 1 background command",
        ),
        (
            state(
                Activity::Errored {
                    error: ErrorKind::RateLimit,
                },
                Pending::NONE,
            ),
            "stopped: rate limit",
        ),
        (state(Activity::Starting, Pending::NONE), "starting"),
    ];
    for harness in ["Claude", "Codex", "Pi"] {
        for (session, words) in &cases {
            let mut row = base("one", "One");
            row.sessions = vec![SessionView {
                id: "s".into(),
                harness: harness.into(),
                name: "primary".into(),
                live: true,
                session_state: Some(session.clone()),
                ..Default::default()
            }];
            let lines = session_values(&row, &DisplayPolicy::default(), false);
            let spans = &lines[0];
            let said = spans
                .iter()
                .find(|span| span.content == *words)
                .unwrap_or_else(|| panic!("{harness}: {words} missing from {spans:?}"));
            assert_eq!(said.style.fg, Some(badges::session_color(harness, session)));
        }
    }
}

/// A full-permissions row says so in words on its Claude Code and Codex
/// session lines, and on the line saying how to start one; Pi has no
/// prompts to turn off.
#[test]
fn full_permissions_is_said_on_the_rows_session_lines() {
    let said = |lines: &[Spans]| -> Vec<bool> {
        lines
            .iter()
            .map(|spans| {
                spans
                    .iter()
                    .any(|span| span.content == " · full permissions")
            })
            .collect()
    };
    let mut row = base("one", "One");
    let policy = DisplayPolicy::default();
    assert_eq!(said(&session_values(&row, &policy, true)), [true]);
    assert_eq!(said(&session_values(&row, &policy, false)), [false]);
    row.sessions = ["Claude", "Pi", "Codex"]
        .into_iter()
        .map(|harness| SessionView {
            id: harness.into(),
            harness: harness.into(),
            live: true,
            ..Default::default()
        })
        .collect();
    let on = said(&session_values(&row, &policy, true));
    assert_eq!(on.iter().filter(|full| **full).count(), 2, "{on:?}");
    assert!(
        said(&session_values(&row, &policy, false))
            .iter()
            .all(|full| !full)
    );
}
