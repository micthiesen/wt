//! J and K on the board, over generated sections, stacks and statuses
//! (AGENTS.md: "J/K carries a ReorderStep resolved against the board on
//! screen"). The step a press resolves names the units drawn and exactly
//! the unit that moves; the optimistic display of it moves those rows and
//! no others, loses none, and a press back the other way undoes a pass.
use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::sample::Index;
use wt_runtime::{Mutation, Target};
use wt_tui::{
    Board, BoardRow, BoardSection, LayoutChange, MutationKind, ReorderStep, UiMutation,
    plan_reorder,
};

const INBOX: &str = "\0inbox";
const NAMES: [&str; 3] = ["One", "Two", "Three"];

#[derive(Clone, Debug)]
struct Shape {
    sections: usize,
    /// Per row: the earlier row it is stacked on, the section it is drawn
    /// in (0 the Inbox), and its status rank.
    rows: Vec<(Option<Index>, usize, u8)>,
    /// The order units are drawn in within a status, by a sort key per row.
    order: Vec<u8>,
}

fn shape() -> impl Strategy<Value = Shape> {
    (1..=3usize, 1..=8usize).prop_flat_map(|(sections, count)| {
        (
            Just(sections),
            proptest::collection::vec(
                (
                    proptest::option::weighted(0.4, any::<Index>()),
                    0..=sections,
                    prop_oneof![3 => Just(0u8), 1 => Just(1u8)],
                ),
                count,
            ),
            proptest::collection::vec(any::<u8>(), count),
        )
            .prop_map(|(sections, rows, order)| Shape {
                sections,
                rows,
                order,
            })
    })
}

fn key(row: usize) -> String {
    format!("r{row}")
}

fn section_key(section: usize) -> String {
    if section == 0 {
        INBOX.to_owned()
    } else {
        NAMES[section - 1].to_owned()
    }
}

/// The units of a section, as keys, each with its rows in the order drawn:
/// a row belongs to the unit of its shallowest ancestor drawn in the same
/// section.
fn units(board: &Board, section: &BoardSection) -> Vec<(String, Vec<String>)> {
    let drawn: Vec<&BoardRow> = section.rows.iter().map(|&row| &board.rows[row]).collect();
    let mut units: Vec<(String, Vec<String>)> = Vec::new();
    for row in &drawn {
        let mut anchor = *row;
        while let Some(parent) = anchor
            .stack_parent
            .as_deref()
            .and_then(|parent| drawn.iter().find(|other| other.key == parent))
        {
            anchor = parent;
        }
        match units.iter_mut().find(|(key, _)| *key == anchor.key) {
            Some((_, rows)) => rows.push(row.key.clone()),
            None => units.push((anchor.key.clone(), vec![row.key.clone()])),
        }
    }
    units
}

/// A board as the source prepares one: each section draws its units by
/// status, then by stored order, each unit's rows parent first.
fn board(shape: &Shape) -> Board {
    let count = shape.rows.len();
    let mut rows: Vec<BoardRow> = Vec::with_capacity(count);
    let mut depth = vec![0usize; count];
    for (index, (parent, _, rank)) in shape.rows.iter().enumerate() {
        let parent = parent
            .filter(|_| index > 0)
            .map(|parent| parent.index(index));
        if let Some(parent) = parent {
            depth[index] = depth[parent] + 1;
        }
        rows.push(BoardRow {
            key: key(index),
            slug: key(index),
            title: key(index),
            branch: format!("branch-{index}"),
            stack_parent: parent.map(key),
            stack_index: depth[index],
            work_rank: *rank,
            ..BoardRow::default()
        });
    }
    let mut board = Board {
        rows,
        sections: (0..=shape.sections)
            .map(|section| BoardSection {
                key: section_key(section),
                title: if section == 0 {
                    "Inbox".into()
                } else {
                    section_key(section)
                },
                folded: false,
                rows: Vec::new(),
            })
            .collect(),
        ..Board::default()
    };
    for section in 0..=shape.sections {
        // Rows in creation order give parents before children, so a unit's
        // rows come out parent first; then units are drawn by status and
        // order.
        board.sections[section].rows = (0..count)
            .filter(|row| shape.rows[*row].1 == section)
            .collect();
        let found = units(&board, &board.sections[section]);
        let index_of = |key: &str| board.rows.iter().position(|row| row.key == key).unwrap();
        let mut sorted: Vec<(u8, u8, Vec<usize>)> = found
            .into_iter()
            .map(|(unit, rows)| {
                let rows: Vec<usize> = rows.iter().map(|row| index_of(row)).collect();
                let rank = rows
                    .iter()
                    .map(|row| board.rows[*row].work_rank)
                    .min()
                    .unwrap();
                (rank, shape.order[index_of(&unit)], rows)
            })
            .collect();
        sorted.sort_by_key(|(rank, order, _)| (*rank, *order));
        board.sections[section].rows = sorted.into_iter().flat_map(|(_, _, rows)| rows).collect();
    }
    board
}

