//! J and K end to end, over generated layouts, stacks, creation positions
//! and bursts of presses: the board prepared from the store, the press
//! resolved against what is on screen with every pending press shown, the
//! write as the host makes it from the step, and the next read. Every press
//! nobody raced must be stored, and no read may move a row the person
//! already saw move (AGENTS.md: "J/K carries a ReorderStep resolved against
//! the board on screen"; "Optimistic display uses only wt_runtime::Pending").
use std::time::Duration;

use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::time::Instant;
use wt_host::section_actions::{ReorderWritten, plan_reorder_write};
use wt_runtime::{Pending, Stamp};
use wt_sources::board_layout::prepare;
use wt_store::{LayoutChanged, RepositoryIdentity, Store};
use wt_tui::{Board, BoardRow, Effect, ReorderStep, UiAction, UiMutation, plan_reorder};

const TRUNK: &str = "main";
const NAMES: [&str; 3] = ["One", "Two", "Three"];
/// The one process clock the board and the host share in this test.
const CLOCK: u64 = 7;

#[derive(Clone, Debug)]
struct Row {
    section: usize,
    order: Option<u8>,
    /// The earlier row whose branch this one was forked from.
    base: Option<usize>,
    /// Still at its creation position: behind this earlier row, or at the
    /// top when `None`. Only for a row without an order.
    created_after: Option<Option<usize>>,
}

#[derive(Clone, Debug)]
struct Layout {
    sections: usize,
    rows: Vec<Row>,
}

fn layout() -> impl Strategy<Value = Layout> {
    (1..=3usize, 2..=7usize).prop_flat_map(move |(sections, count)| {
        let row = (
            0..=sections,
            proptest::option::weighted(0.7, any::<u8>()),
            proptest::option::weighted(0.35, any::<usize>()),
            proptest::option::weighted(0.3, proptest::option::weighted(0.7, any::<usize>())),
        )
            .prop_map(move |(section, order, base, created_after)| Row {
                section,
                order,
                base,
                created_after: if order.is_none() { created_after } else { None },
            });
        (Just(sections), proptest::collection::vec(row, count))
            .prop_map(|(sections, rows)| Layout { sections, rows })
    })
}

#[derive(Clone, Debug)]
enum Step {
    Press {
        row: usize,
        down: bool,
        header: bool,
    },
    Read,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => (any::<usize>(), any::<bool>(), proptest::bool::weighted(0.1))
            .prop_map(|(row, down, header)| Step::Press { row, down, header }),
        1 => Just(Step::Read),
    ]
}

fn key(row: usize) -> String {
    format!("w{row}")
}

fn earlier(index: usize, pick: usize) -> Option<usize> {
    (index > 0).then(|| pick % index)
}

fn state(layout: &Layout) -> Value {
    let mut slugs = serde_json::Map::new();
    for (index, row) in layout.rows.iter().enumerate() {
        let mut entry = json!({
            "section": (row.section > 0).then(|| NAMES[row.section - 1]),
            "order": row.order.map(f64::from),
            "baseBranch": row
                .base
                .and_then(|base| earlier(index, base))
                .map_or_else(|| TRUNK.to_owned(), |base| format!("b{base}")),
        });
        // wt files a new row behind a row of the section it is created in,
        // and restates what a row follows whenever that row leaves.
        if let Some(after) = row.created_after {
            let same: Vec<usize> = (0..index)
                .filter(|other| layout.rows[*other].section == row.section)
                .collect();
            let after = after
                .filter(|_| !same.is_empty())
                .map(|after| same[after % same.len()]);
            entry["creationAfter"] = json!(after.map(key));
        }
        slugs.insert(key(index), entry);
    }
    json!({"sectionsOrder": NAMES[..layout.sections], "slugs": slugs})
}

fn rows(layout: &Layout) -> Vec<BoardRow> {
    (0..layout.rows.len())
        .map(|index| BoardRow {
            key: key(index),
            slug: key(index),
            title: key(index),
            branch: format!("b{index}"),
            ..BoardRow::default()
        })
        .collect()
}

