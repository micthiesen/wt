//! J and K: the row moves at the keypress, each press carries the layout
//! the person saw, and the host's answers settle it in whatever order they
//! arrive.

use crossterm::event::{KeyCode, KeyEvent};
use wt_runtime::{SourceSnapshot, SourceState, Stamp};

use super::*;
use crate::{LayoutChange, MutationKind, ReorderStep, ReplyOutcome, UiAction, UiReply};

fn rows(keys: &[&str]) -> Vec<BoardRow> {
    keys.iter()
        .map(|key| BoardRow {
            key: (*key).into(),
            slug: (*key).into(),
            title: (*key).into(),
            branch: format!("branch-{key}"),
            ..BoardRow::default()
        })
        .collect()
}

/// A board whose sections list their rows by key, in the order drawn.
fn board(sections: &[(&str, &[&str])]) -> Board {
    let keys: Vec<&str> = sections
        .iter()
        .flat_map(|(_, keys)| keys.iter().copied())
        .collect();
    let mut all = keys.clone();
    // Row indices do not follow the layout: a snapshot lists the same rows
    // in one order however its sections arrange them.
    all.sort_unstable();
    Board {
        rows: rows(&all),
        sections: sections
            .iter()
            .map(|(name, keys)| BoardSection {
                key: (*name).into(),
                title: (*name).into(),
                folded: false,
                rows: keys
                    .iter()
                    .map(|key| all.iter().position(|row| row == key).unwrap())
                    .collect(),
            })
            .collect(),
        ..Board::default()
    }
}

/// A metadata read that started now.
fn read(board: Board) -> SourceSnapshot<Board> {
    // Reads and writes are ordered by their stamps; keep them apart.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let snapshot =
        SourceSnapshot::test_live(Some(board), SourceState::Ready, wt_core::Domain::Metadata);
    std::thread::sleep(std::time::Duration::from_millis(2));
    snapshot
}