fn drawn(board: &Board) -> BTreeMap<String, Vec<String>> {
    board
        .sections
        .iter()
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

fn show(board: &mut Board, change: LayoutChange) -> UiMutation {
    let mutation = UiMutation {
        target: Target::board(None),
        kind: MutationKind::Layout(change),
    };
    mutation.apply(board);
    mutation
}

/// What a resolved press shows, as the model shows it at the keypress.
fn change(section: &str, down: bool, step: &ReorderStep) -> LayoutChange {
    match step {
        ReorderStep::Pass { unit, past, .. } => LayoutChange::Pass {
            section: section.to_owned(),
            unit: unit.clone(),
            past: past.clone(),
            down,
            burst: wt_tui::Burst::default(),
        },
        ReorderStep::Cross { unit, rows, to, .. } => LayoutChange::Cross {
            unit: unit.clone(),
            rows: rows.clone(),
            to: to.clone(),
            top: down,
            burst: wt_tui::Burst::default(),
        },
        ReorderStep::Section { past, .. } => LayoutChange::SectionPass {
            section: section.to_owned(),
            past: past.clone(),
            down,
            burst: wt_tui::Burst::default(),
        },
    }
}

fn without<'a>(rows: &'a [String], gone: &'a [String]) -> Vec<&'a String> {
    rows.iter().filter(|row| !gone.contains(row)).collect()
}

fn press(shape: Shape, row: Index, down: bool, header: bool) -> Result<(), TestCaseError> {
    let board = board(&shape);
    let before = drawn(&board);
    let row = key(row.index(board.rows.len()));
    let here = board
        .sections
        .iter()
        .find(|section| {
            section
                .rows
                .iter()
                .any(|&index| board.rows[index].key == row)
        })
        .unwrap()
        .clone();
    let shown = units(&board, &here);
    let Ok(step) = plan_reorder(&board, (!header).then_some(row.as_str()), &here.key, down) else {
        return Ok(());
    };
    let mut after = board.clone();
    let mutation = show(&mut after, change(&here.key, down, &step));
    let moved = drawn(&after);
    let mut all_before: Vec<&String> = before.values().flatten().collect();
    let mut all_after: Vec<&String> = moved.values().flatten().collect();
    all_before.sort();
    all_after.sort();
    prop_assert_eq!(all_before, all_after, "a row was lost or drawn twice");
    prop_assert!(
        mutation.observed(&after),
        "the board shows the press it was given"
    );
    let keys: Vec<String> = shown.iter().map(|(unit, _)| unit.clone()).collect();
    match &step {
        ReorderStep::Pass {
            unit,
            past,
            units: listed,
        } => {
            prop_assert_eq!(listed, &keys);
            let at = keys.iter().position(|key| key == unit).unwrap();
            prop_assert!(
                shown[at].1.contains(&row),
                "the press moves the unit of the row pressed"
            );
            let neighbour = if down { at + 1 } else { at - 1 };
            prop_assert_eq!(&keys[neighbour], past);
            let mut expected = shown.clone();
            expected.swap(at, neighbour);
            let expected: Vec<String> = expected.into_iter().flat_map(|(_, rows)| rows).collect();
            prop_assert_eq!(&moved[&here.key], &expected);
            for (section, rows) in &before {
                if *section != here.key {
                    prop_assert_eq!(&moved[section], rows);
                }
            }
            // The same row pressed the other way undoes it.
            let back = plan_reorder(&after, Some(&row), &here.key, !down);
            prop_assert!(back.is_ok(), "{:?}", back);
            let mut undone = after.clone();
            show(&mut undone, change(&here.key, !down, &back.unwrap()));
            prop_assert_eq!(drawn(&undone), before);
        }
        ReorderStep::Cross {
            unit,
            rows,
            units: listed,
            to,
            to_units,
            ..
        } => {
            prop_assert_eq!(listed, &keys);
            let at = keys.iter().position(|key| key == unit).unwrap();
            prop_assert!(shown[at].1.contains(&row));
            prop_assert_eq!(rows, &shown[at].1, "the step names the unit's rows");
            prop_assert_eq!(
                at,
                if down { keys.len() - 1 } else { 0 },
                "only an edge unit leaves"
            );
            let destination = board
                .sections
                .iter()
                .find(|section| section.key == *to)
                .unwrap();
            let entering: Vec<String> = units(&board, destination)
                .into_iter()
                .map(|(unit, _)| unit)
                .collect();
            prop_assert_eq!(to_units, &entering);
            prop_assert!(*to != here.key);
            // The next section drawn that rows are filed in, that way.
            let index = board
                .sections
                .iter()
                .position(|section| section.key == here.key)
                .unwrap();
            let next = if down {
                board.sections[index + 1..]
                    .iter()
                    .find(|section| section.drawn())
                    .map(|s| &s.key)
            } else {
                board.sections[..index]
                    .iter()
                    .rev()
                    .find(|section| section.drawn())
                    .map(|s| &s.key)
            };
            prop_assert_eq!(Some(to), next);
            prop_assert_eq!(
                moved[&here.key].clone(),
                without(&before[&here.key], rows)
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>()
            );
            for row in rows {
                prop_assert!(moved[to].contains(row), "{} did not arrive", row);
            }
            for (section, drawn_rows) in &before {
                if *section != here.key && section != to {
                    prop_assert_eq!(&moved[section], drawn_rows);
                }
            }
            // The rows already there keep their order; only the unit the
            // entering rows join may gather around them.
            let destination = after
                .sections
                .iter()
                .find(|section| section.key == *to)
                .unwrap();
            let joined: Vec<String> = units(&after, destination)
                .into_iter()
                .find(|(_, unit_rows)| unit_rows.contains(&rows[0]))
                .map(|(_, unit_rows)| unit_rows)
                .unwrap_or_default();
            prop_assert_eq!(without(&moved[to], &joined), without(&before[to], &joined));
        }
        ReorderStep::Section { past, sections } => {
            let order: Vec<String> = board
                .sections
                .iter()
                .map(|section| section.key.clone())
                .collect();
            let at = order.iter().position(|key| *key == here.key).unwrap();
            let past_at = order.iter().position(|key| key == past).unwrap();
            prop_assert_eq!(past_at > at, down);
            prop_assert!(sections.contains(&here.key) && sections.contains(past));
            let mut expected = order.clone();
            let moving = expected.remove(at);
            expected.insert(past_at, moving);
            let got: Vec<String> = after
                .sections
                .iter()
                .map(|section| section.key.clone())
                .collect();
            prop_assert_eq!(got, expected);
            prop_assert_eq!(drawn(&after), before);
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 2048,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_press_moves_exactly_the_unit_it_names_and_loses_no_row(
        shape in shape(),
        row in any::<Index>(),
        down in any::<bool>(),
        header in proptest::bool::weighted(0.15),
    ) {
        press(shape, row, down, header)?;
    }
}
