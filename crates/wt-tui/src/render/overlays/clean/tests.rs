use super::fit_phrases;
use crate::cleanup::review_tests::{board, check, landed, screen};
use ratatui::{Terminal, backend::TestBackend};
use wt_core::{OwedState, VerifyStage};

fn phrases(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

#[test]
fn reasons_drop_whole_phrases_and_count_them_before_cutting_one() {
    let words = phrases(&["staging check due", "2 files changed", "PR #12 open"]);
    assert_eq!(
        fit_phrases(&words, 80),
        "staging check due, 2 files changed, PR #12 open"
    );
    assert_eq!(
        fit_phrases(&words, 40),
        "staging check due, 2 files changed … +1"
    );
    assert_eq!(fit_phrases(&words, 25), "staging check due … +2");
    // Not even the first fits: it is cut, and the count still shows.
    assert_eq!(fit_phrases(&words, 12), "staging… +2");
    assert_eq!(fit_phrases(&words, 3), "st…");
    assert_eq!(fit_phrases(&phrases(&["host unavailable"]), 8), "host un…");
}

/// The screen row that shows `needle`, which must be exactly one.
fn row_of<'a>(screen: &'a str, needle: &str) -> &'a str {
    let rows: Vec<_> = screen.lines().filter(|row| row.contains(needle)).collect();
    assert_eq!(rows.len(), 1, "{needle} on {} rows:\n{screen}", rows.len());
    rows[0]
}

#[test]
fn every_row_takes_one_line_with_its_title_and_one_reason() {
    let wide = screen(board(), 200, 50, &[]);
    assert!(wide.contains("6 to remove · 15 kept"), "{wide}");
    // Titles, not slugs, and a title's own colons stay in it.
    let digest = row_of(&wide, "Notifications: batch digest emails: one per d");
    assert!(
        digest.contains("production check after deploy, staging check at 12:30"),
        "{digest}"
    );
    assert!(!wide.contains("staged-both"), "{wide}");
    let many = row_of(&wide, "Search: index attachments and rank by recency");
    assert!(
        many.contains("staging check due, step due, production check after deploy"),
        "{many}"
    );
    assert!(
        row_of(&wide, "Sign-in remembers the last workspace across d").contains("PR #4211 merged"),
        "{wide}"
    );
    assert!(
        row_of(&wide, "Load test harness on the build host · Loadbox").contains("host unavailable")
    );
    for heading in [
        "Remove · 6",
        "Still owed · 6",
        "Local changes · 2",
        "Another branch has a PR · 1",
        "Never landed · 2 · remove with d",
        "Landing not proven · 1",
        "In progress · 1",
        "Cannot be read · 2",
    ] {
        row_of(&wide, heading);
    }
    assert!(wide.contains("V details"), "{wide}");

    // Narrower, a long row keeps one line: the reason gives way first,
    // counting what it left out, then the title.
    let narrow = screen(board(), 100, 30, &[]);
    let many = row_of(&narrow, "rank by recen");
    assert!(many.contains('…'), "{many}");
    assert!(many.contains("staging check due"), "{many}");
    assert!(many.contains("+2") || many.contains("+1"), "{many}");
}

#[test]
fn v_shows_every_reason_in_full_beneath_its_row_and_hides_them_again() {
    let shown = screen(board(), 200, 50, &['V']);
    assert!(
        shown.contains("· check: open /health on staging and confirm queue depth"),
        "{shown}"
    );
    assert!(shown.contains("V less"), "{shown}");
    let hidden = screen(board(), 200, 50, &['V', 'V']);
    assert!(!hidden.contains("· check: open /health"), "{hidden}");
    // Nothing in the expanded view repeats the boilerplate or a phrase.
    assert!(!shown.contains("still owes:"), "{shown}");
}

#[test]
fn tiny_terminals_still_draw_the_review_without_spilling() {
    for (width, height) in [(60, 16), (40, 10), (24, 8), (12, 5), (10, 4)] {
        let text = screen(board(), width, height, &[]);
        for row in text.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(row) <= width as usize,
                "{width}x{height}: {row}"
            );
        }
        if width >= 40 {
            assert!(text.contains("to remove"), "{width}x{height}:\n{text}");
        }
    }
}