fn drawn(model: &Model, section: &str) -> Vec<String> {
    model
        .board
        .sections
        .iter()
        .find(|drawn| drawn.key == section)
        .map(|drawn| {
            drawn
                .rows
                .iter()
                .map(|&row| model.board.rows[row].key.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn sections(model: &Model) -> Vec<String> {
    model
        .board
        .sections
        .iter()
        .map(|section| section.key.clone())
        .collect()
}

/// Press J or K and send the request it makes, as the terminal does.
fn press(model: &mut Model, letter: char, id: u64) -> UiAction {
    let InputResult::Action(action) = model.input(KeyEvent::from(KeyCode::Char(letter)), 20) else {
        panic!(
            "{letter} must send a request, said {:?}",
            model.toast.as_ref().map(|(text, _)| text)
        );
    };
    let action = model.resolve(action);
    model.begin_action(id, &action);
    action
}

fn refused(model: &mut Model, letter: char) -> String {
    assert_eq!(
        model.input(KeyEvent::from(KeyCode::Char(letter)), 20),
        InputResult::Draw
    );
    model.toast.clone().expect("a refusal says why").0
}

fn accepted(model: &mut Model, id: u64) {
    model.reply(UiReply {
        operation_id: Some(id),
        outcome: Some(ReplyOutcome::Accepted(Stamp::now())),
        ..Default::default()
    });
}

/// No press was refused, and none was given up on as not shown.
fn assert_nothing_went_wrong(model: &Model) {
    assert!(
        !matches!(
            model.toast,
            Some((_, ToastTone::Failed | ToastTone::Notice))
        ),
        "{:?}",
        model.toast
    );
}

fn selected(model: &Model) -> &str {
    model.selected_row().map_or("", |row| row.key.as_str())
}

fn units_seen(action: &UiAction) -> Vec<String> {
    match action {
        UiAction::Reorder {
            step: ReorderStep::Pass { units, .. } | ReorderStep::Cross { units, .. },
            ..
        } => units.clone(),
        other => panic!("not a row move: {other:?}"),
    }
}

#[test]
fn a_burst_of_presses_moves_the_row_at_each_press_and_never_bounces() {
    let stored = board(&[("One", &["a", "b", "c", "d"]), ("Two", &["e"])]);
    let mut model = Model::default();
    model.apply(read(stored.clone()));
    model.select(model.row_position("a").unwrap());

    // Each press shows at once, and carries the order the one before left.
    let first = press(&mut model, 'J', 1);
    assert_eq!(drawn(&model, "One"), ["b", "a", "c", "d"]);
    assert_eq!(units_seen(&first), ["a", "b", "c", "d"]);
    let second = press(&mut model, 'J', 2);
    assert_eq!(drawn(&model, "One"), ["b", "c", "a", "d"]);
    assert_eq!(units_seen(&second), ["b", "a", "c", "d"]);
    assert_eq!(
        second,
        UiAction::Reorder {
            key: Some("a".into()),
            section: "One".into(),
            down: true,
            step: ReorderStep::Pass {
                unit: "a".into(),
                past: "c".into(),
                units: vec!["b".into(), "a".into(), "c".into(), "d".into()],
            },
        }
    );
    let third = press(&mut model, 'J', 3);
    assert_eq!(drawn(&model, "One"), ["b", "c", "d", "a"]);
    assert_eq!(units_seen(&third), ["b", "c", "a", "d"]);
    assert_eq!(selected(&model), "a");

    // A read from before any of it lands between presses and answers.
    model.apply(read(stored.clone()));
    assert_eq!(drawn(&model, "One"), ["b", "c", "d", "a"]);

    // The host is slow and its answers arrive out of order. The burst is
    // one claim, accepted with its last press; a read that started before
    // that cannot settle it, even one that already shows it.
    let early = read(board(&[("One", &["b", "c", "d", "a"]), ("Two", &["e"])]));
    accepted(&mut model, 3);
    accepted(&mut model, 1);
    model.apply(early);
    assert_eq!(model.pending.len(), 1);
    assert_eq!(drawn(&model, "One"), ["b", "c", "d", "a"]);
    // A read that shows only the first press does not settle it either.
    model.apply(read(board(&[
        ("One", &["b", "a", "c", "d"]),
        ("Two", &["e"]),
    ])));
    assert_eq!(model.pending.len(), 1);
    assert_eq!(drawn(&model, "One"), ["b", "c", "d", "a"]);
    accepted(&mut model, 2);
    model.apply(read(board(&[
        ("One", &["b", "c", "d", "a"]),
        ("Two", &["e"]),
    ])));
    assert!(model.pending.is_empty());
    assert_eq!(drawn(&model, "One"), ["b", "c", "d", "a"]);
    assert_eq!(selected(&model), "a");
    assert_nothing_went_wrong(&model);
}

#[test]
fn a_refused_press_shows_the_stored_order_again() {
    let stored = board(&[("One", &["a", "b", "c", "d"])]);
    let mut model = Model::default();
    model.apply(read(stored));
    model.select(model.row_position("a").unwrap());
    press(&mut model, 'J', 1);
    press(&mut model, 'J', 2);
    assert_eq!(drawn(&model, "One"), ["b", "c", "a", "d"]);
    // Another process reordered the section first: the host refuses both
    // presses, the second because it was resolved on top of the first.
    for id in [1, 2] {
        model.reply(UiReply {
            operation_id: Some(id),
            ..UiReply::stale("Changed since you looked: a and b have changed places")
        });
    }
    assert!(model.pending.is_empty());
    assert_eq!(drawn(&model, "One"), ["a", "b", "c", "d"]);
    assert_eq!(
        model.toast.as_ref().map(|(_, tone)| *tone),
        Some(ToastTone::Failed)
    );
    // The read the host starts after a refusal shows what is stored.
    model.apply(read(board(&[("One", &["d", "a", "b", "c"])])));
    assert_eq!(drawn(&model, "One"), ["d", "a", "b", "c"]);
    assert_eq!(selected(&model), "a");
}

#[test]
fn moving_a_row_back_replaces_the_press_it_undoes() {
    let stored = board(&[("One", &["a", "b", "c"])]);
    let mut model = Model::default();
    model.apply(read(stored.clone()));
    model.select(model.row_position("a").unwrap());
    press(&mut model, 'J', 1);
    assert_eq!(drawn(&model, "One"), ["b", "a", "c"]);
    // The other row of the pair moves back down past it: one claim about
    // the two remains, the newer one.
    model.select(model.row_position("b").unwrap());
    press(&mut model, 'J', 2);
    assert_eq!(drawn(&model, "One"), ["a", "b", "c"]);
    assert_eq!(model.pending.len(), 1);
    accepted(&mut model, 1);
    accepted(&mut model, 2);
    model.apply(read(stored));
    assert!(model.pending.is_empty());
    assert_nothing_went_wrong(&model);

    // Presses on other rows join the burst: one claim carries them all.
    press(&mut model, 'J', 3);
    model.select(model.row_position("a").unwrap());
    press(&mut model, 'J', 4);
    assert_eq!(drawn(&model, "One"), ["c", "a", "b"]);
    assert_eq!(model.pending.len(), 1);
}

/// A section with no row on screen is not drawn, so it is never where a
/// press lands: the row crosses into the next section drawn.
#[test]
fn a_press_at_the_edge_enters_the_next_section_drawn_and_keeps_going() {
    let stored = board(&[("One", &["a", "b"]), ("Empty", &[]), ("Two", &["c", "d"])]);
    let mut model = Model::default();
    model.apply(read(stored));
    model.select(model.row_position("b").unwrap());
    let cross = press(&mut model, 'J', 1);
    assert_eq!(
        cross,
        UiAction::Reorder {
            key: Some("b".into()),
            section: "One".into(),
            down: true,
            step: ReorderStep::Cross {
                unit: "b".into(),
                rows: vec!["b".into()],
                units: vec!["a".into(), "b".into()],
                to: "Two".into(),
                to_units: vec!["c".into(), "d".into()],
                meeting: Default::default(),
            },
        }
    );
    assert_eq!(drawn(&model, "Two"), ["b", "c", "d"]);
    assert!(drawn(&model, "Empty").is_empty());
    // Past the first row of Two: each press is resolved in the section the
    // last one showed.
    let swap = press(&mut model, 'J', 2);
    assert_eq!(units_seen(&swap), ["b", "c", "d"]);
    assert_eq!(drawn(&model, "Two"), ["c", "b", "d"]);
    assert_eq!(drawn(&model, "One"), ["a"]);
    assert_eq!(selected(&model), "b");
    // One claim says where the row is filed, however often it crossed.
    assert_eq!(model.pending.len(), 1);

    // Back up: to the top of Two, then out of it to the bottom of One.
    press(&mut model, 'K', 3);
    assert_eq!(drawn(&model, "Two"), ["b", "c", "d"]);
    press(&mut model, 'K', 4);
    assert_eq!(drawn(&model, "One"), ["a", "b"]);
    assert_eq!(drawn(&model, "Two"), ["c", "d"]);
    for id in 1..=4 {
        accepted(&mut model, id);
    }
    model.apply(read(board(&[
        ("One", &["a", "b"]),
        ("Empty", &[]),
        ("Two", &["c", "d"]),
    ])));
    assert!(model.pending.is_empty());
    assert_nothing_went_wrong(&model);
    assert_eq!(selected(&model), "b");
}

#[test]
fn a_stack_moves_as_one_unit_and_a_member_filed_elsewhere_moves_alone() {
    let mut stored = board(&[("One", &["root", "child", "x"]), ("Two", &["split", "y"])]);
    for row in &mut stored.rows {
        if row.key == "child" || row.key == "split" {
            row.stack_parent = Some("root".into());
            row.stack_index = if row.key == "child" { 1 } else { 2 };
        }
    }
    let mut model = Model::default();
    model.apply(read(stored));
    // From a member, the whole unit passes its neighbour.
    model.select(model.row_position("child").unwrap());
    let action = press(&mut model, 'J', 1);
    assert_eq!(units_seen(&action), ["root", "x"]);
    assert_eq!(drawn(&model, "One"), ["x", "root", "child"]);
    assert_eq!(selected(&model), "child");
    let UiAction::Reorder {
        step: ReorderStep::Cross { unit, rows, to, .. },
        ..
    } = press(&mut model, 'J', 2)
    else {
        panic!("the unit leaves at the edge");
    };
    assert_eq!((unit.as_str(), to.as_str()), ("root", "Two"));
    assert_eq!(rows, ["root", "child"]);
    // Drawn with its root again, the split member is part of the unit.
    assert_eq!(drawn(&model, "Two"), ["root", "child", "split", "y"]);
    let action = press(&mut model, 'J', 3);
    assert_eq!(units_seen(&action), ["root", "y"]);
    assert_eq!(drawn(&model, "Two"), ["y", "root", "child", "split"]);
}

#[test]
fn a_member_whose_root_is_filed_elsewhere_is_a_unit_of_its_own() {
    let mut stored = board(&[("One", &["root"]), ("Two", &["split", "y"])]);
    for row in &mut stored.rows {
        if row.key == "split" {
            row.stack_parent = Some("root".into());
        }
    }
    let mut model = Model::default();
    model.apply(read(stored));
    model.select(model.row_position("split").unwrap());
    let action = press(&mut model, 'J', 1);
    assert_eq!(units_seen(&action), ["split", "y"]);
    assert_eq!(drawn(&model, "Two"), ["y", "split"]);
    assert_eq!(drawn(&model, "One"), ["root"]);
}

#[test]
fn a_reorder_only_exchanges_neighbours_of_one_status() {
    let mut stored = board(&[("One", &["a", "b", "c"])]);
    stored.rows[0].work_rank = 1;
    stored.rows[1].work_rank = 1;
    stored.rows[2].work_rank = 4;
    let mut model = Model::default();
    model.apply(read(stored.clone()));
    model.select(model.row_position("b").unwrap());
    assert_eq!(refused(&mut model, 'J'), crate::STATUS_SORT_PINS);
    assert!(model.pending.is_empty());
    assert_eq!(drawn(&model, "One"), ["a", "b", "c"]);
    press(&mut model, 'K', 1);
    assert_eq!(drawn(&model, "One"), ["b", "a", "c"]);
}

#[test]
fn rows_wt_places_itself_are_not_reordered_and_nothing_enters_their_groups() {
    let mut stored = Board {
        sections: vec![
            BoardSection {
                key: "One".into(),
                title: "One".into(),
                rows: vec![0, 1],
                ..Default::default()
            },
            BoardSection {
                key: crate::LANDED_SECTION.into(),
                title: crate::LANDED_TITLE.into(),
                rows: vec![2],
                ..Default::default()
            },
        ],
        rows: rows(&["a", "going", "landed"]),
        ..Board::default()
    };
    // A row being removed stays in its section, crossed out.
    stored.rows[1].removal = Some(crate::RemovalView::default());
    let mut model = Model::default();
    model.apply(read(stored));
    // The last filed row has nowhere further down to go.
    model.select(model.row_position("a").unwrap());
    assert_eq!(refused(&mut model, 'K'), "already at top");
    model.select(model.row_position("going").unwrap());
    assert_eq!(
        refused(&mut model, 'J'),
        "Rows being removed do not reorder"
    );
    model.select(model.row_position("landed").unwrap());
    assert!(refused(&mut model, 'K').starts_with("Landed is derived"));
    assert!(model.pending.is_empty());
    assert!(model.pending_selection.is_none());
}

#[test]
fn a_section_header_moves_at_the_keypress_and_carries_the_order_seen() {
    // A header is a cursor stop while its section is folded or empty.
    let folded = |mut board: Board| {
        for section in &mut board.sections {
            section.folded = true;
        }
        board
    };
    // Four is stored with no row on screen: it is not drawn, so it is not
    // among the sections seen and no press moves past it.
    let stored = folded(board(&[
        ("One", &["a"]),
        ("Two", &["b"]),
        ("Four", &[]),
        ("Three", &["c"]),
    ]));
    let mut model = Model::default();
    model.apply(read(stored.clone()));
    model.select(model.section_position("One").unwrap());
    let first = press(&mut model, 'J', 1);
    assert_eq!(sections(&model), ["Two", "One", "Four", "Three"]);
    assert_eq!(
        first,
        UiAction::Reorder {
            key: None,
            section: "One".into(),
            down: true,
            step: ReorderStep::Section {
                past: "Two".into(),
                sections: vec!["One".into(), "Two".into(), "Three".into()],
            },
        }
    );
    model.select(model.section_position("One").unwrap());
    let UiAction::Reorder {
        step: ReorderStep::Section {
            past,
            sections: seen,
        },
        ..
    } = press(&mut model, 'J', 2)
    else {
        panic!("a header press moves the section");
    };
    assert_eq!(past, "Three");
    assert_eq!(seen, ["Two", "One", "Three"]);
    assert_eq!(sections(&model), ["Two", "Four", "Three", "One"]);
    // An older read keeps showing both; the confirming one settles them.
    model.apply(read(stored));
    assert_eq!(sections(&model), ["Two", "Four", "Three", "One"]);
    accepted(&mut model, 2);
    accepted(&mut model, 1);
    model.apply(read(folded(board(&[
        ("Two", &["b"]),
        ("Four", &[]),
        ("Three", &["c"]),
        ("One", &["a"]),
    ]))));
    assert!(model.pending.is_empty());
    assert_eq!(sections(&model), ["Two", "Four", "Three", "One"]);
    assert_nothing_went_wrong(&model);
}

#[test]
fn a_row_still_being_created_is_not_a_unit_and_keeps_its_place() {
    let mut stored = board(&[("One", &["a", "b", "new"])]);
    let placeholder = stored.rows.iter().position(|row| row.key == "new").unwrap();
    stored.rows[placeholder].pending_creation = true;
    stored.sections[0].rows = vec![0, placeholder, 1];
    let mut model = Model::default();
    model.apply(read(stored));
    model.select(model.row_position("a").unwrap());
    let action = press(&mut model, 'J', 1);
    assert_eq!(units_seen(&action), ["a", "b"]);
    assert_eq!(drawn(&model, "One"), ["new", "b", "a"]);
    let pending: Vec<_> = model.pending.mutations().collect();
    assert!(matches!(
        pending[0].kind,
        MutationKind::Layout(LayoutChange::Pass { .. })
    ));
}

#[test]
fn a_remote_rows_layout_is_confirmed_by_the_controller_from_the_first_press() {
    let remote = "@remote/box/far";
    let at = |section: &str| {
        let mut sections = vec![("One", vec!["a"]), ("Two", vec!["t"])];
        for (name, rows) in &mut sections {
            if *name == section {
                rows.push(remote);
            }
        }
        let sections: Vec<(&str, &[&str])> = sections
            .iter()
            .map(|(name, rows)| (*name, rows.as_slice()))
            .collect();
        let mut board = board(&sections);
        board.rows[0].host = Some("box".into());
        board
    };
    let mut model = Model::default();
    model.apply(read(at("One")));
    model.select(model.row_position(remote).unwrap());
    press(&mut model, 'J', 1);
    assert_eq!(drawn(&model, "Two"), [remote, "t"]);
    accepted(&mut model, 1);
    // The second crossing replaces the first, accepted or not: both say
    // where the row is filed, and the controller stores that for every host.
    press(&mut model, 'K', 2);
    assert_eq!(model.pending.len(), 1);
    assert_eq!(drawn(&model, "One"), ["a", remote]);
    accepted(&mut model, 2);
    model.apply(read(at("One")));
    assert!(model.pending.is_empty());
    assert_eq!(drawn(&model, "One"), ["a", remote]);
    assert_nothing_went_wrong(&model);
}

/// A row of another listed repository is stored by that repository's
/// service, whose accept stamp is on its own clock: only its read of the
/// layout confirms the move, and the board's own reads never do.
#[test]
fn another_repositorys_row_is_confirmed_by_that_repositorys_read() {
    let (far, near) = ("@remote/box/far", "@remote/box/near");
    let at = |order: &[&str]| {
        let mut board = board(&[("One", order)]);
        for row in &mut board.rows {
            row.host = Some("box".into());
        }
        board
    };
    let theirs = wt_runtime::Stamp::process_epoch() ^ 2;
    let mut model = Model::default();
    model.apply(read(at(&[far, near])));
    model.select(model.row_position(far).unwrap());
    press(&mut model, 'J', 1);
    assert_eq!(drawn(&model, "One"), [near, far]);
    model.reply(UiReply {
        operation_id: Some(1),
        outcome: Some(ReplyOutcome::Accepted(Stamp::on_clock_for_test(theirs, 10))),
        ..Default::default()
    });
    model.apply(read(at(&[near, far])));
    assert_eq!(model.pending.len(), 1, "this board's read proves nothing");
    let mut seen = at(&[near, far]);
    let read_there =
        wt_runtime::KeyedStamps::new(Stamp::on_clock_for_test(theirs, 50), Default::default());
    seen.host_domains.insert(
        "box".into(),
        SourceSnapshot::test_live(Some(()), SourceState::Ready, wt_core::Domain::Metadata)
            .test_keyed(wt_core::Domain::Metadata, read_there)
            .domains()
            .clone(),
    );
    model.apply(read(seen));
    assert!(model.pending.is_empty(), "its own read settled it");
    assert_eq!(drawn(&model, "One"), [near, far]);
    assert_nothing_went_wrong(&model);
}

#[test]
fn a_refused_crossing_leaves_the_cursor_on_the_row_that_did_not_move() {
    let stored = board(&[("One", &["a", "b"]), ("Two", &["c", "d"])]);
    let mut model = Model::default();
    model.apply(read(stored));
    model.select(model.row_position("b").unwrap());
    press(&mut model, 'J', 1);
    assert_eq!(drawn(&model, "Two"), ["b", "c", "d"]);
    assert_eq!(selected(&model), "b");
    // Refused: the row is back in the section it never left, and so is the
    // cursor. On "c", a held J would have moved that row next.
    model.reply(UiReply {
        operation_id: Some(1),
        ..UiReply::stale("Changed since you looked: b is filed elsewhere now")
    });
    assert!(model.pending.is_empty());
    assert_eq!(drawn(&model, "One"), ["a", "b"]);
    assert_eq!(selected(&model), "b");
    // The same for a notice, which answers a press that moved nothing.
    press(&mut model, 'J', 2);
    model.reply(UiReply {
        operation_id: Some(2),
        notice: true,
        ..UiReply::no_change("status sort pins this row")
    });
    assert_eq!(selected(&model), "b");
    // A cursor the person moved away meanwhile stays where they put it.
    press(&mut model, 'J', 3);
    model.select(model.row_position("d").unwrap());
    model.reply(UiReply {
        operation_id: Some(3),
        ..UiReply::stale("Changed since you looked")
    });
    assert_eq!(selected(&model), "d");
}

#[test]
fn a_row_still_being_created_does_not_move_its_section() {
    let mut stored = board(&[("One", &["new"]), ("Two", &["b"])]);
    stored.rows[1].pending_creation = true;
    let mut model = Model::default();
    model.apply(read(stored));
    model.select(model.row_position("new").unwrap());
    for key in ['J', 'K'] {
        assert!(refused(&mut model, key).contains("still being created"));
    }
    assert!(model.pending.is_empty());
    assert_eq!(sections(&model), ["One", "Two"]);
    assert_eq!(selected(&model), "new");
}

#[test]
fn a_stack_that_crosses_twice_from_different_rows_is_one_claim() {
    let mut stored = board(&[
        ("One", &["a"]),
        ("Two", &["child", "root"]),
        ("Three", &["z"]),
    ]);
    stored.sections[1].rows.reverse();
    for row in &mut stored.rows {
        if row.key == "child" {
            row.stack_parent = Some("root".into());
        }
    }
    let mut model = Model::default();
    model.apply(read(stored));
    assert_eq!(drawn(&model, "Two"), ["root", "child"]);
    model.select(model.row_position("root").unwrap());
    press(&mut model, 'J', 1);
    assert_eq!(drawn(&model, "Three"), ["root", "child", "z"]);
    // From the other row of the stack, before the first crossing settles.
    // Two has no row left on screen, so the way back up is One.
    model.select(model.row_position("child").unwrap());
    press(&mut model, 'K', 2);
    assert_eq!(model.pending.len(), 1);
    assert_eq!(drawn(&model, "One"), ["a", "root", "child"]);
    accepted(&mut model, 1);
    accepted(&mut model, 2);
    let mut settled = board(&[
        ("One", &["a", "child", "root"]),
        ("Two", &[]),
        ("Three", &["z"]),
    ]);
    settled.sections[0].rows[1..].reverse();
    for row in &mut settled.rows {
        if row.key == "child" {
            row.stack_parent = Some("root".into());
        }
    }
    model.apply(read(settled));
    assert!(model.pending.is_empty());
    assert_eq!(drawn(&model, "One"), ["a", "root", "child"]);
    assert_nothing_went_wrong(&model);
}

#[test]
fn a_crossing_is_shown_where_its_status_is_drawn() {
    let ranked = |sections: &[(&str, &[&str])]| {
        let mut board = board(sections);
        for row in &mut board.rows {
            // The second letter of a key is its status here.
            row.work_rank = row.key.as_bytes()[1] - b'0';
            row.work = Some(crate::WorkPresentation {
                record: Some(wt_core::WorkStatusRecord::new(
                    wt_core::WorkState::Review,
                    "2026-10-11T00:00:00Z",
                )),
                ..Default::default()
            });
        }
        // Created from the board and not started: drawn behind "y2".
        if let Some(row) = board.rows.iter_mut().find(|row| row.key == "w9") {
            row.work = None;
            row.creation_placement = Some(crate::CreatePlacement {
                section: Some("Two".into()),
                after: Some("y2".into()),
                unfiled: false,
            });
        }
        board
    };
    let stored = ranked(&[
        ("One", &["a2"]),
        ("Two", &["x1", "y2", "w9", "z3"]),
        ("Three", &["b2"]),
    ]);
    // Entering at the top: first of its own status, not first of the section.
    let mut model = Model::default();
    model.apply(read(stored.clone()));
    model.select(model.row_position("a2").unwrap());
    press(&mut model, 'J', 1);
    assert_eq!(drawn(&model, "Two"), ["x1", "a2", "y2", "w9", "z3"]);
    // The next press is resolved from where the row will be drawn.
    let next = press(&mut model, 'J', 2);
    assert_eq!(units_seen(&next), ["x1", "a2", "y2", "w9", "z3"]);
    assert_eq!(drawn(&model, "Two"), ["x1", "y2", "a2", "w9", "z3"]);
    // Entering at the bottom: last of its status, behind the row that
    // still follows the last of them from its creation.
    let mut model = Model::default();
    model.apply(read(stored.clone()));
    model.select(model.row_position("b2").unwrap());
    press(&mut model, 'K', 1);
    assert_eq!(drawn(&model, "Two"), ["x1", "y2", "w9", "b2", "z3"]);
}

/// Move `key` with the section picker, as request `id`.
fn file_in(model: &mut Model, key: &str, section: &str, id: u64) {
    model.begin_action(
        id,
        &UiAction::MoveSection {
            key: key.into(),
            section: Some(section.into()),
            seen: None,
        },
    );
}

fn refuse(model: &mut Model, id: u64) {
    model.reply(UiReply {
        operation_id: Some(id),
        ..UiReply::stale("Changed since you looked: a and b have changed places")
    });
}

#[test]
fn a_row_filed_from_the_menu_after_it_crossed_is_shown_where_it_was_filed() {
    let mut model = Model::default();
    model.apply(read(board(&[
        ("One", &["a", "b"]),
        ("Two", &["c"]),
        ("Three", &["d"]),
    ])));
    model.select(model.row_position("b").unwrap());
    press(&mut model, 'J', 1);
    assert_eq!(drawn(&model, "Two"), ["b", "c"]);
    file_in(&mut model, "b", "Three", 2);
    assert_eq!(drawn(&model, "Three"), ["d", "b"]);
    accepted(&mut model, 1);
    accepted(&mut model, 2);
    model.apply(read(board(&[
        ("One", &["a"]),
        ("Two", &["c"]),
        ("Three", &["d", "b"]),
    ])));
    assert!(model.pending.is_empty());
    assert_eq!(drawn(&model, "Three"), ["d", "b"]);
    assert_eq!(drawn(&model, "Two"), ["c"]);
}

#[test]
fn a_row_that_crosses_after_it_was_filed_from_the_menu_is_shown_where_it_crossed() {
    let mut model = Model::default();
    model.apply(read(board(&[("One", &["a", "b"]), ("Two", &["c"])])));
    file_in(&mut model, "a", "Two", 1);
    assert_eq!(drawn(&model, "Two"), ["c", "a"]);
    model.select(model.row_position("a").unwrap());
    press(&mut model, 'K', 2);
    assert_eq!(drawn(&model, "Two"), ["a", "c"]);
    press(&mut model, 'K', 3);
    assert_eq!(drawn(&model, "One"), ["b", "a"]);
    for id in 1..=3 {
        accepted(&mut model, id);
    }
    model.apply(read(board(&[("One", &["b", "a"]), ("Two", &["c"])])));
    assert!(model.pending.is_empty());
    assert_eq!(drawn(&model, "One"), ["b", "a"]);
    assert_eq!(drawn(&model, "Two"), ["c"]);
}

#[test]
fn a_refused_last_press_keeps_the_presses_before_it_shown() {
    let stored = board(&[("One", &["a", "b", "c"])]);
    let mut model = Model::default();
    model.apply(read(stored));
    model.select(model.row_position("a").unwrap());
    press(&mut model, 'J', 1);
    press(&mut model, 'J', 2);
    assert_eq!(drawn(&model, "One"), ["b", "c", "a"]);
    accepted(&mut model, 1);
    refuse(&mut model, 2);
    // The first press is stored: no read since shows it, and it stays
    // shown rather than jumping back until one does.
    assert_eq!(drawn(&model, "One"), ["b", "a", "c"]);
    assert_eq!(model.pending.len(), 1);
    assert_eq!(selected(&model), "a");
    model.apply(read(board(&[("One", &["b", "a", "c"])])));
    assert!(model.pending.is_empty());
    assert_eq!(drawn(&model, "One"), ["b", "a", "c"]);
}

#[test]
fn a_refused_earlier_press_keeps_the_cursor_on_the_row_it_moved() {
    let stored = board(&[("One", &["a", "b", "c", "d"])]);
    let mut model = Model::default();
    model.apply(read(stored));
    model.select(model.row_position("a").unwrap());
    press(&mut model, 'J', 1);
    press(&mut model, 'J', 2);
    assert_eq!(drawn(&model, "One"), ["b", "c", "a", "d"]);
    refuse(&mut model, 1);
    assert_eq!(selected(&model), "a");
}

#[test]
fn a_refused_earlier_crossing_keeps_the_cursor_on_the_row_it_moved() {
    let mut model = Model::default();
    model.apply(read(board(&[("One", &["a", "b"]), ("Two", &["c", "d"])])));
    model.select(model.row_position("b").unwrap());
    press(&mut model, 'J', 1);
    press(&mut model, 'J', 2);
    assert_eq!(drawn(&model, "Two"), ["c", "b", "d"]);
    refuse(&mut model, 1);
    assert_eq!(selected(&model), "b");
}