fn read(store: &mut Store, rows: &[BoardRow]) -> Board {
    let mut board = Board {
        rows: rows.to_vec(),
        ..Board::default()
    };
    prepare(&mut board, &store.read_wt_state().unwrap(), TRUNK);
    board
}

/// What the person sees: each section's rows by key, in order.
/// The sections drawn, with their rows: one with no row is not drawn.
fn seen(board: &Board) -> Vec<(String, Vec<String>)> {
    board
        .sections
        .iter()
        .filter(|section| section.drawn())
        .map(|section| {
            (
                section.key.clone(),
                section
                    .rows
                    .iter()
                    .map(|&row| board.rows[row].key.clone())
                    .collect(),
            )
        })
        .collect()
}

/// The host's write for a step: wt-host's own check and translation, with
/// this host's board giving each unit its band and creation position.
/// `Ok(Err(..))` is a refusal by the store, `Err` one by the host.
fn write(
    store: &mut Store,
    host: &Board,
    key: Option<&str>,
    section: &str,
    down: bool,
    step: &ReorderStep,
) -> Result<Result<ReorderWritten, LayoutChanged>, String> {
    let write = plan_reorder_write(key, section, down, step.clone(), host)
        .map_err(|error| format!("{error:#}"))?;
    Ok(write.write(store).unwrap())
}