#[test]
fn two_hundred_rows_collapse_long_groups_and_scroll_to_the_end() {
    let mut big = board();
    big.rows.clear();
    for index in 0..120 {
        let mut row = landed(&format!("owed-{index}"), &format!("Owed row {index}"));
        row.owes = vec![check(
            OwedState::Due,
            VerifyStage::Staging,
            crate::OwedBlock::Due,
            "check",
        )];
        big.rows.push(row);
    }
    for index in 0..80 {
        big.rows.push(landed(
            &format!("done-{index}"),
            &format!("Done row {index}"),
        ));
    }
    let big = crate::cleanup::sessions_read(big);
    let text = screen(big.clone(), 120, 40, &[]);
    assert!(
        text.contains("80 to remove · 120 kept: 120 still owed"),
        "{text}"
    );
    // Every removal is listed: the confirmation shows all it does.
    let bottom = screen(big.clone(), 120, 40, &['G']);
    assert!(bottom.contains("Owed row 4"), "{bottom}");
    assert!(bottom.contains("+115 more · V shows all"), "{bottom}");
    assert!(
        bottom.contains("Each removal checks current state again"),
        "{bottom}"
    );
    assert!(!bottom.contains("Owed row 119"), "{bottom}");
    let all = screen(big, 120, 40, &['V', 'G']);
    assert!(all.contains("Owed row 119"), "{all}");
    assert!(!all.contains("more · V shows all"), "{all}");
}

#[test]
fn a_summary_that_does_not_fit_leaves_the_counts_to_the_headings() {
    let wide = screen(board(), 200, 50, &[]);
    let narrow = screen(board(), 80, 24, &[]);
    for text in [&wide, &narrow] {
        let summary = row_of(text, "6 to remove · 15 kept");
        assert!(!summary.contains("still owed,"), "{summary}");
    }
    // A review whose summary fits says it all on one line.
    let mut small = board();
    small
        .rows
        .retain(|row| row.slug == "dirty" || row.slug == "ship-login");
    small.host_errors.clear();
    let text = screen(small, 200, 50, &[]);
    row_of(&text, "1 to remove · 1 kept: 1 with changes");
}

#[test]
fn v_shows_a_long_owed_note_whole_wrapped_at_the_dialog_width() {
    let note = "sign in with Google on staging, revoke the grant, confirm the reconnect prompt appears and the calendar resyncs within a minute";
    let mut row = landed("land-staging", "Reconnect Google after a revoke");
    row.owes = vec![check(
        OwedState::Due,
        VerifyStage::Staging,
        crate::OwedBlock::Due,
        note,
    )];
    let mut board = board();
    board.rows = vec![row, landed("done", "Done")];
    board.host_errors.clear();
    let board = crate::cleanup::sessions_read(board);
    for (width, height) in [(200, 50), (100, 30), (60, 30)] {
        let text = screen(board.clone(), width, height, &['V']);
        // The note wraps at the dialog's width, every word of it shown.
        for word in note.split_whitespace().chain(["11:36)"]) {
            assert!(text.contains(word), "{width}x{height}: {word}\n{text}");
        }
        assert!(!text.contains(" …"), "{width}x{height}:\n{text}");
    }
}

/// Rows with IDs: the dialog is as wide as its rows with their ID column,
/// so a reason with room beside it is never cut, and a kept row's reason
/// is the colour of the group heading above it.
#[test]
fn rows_with_ids_keep_their_reasons_whole_in_their_groups_colour() {
    let id = |text: &str| wt_core::WorktreeId::parse(text);
    let mut done = landed("done", "Landed work, nothing left behind");
    done.id = id("Q7");
    let mut asks = landed("asks", "Landed work that still needs a person");
    asks.id = id("TV");
    asks.work = Some(crate::WorkPresentation {
        effective_state: Some(wt_core::WorkState::NeedsHuman),
        ..Default::default()
    });
    let mut changed = landed("changed", "Landed work, then kept going");
    changed.id = id("4E");
    changed.git.tracked_changes = Some(1);
    changed.git.untracked_files = Some(1);
    let board = crate::cleanup::sessions_read(crate::Board {
        rows: vec![done, asks, changed],
        ..Default::default()
    });
    let mut model = crate::Model {
        board: std::sync::Arc::new(board),
        ..Default::default()
    };
    model.input(
        crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('c')),
        45,
    );
    let mut terminal = Terminal::new(TestBackend::new(150, 45)).unwrap();
    terminal
        .draw(|frame| crate::render::render(frame, &mut model))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let screen = rows.join("\n");
    let changes = rows
        .iter()
        .find(|row| row.contains("1 file changed"))
        .unwrap();
    assert!(
        changes.contains("1 file changed + 1 untracked "),
        "{screen}"
    );
    let (y, row) = rows
        .iter()
        .enumerate()
        .find(|(_, row)| row.contains("needs a person  needs you"))
        .unwrap();
    let x = row.find("  needs you").map(|at| at + 2).unwrap();
    let x = row[..x].chars().count() as u16;
    assert_eq!(
        buffer[(x, y as u16)].fg,
        crate::badges::LandedNeed::Human.color(),
        "{screen}"
    );
}
