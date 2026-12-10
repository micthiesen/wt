use std::sync::Arc;

use ratatui::{Terminal, backend::TestBackend};
use wt_core::WorkStatusRecord;

use super::*;
use crate::render::details::test_support::*;
use crate::{Board, WorkPresentation};

#[test]
fn section_facts_agree_in_number() {
    let member = |flagged: bool| BoardRow {
        needs_attention: flagged,
        work: Some(WorkPresentation {
            effective_state: Some(WorkState::Working),
            stale: Some(flagged),
            ..Default::default()
        }),
        ..Default::default()
    };
    let one = section_screen(vec![member(true), member(false)], "manual").join("\n");
    assert!(one.contains("1 stale status · 1 needs attention"), "{one}");
    let two = section_screen(vec![member(true), member(true)], "manual").join("\n");
    assert!(two.contains("2 stale statuses · 2 need attention"), "{two}");
}

fn section_screen(rows: Vec<BoardRow>, key: &str) -> Vec<String> {
    let count = rows.len();
    let board = Board {
        rows,
        sections: vec![BoardSection {
            key: key.into(),
            title: "To Merge".into(),
            folded: true,
            rows: (0..count).collect(),
        }],
        ..Default::default()
    };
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
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    terminal
        .draw(|frame| render(frame, &mut model, frame.area()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..40)
        .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
        .collect()
}

#[test]
fn folded_section_lists_needs_human_notes_and_ranks_states() {
    let mut asking = row();
    asking.slug = "asking".into();
    asking.title = "Needs a credential".into();
    asking.work = Some(WorkPresentation {
        record: Some(WorkStatusRecord {
            note: Some("Need the staging API key from ops".into()),
            ..WorkStatusRecord::new(WorkState::NeedsHuman, "2026-10-09T00:00:00Z")
        }),
        effective_state: Some(WorkState::NeedsHuman),
        ..Default::default()
    });
    let mut gated = row();
    gated.slug = "gated".into();
    gated
        .work
        .as_mut()
        .unwrap()
        .record
        .as_mut()
        .unwrap()
        .blocked_on = Some("release approval".into());
    let mut working = row();
    working.work.as_mut().unwrap().effective_state = Some(WorkState::Working);
    let lines = section_screen(vec![gated, asking, working], "manual");
    // Collapsed, the facts count what blocks; the notes wait for `V`.
    let text = lines.join("\n").replace('\u{a0}', " ");
    assert!(text.contains("1 blocked on you"), "{text}");
    assert!(text.contains("1 gated"), "{text}");
    assert!(!text.contains("Need the staging API key"), "{text}");
    assert!(lines[0].contains("To Merge · 3"), "{}", lines[0]);
    let rollup = find(&lines, "needs-human");
    let ready = rollup.find("ready").unwrap();
    let human = rollup.find("needs-human").unwrap();
    let working = rollup.find("working").unwrap();
    assert!(ready < human && human < working, "{rollup}");
    find(
        &lines,
        "tab expand · V notes · y copy · L rename · D delete · J/K move",
    );

    // A block wt derives is named and ordered by wt too.
    let derived = section_screen(vec![row()], crate::LANDED_SECTION);
    assert!(!derived.join("\n").contains("J/K move"));
    find(&derived, "tab expand · V notes · y copy");
}