fn run(layout: Layout, steps: Vec<Step>) -> Result<(), TestCaseError> {
    let (state, rows) = (state(&layout), rows(&layout));
    let rows = rows.as_slice();
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(
        temp.path().join("wt.sqlite"),
        RepositoryIdentity::new("repo", "/repo"),
    )
    .unwrap();
    store
        .write_repository_state_json(&state.to_string())
        .unwrap();
    let origin = Instant::now();
    let mut tick: i64 = 0;
    let mut confirmed = read(&mut store, rows);
    let mut pending: Pending<Board, UiMutation> = Pending::default();
    let mut presses: Vec<String> = Vec::new();
    for (op, step) in steps.into_iter().chain([Step::Read]).enumerate() {
        tick += 1;
        let now = origin + Duration::from_millis(tick as u64);
        let screen = pending.project(&confirmed);
        match step {
            Step::Press { row, down, header } => {
                let key = key(row % rows.len());
                let Some(section) = screen
                    .sections
                    .iter()
                    .find(|section| section.rows.iter().any(|&row| screen.rows[row].key == key))
                else {
                    continue;
                };
                let section = section.key.clone();
                let Ok(step) =
                    plan_reorder(&screen, (!header).then_some(key.as_str()), &section, down)
                else {
                    continue;
                };
                let action = UiAction::Reorder {
                    key: (!header).then_some(key.clone()),
                    section: section.clone(),
                    down,
                    step: step.clone(),
                };
                let Effect::Mutation(mutation) = action.effect(&screen) else {
                    return Err(TestCaseError::fail("a press must be shown"));
                };
                let op = op as u64;
                wt_tui::testing::begin_mutation(&mut pending, op, mutation, now);
                let screen = pending.project(&confirmed);
                let before = seen(&screen);
                presses.push(format!(
                    "{} {} in {:?}: {:?}",
                    key,
                    if down { "J" } else { "K" },
                    section,
                    step
                ));
                let outcome = write(
                    &mut store,
                    &confirmed,
                    (!header).then_some(key.as_str()),
                    &section,
                    down,
                    &step,
                );
                prop_assert!(
                    matches!(outcome, Ok(Ok(_))),
                    "the store refused a press nobody raced: {:?}
shown {:?}
presses {:#?}",
                    outcome,
                    before,
                    presses
                );
                tick += 1;
                pending.accept(op, Stamp::on_clock_for_test(CLOCK, tick), now);
            }
            Step::Read => {
                let shown = seen(&screen);
                confirmed = read(&mut store, rows);
                let expired = pending.settle(
                    &confirmed,
                    |_, _| Some(Stamp::on_clock_for_test(CLOCK, tick)),
                    now,
                );
                prop_assert!(expired.is_empty());
                let after = seen(&pending.project(&confirmed));
                prop_assert_eq!(
                    &after,
                    &shown,
                    "a read moved rows already shown moved
stored {:?}
presses {:#?}",
                    seen(&confirmed),
                    presses
                );
            }
        }
    }
    prop_assert!(
        pending.is_empty(),
        "a read after every write still left {} pending",
        pending.len()
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_burst_of_presses_is_stored_as_shown_and_no_read_moves_a_row_back(
        layout in layout(),
        steps in proptest::collection::vec(step(), 1..12),
    ) {
        run(layout, steps)?;
    }
}

/// Found by the property above. A row stacked on a row in another section
/// is pressed into that section, where it joins the stack; before a read,
/// the stack is pressed back out, taking the row with it. The second press
/// moves another unit than the first, and must still take over its claim,
/// or the read draws the row alone where the first press put it.
#[test]
fn moving_a_stack_away_after_one_of_its_rows_joined_it_keeps_the_row_with_it() {
    let layout = Layout {
        sections: 1,
        rows: vec![
            Row {
                section: 0,
                order: None,
                base: None,
                created_after: None,
            },
            Row {
                section: 1,
                order: None,
                base: Some(0),
                created_after: None,
            },
        ],
    };
    let steps = vec![
        Step::Press {
            row: 1,
            down: false,
            header: false,
        },
        Step::Press {
            row: 0,
            down: true,
            header: false,
        },
    ];
    run(layout, steps).unwrap();
}

/// Found by the property above. A later press on the same unit is shown
/// over a read from before both, so it must carry the earlier press, which
/// the store applied too. Here w0 crosses from One up into the Inbox, the
/// Inbox moves below One, w1 crosses up into One, and w0 follows it: the
/// store puts w0 behind w1, where it entered. Shown without its first
/// crossing, w0 is in One already and would keep its old place ahead of w1.
#[test]
fn a_row_that_crosses_out_and_back_is_shown_where_it_is_stored() {
    let unordered = |section| Row {
        section,
        order: None,
        base: None,
        created_after: None,
    };
    let layout = Layout {
        sections: 1,
        rows: vec![unordered(1), unordered(0)],
    };
    let steps = vec![
        Step::Press {
            row: 0,
            down: false,
            header: false,
        },
        Step::Press {
            row: 0,
            down: true,
            header: true,
        },
        Step::Press {
            row: 1,
            down: false,
            header: false,
        },
        Step::Press {
            row: 0,
            down: false,
            header: false,
        },
    ];
    run(layout, steps).unwrap();
}

/// The same with passes, where what the earlier press stored is a row
/// leaving its creation position: w4, at its creation position at the top
/// of the Inbox, passes w1 and later w1 passes it back. In between w3
/// entered the Inbox at its top: the store put it first, because w4 had
/// been given an order, which the board must show too.
#[test]
fn a_pair_passed_and_passed_back_is_shown_where_it_is_stored() {
    let unordered = |section| Row {
        section,
        order: None,
        base: None,
        created_after: None,
    };
    let layout = Layout {
        sections: 1,
        rows: vec![
            unordered(1),
            unordered(0),
            unordered(0),
            unordered(1),
            Row {
                section: 0,
                order: None,
                base: None,
                created_after: Some(None),
            },
        ],
    };
    let steps = vec![
        Step::Press {
            row: 4,
            down: true,
            header: false,
        },
        Step::Press {
            row: 1,
            down: true,
            header: true,
        },
        Step::Press {
            row: 3,
            down: true,
            header: false,
        },
        Step::Press {
            row: 1,
            down: true,
            header: false,
        },
    ];
    run(layout, steps).unwrap();
}

/// Found by the property above. w0 passes w3, the top row of the Inbox at
/// its creation position; later w1 enters the Inbox at the top and w2,
/// stacked on w1 and created after w0, joins it there. Store and board
/// agree on the result, which puts w3 ahead of w0 again, so no read shows
/// the first press on its own: the read that shows the last press of the
/// burst settles all of it.
#[test]
fn a_press_undone_by_a_later_one_is_not_shown_over_the_read_that_has_both() {
    let unordered = |section| Row {
        section,
        order: None,
        base: None,
        created_after: None,
    };
    let layout = Layout {
        sections: 1,
        rows: vec![
            unordered(0),
            unordered(1),
            Row {
                section: 0,
                order: None,
                base: Some(1),
                created_after: Some(Some(0)),
            },
            Row {
                section: 0,
                order: None,
                base: None,
                created_after: Some(None),
            },
        ],
    };
    let steps = vec![
        Step::Press {
            row: 0,
            down: false,
            header: false,
        },
        Step::Press {
            row: 3,
            down: true,
            header: false,
        },
        Step::Press {
            row: 1,
            down: false,
            header: true,
        },
        Step::Press {
            row: 1,
            down: true,
            header: false,
        },
    ];
    run(layout, steps).unwrap();
}

/// Found by the property above, from one press. w3, stacked on w2 in One,
/// waits at its creation position at the top of the Inbox with w1, also at
/// its creation position, drawn behind it. K on w2 moves it up into the
/// Inbox, at the bottom, where w3 joins it. w1 was created at the top, not
/// after w3, so it stays at the top rather than following w3 down.
#[test]
fn a_stack_entering_a_section_does_not_take_a_row_created_beside_it_along() {
    let unordered = |section| Row {
        section,
        order: None,
        base: None,
        created_after: None,
    };
    let layout = Layout {
        sections: 1,
        rows: vec![
            unordered(1),
            Row {
                section: 0,
                order: None,
                base: None,
                created_after: Some(None),
            },
            unordered(1),
            Row {
                section: 0,
                order: None,
                base: Some(2),
                created_after: Some(None),
            },
            unordered(0),
        ],
    };
    run(
        layout,
        vec![Step::Press {
            row: 2,
            down: false,
            header: false,
        }],
    )
    .unwrap();
}

/// Found by the property above. w0, at its creation position in One, was
/// passed by w2 and w3 until it follows w2. w1, stacked on w0, enters One
/// and joins w0's stack, and w2, stacked on w1, joins it too. w0 stays
/// where it is drawn, behind w3, rather than following w2 into its own
/// stack.
#[test]
fn a_row_entering_the_stack_of_a_row_at_its_creation_position_leaves_that_row_in_place() {
    let layout = Layout {
        sections: 1,
        rows: vec![
            Row {
                section: 1,
                order: None,
                base: None,
                created_after: Some(None),
            },
            Row {
                section: 0,
                order: None,
                base: Some(0),
                created_after: None,
            },
            Row {
                section: 1,
                order: None,
                base: Some(5537698968676882253),
                created_after: None,
            },
            Row {
                section: 1,
                order: None,
                base: None,
                created_after: None,
            },
        ],
    };
    let press = |row: usize, down: bool| Step::Press {
        row,
        down,
        header: false,
    };
    let steps = vec![
        press(16234646543187960366, false),
        press(842837709946773404, true),
        press(12058526834043687555, false),
        press(3754632487549257661, true),
    ];
    run(layout, steps).unwrap();
}

/// Found by the property above, from one press. w1, stacked on w0, and w2,
/// stacked on w1, wait in the Inbox, and w3 is at its creation position
/// behind w2. K on w0 moves it from One up into the Inbox, where w1 and w2
/// join it at the bottom, and w3 goes with them.
#[test]
fn a_row_created_behind_a_stack_that_joins_an_entering_row_goes_along() {
    let layout = Layout {
        sections: 1,
        rows: vec![
            Row {
                section: 1,
                order: None,
                base: None,
                created_after: None,
            },
            Row {
                section: 0,
                order: None,
                base: Some(0),
                created_after: None,
            },
            Row {
                section: 0,
                order: None,
                base: Some(1),
                created_after: None,
            },
            Row {
                section: 0,
                order: None,
                base: None,
                created_after: Some(Some(1)),
            },
        ],
    };
    run(
        layout,
        vec![Step::Press {
            row: 0,
            down: false,
            header: false,
        }],
    )
    .unwrap();
}
