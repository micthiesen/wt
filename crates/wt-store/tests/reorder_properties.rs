//! J and K against the store, over generated layouts and press sequences
//! (AGENTS.md, "J/K carries a ReorderStep resolved against the board on
//! screen"). A model keeps each section as the board would draw it under
//! manual sort; every accepted press must leave the store drawing exactly
//! the model, and every press resolved against a layout the store no longer
//! holds must be refused with nothing written.
use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::{Value, json};
use tempfile::TempDir;
use wt_store::{LayoutChanged, RepositoryIdentity, ShownSection, ShownUnit, Store};

/// Named sections; `None` is the Inbox.
const NAMES: [&str; 3] = ["One", "Two", "Three"];

#[derive(Clone, Debug)]
struct Layout {
    sections: usize,
    /// Per unit: its section (0 is the Inbox, i is NAMES[i - 1]), its stored
    /// order if any, whether the board lists it in its section (an unlisted
    /// one is filed there but drawn elsewhere, as a landed row is), and the
    /// band it is drawn in (its status under status sort; one band is
    /// manual sort).
    units: Vec<(usize, Option<u32>, bool, u8)>,
}

fn layout() -> impl Strategy<Value = Layout> {
    (1..=3usize, 2..=9usize).prop_flat_map(|(sections, count)| {
        let unit = (
            0..=sections,
            proptest::option::weighted(0.75, Just(())),
            proptest::bool::weighted(0.9),
            prop_oneof![3 => Just(0u8), 1 => Just(1u8), 1 => Just(2u8)],
        );
        (
            Just(sections),
            proptest::collection::vec(unit, count),
            Just((0..count as u32).collect::<Vec<_>>()).prop_shuffle(),
        )
            .prop_map(|(sections, units, orders)| Layout {
                sections,
                units: units
                    .into_iter()
                    .zip(orders)
                    // An unlisted row the store must keep in place needs an
                    // order to have a place.
                    .map(|((section, ordered, listed, band), order)| {
                        (
                            section,
                            (ordered.is_some() || !listed).then_some(order * 10),
                            listed,
                            band,
                        )
                    })
                    .collect(),
            })
    })
}

#[derive(Clone, Debug)]
enum Press {
    /// Move the unit at `at` in section `section` past its neighbour.
    Pass {
        section: Index,
        at: Index,
        down: bool,
    },
    /// Move the unit at the edge of a section into another one.
    Cross {
        section: Index,
        to: Index,
        down: bool,
        at_top: bool,
    },
    /// A press resolved before someone else swapped two ordered units.
    StalePass {
        section: Index,
        pair: Index,
        at: Index,
        down: bool,
    },
    /// A press that still lists a unit another writer filed elsewhere.
    StaleFiled {
        section: Index,
        stray: Index,
        at: Index,
        down: bool,
    },
    /// Move a named section past its neighbour.
    Section { at: Index, down: bool },
    /// A section move resolved before two sections changed places.
    StaleSection { pair: Index, at: Index, down: bool },
}

fn press() -> impl Strategy<Value = Press> {
    prop_oneof![
        6 => (any::<Index>(), any::<Index>(), any::<bool>())
            .prop_map(|(section, at, down)| Press::Pass { section, at, down }),
        3 => (any::<Index>(), any::<Index>(), any::<bool>(), any::<bool>())
            .prop_map(|(section, to, down, at_top)| Press::Cross { section, to, down, at_top }),
        2 => (any::<Index>(), any::<Index>(), any::<Index>(), any::<bool>())
            .prop_map(|(section, pair, at, down)| Press::StalePass { section, pair, at, down }),
        1 => (any::<Index>(), any::<Index>(), any::<Index>(), any::<bool>())
            .prop_map(|(section, stray, at, down)| Press::StaleFiled { section, stray, at, down }),
        2 => (any::<Index>(), any::<bool>()).prop_map(|(at, down)| Press::Section { at, down }),
        1 => (any::<Index>(), any::<Index>(), any::<bool>())
            .prop_map(|(pair, at, down)| Press::StaleSection { pair, at, down }),
    ]
}

fn name(section: usize) -> Option<&'static str> {
    section.checked_sub(1).map(|index| NAMES[index])
}

fn key(unit: usize) -> String {
    format!("u{unit}")
}

/// What the board shows: each section's listed units in the order drawn,
/// the band each is drawn in, and the sections in the order drawn.
#[derive(Clone, Debug, PartialEq)]
struct Board {
    listed: Vec<Vec<String>>,
    bands: BTreeMap<String, u8>,
    sections: Vec<String>,
}

fn stored_order(state: &Value, key: &str) -> Option<f64> {
    state["slugs"][key]["order"].as_f64()
}

fn stored_section(state: &Value, key: &str) -> Option<String> {
    state["slugs"][key]["section"]
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// The section as the board draws it from `state`: by band, and within a
/// band the units never ordered first, in the order the board last drew
/// them (the store holds nothing that places them), then the ordered ones
/// by order.
fn drawn(state: &Value, bands: &BTreeMap<String, u8>, previously: &[String]) -> Vec<String> {
    let mut units: Vec<(u8, Option<f64>, usize, &String)> = previously
        .iter()
        .enumerate()
        .map(|(at, key)| (bands[key], stored_order(state, key), at, key))
        .collect();
    units.sort_by(|a, b| {
        a.0.cmp(&b.0).then(match (a.1, b.1) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            (x, y) => x.is_some().cmp(&y.is_some()).then(a.2.cmp(&b.2)),
        })
    });
    units
        .into_iter()
        .map(|(_, _, _, key)| key.clone())
        .collect()
}

fn shown(bands: &BTreeMap<String, u8>, keys: &[String]) -> Vec<ShownUnit> {
    keys.iter()
        .map(|key| ShownUnit {
            key: key.clone(),
            band: bands[key],
            anchored: false,
        })
        .collect()
}

fn sections_order(state: &Value) -> Vec<String> {
    state["sectionsOrder"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn open(layout: &Layout) -> (TempDir, Store, Board, Vec<String>) {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(
        temp.path().join("wt.sqlite"),
        RepositoryIdentity::new("repo", "/repo"),
    )
    .unwrap();
    let mut slugs = serde_json::Map::new();
    let mut listed = vec![Vec::new(); layout.sections + 1];
    let mut unlisted = Vec::new();
    let mut bands = BTreeMap::new();
    for (unit, (section, order, is_listed, band)) in layout.units.iter().enumerate() {
        bands.insert(key(unit), *band);
        slugs.insert(
            key(unit),
            json!({"section": name(*section), "order": order}),
        );
        if *is_listed {
            listed[*section].push(key(unit));
        } else {
            unlisted.push(key(unit));
        }
    }
    let state = json!({
        "sectionsOrder": NAMES[..layout.sections],
        "slugs": slugs,
    });
    store
        .write_repository_state_json(&state.to_string())
        .unwrap();
    let state = store.read_wt_state().unwrap();
    for section in &mut listed {
        *section = drawn(&state, &bands, section);
    }
    // The store reads the Inbox into the section order where it is drawn.
    let board = Board {
        listed,
        bands,
        sections: sections_order(&state),
    };
    (temp, store, board, unlisted)
}

/// The store draws what the model says, files each unit where the model
/// says, keeps the rows it was not shown where they were, and gives no two
/// rows of a section the same order (the board could draw a tie either way).
fn check(
    store: &mut Store,
    board: &Board,
    unlisted: &[(String, Option<String>)],
) -> Result<(), TestCaseError> {
    let state = store.read_wt_state().unwrap();
    for (section, units) in board.listed.iter().enumerate() {
        for unit in units {
            let filed = stored_section(&state, unit);
            prop_assert_eq!(filed.as_deref(), name(section), "{} filed", unit);
        }
        prop_assert_eq!(
            &drawn(&state, &board.bands, units),
            units,
            "section {:?} drawn",
            name(section)
        );
    }
    for (unit, section) in unlisted {
        prop_assert_eq!(
            &stored_section(&state, unit),
            section,
            "unlisted {} refiled",
            unit
        );
    }
    let mut by_section: BTreeMap<Option<String>, Vec<(f64, String)>> = BTreeMap::new();
    for (unit, layout) in state["slugs"].as_object().unwrap() {
        if let Some(order) = layout["order"].as_f64() {
            by_section
                .entry(stored_section(&state, unit))
                .or_default()
                .push((order, unit.clone()));
        }
    }
    for (section, mut orders) in by_section {
        orders.sort_by(|a, b| a.0.total_cmp(&b.0));
        for pair in orders.windows(2) {
            prop_assert!(pair[0].0 < pair[1].0, "{:?} ties {:?}", section, pair);
        }
    }
    prop_assert_eq!(&sections_order(&state), &board.sections);
    Ok(())
}

/// Refused, and the stored state is byte for byte what it was.
fn refused<T: std::fmt::Debug>(
    store: &mut Store,
    before: &Value,
    outcome: Result<T, LayoutChanged>,
) -> Result<(), TestCaseError> {
    prop_assert!(outcome.is_err(), "a stale press was stored: {:?}", outcome);
    prop_assert_eq!(&store.read_wt_state().unwrap(), before);
    Ok(())
}

/// The unlisted rows of a section keep their order relative to each other.
fn unlisted_order(store: &mut Store, unlisted: &[(String, Option<String>)]) -> Vec<String> {
    let state = store.read_wt_state().unwrap();
    let mut placed: Vec<(Option<String>, f64, String)> = unlisted
        .iter()
        .map(|(unit, section)| {
            (
                section.clone(),
                stored_order(&state, unit).unwrap_or(f64::NAN),
                unit.clone(),
            )
        })
        .collect();
    placed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    placed.into_iter().map(|(_, _, unit)| unit).collect()
}

/// The state a pass leaves when every unit of the section has an order of
/// its own, no two alike, and no unit's lies between the pair's: the pair
/// exchange orders and nothing else is written.
fn traded(before: &Value, units: &[String], at: usize, past: usize) -> Option<Value> {
    let orders = units
        .iter()
        .map(|unit| stored_order(before, unit))
        .collect::<Option<Vec<f64>>>()?;
    let (unit, other) = (orders[at], orders[past]);
    let (low, high) = (unit.min(other), unit.max(other));
    let mut sorted = orders.clone();
    sorted.sort_by(f64::total_cmp);
    if sorted.windows(2).any(|pair| pair[0] >= pair[1])
        || sorted.iter().any(|order| low < *order && *order < high)
    {
        return None;
    }
    let mut expected = before.clone();
    expected["slugs"][&units[at]]["order"] = json!(other);
    expected["slugs"][&units[past]]["order"] = json!(unit);
    Some(expected)
}

fn run(layout: Layout, presses: Vec<Press>) -> Result<(), TestCaseError> {
    let (_temp, mut store, mut board, unlisted) = open(&layout);
    let unlisted: Vec<(String, Option<String>)> = {
        let state = store.read_wt_state().unwrap();
        unlisted
            .into_iter()
            .map(|unit| {
                let section = stored_section(&state, &unit);
                (unit, section)
            })
            .collect()
    };
    let unlisted_before = unlisted_order(&mut store, &unlisted);
    check(&mut store, &board, &unlisted)?;
    let count = board.listed.len();
    for press in presses {
        let before = store.read_wt_state().unwrap();
        match press {
            Press::Pass { section, at, down } => {
                let section = section.index(count);
                let units = board.listed[section].clone();
                if units.len() < 2 {
                    continue;
                }
                let at = at.index(units.len());
                let Some(past) = (if down {
                    at.checked_add(1)
                } else {
                    at.checked_sub(1)
                })
                .filter(|past| *past < units.len()) else {
                    continue;
                };
                // The board refuses to exchange units of two statuses.
                if board.bands[&units[at]] != board.bands[&units[past]] {
                    continue;
                }
                let traded = traded(&before, &units, at, past);
                let outcome = store
                    .swap_shown_units(
                        ShownSection {
                            name: name(section),
                            drawn: &shown(&board.bands, &units),
                        },
                        &units[at],
                        &units[past],
                    )
                    .unwrap();
                prop_assert_eq!(
                    outcome,
                    Ok(()),
                    "{} past {} in {:?}",
                    &units[at],
                    &units[past],
                    units
                );
                if let Some(expected) = traded {
                    prop_assert_eq!(
                        &store.read_wt_state().unwrap(),
                        &expected,
                        "{} past {} rewrote more than their orders",
                        &units[at],
                        &units[past]
                    );
                }
                board.listed[section].swap(at, past);
            }
            Press::Cross {
                section,
                to,
                down,
                at_top,
            } => {
                let from = section.index(count);
                let to = (from + 1 + to.index(count - 1).min(count - 2)) % count;
                if count < 2 || board.listed[from].is_empty() {
                    continue;
                }
                let leaving = board.listed[from].clone();
                let entering = board.listed[to].clone();
                let unit = if down {
                    leaving.last()
                } else {
                    leaving.first()
                }
                .unwrap()
                .clone();
                let moved = store
                    .move_shown_unit(
                        std::slice::from_ref(&unit),
                        &unit,
                        ShownSection {
                            name: name(from),
                            drawn: &shown(&board.bands, &leaving),
                        },
                        ShownSection {
                            name: name(to),
                            drawn: &shown(&board.bands, &entering),
                        },
                        at_top,
                        wt_store::Join::default(),
                    )
                    .unwrap();
                prop_assert_eq!(
                    moved,
                    Ok(vec![unit.clone()]),
                    "{} from {:?} to {:?}",
                    &unit,
                    name(from),
                    name(to)
                );
                board.listed[from].retain(|listed| *listed != unit);
                // First or last among the units of its own band.
                let band = board.bands[&unit];
                let bands = &board.bands;
                let place = if at_top {
                    entering.iter().position(|other| bands[other] >= band)
                } else {
                    entering.iter().position(|other| bands[other] > band)
                };
                board.listed[to].insert(place.unwrap_or(entering.len()), unit);
            }
            Press::StalePass {
                section,
                pair,
                at,
                down,
            } => {
                let section = section.index(count);
                let state = &before;
                let units = &board.listed[section];
                // Two ordered units of one band next to each other among the
                // ordered ones, which another writer exchanged.
                let ordered: Vec<usize> = (0..units.len())
                    .filter(|index| stored_order(state, &units[*index]).is_some())
                    .collect();
                let pairs: Vec<(usize, usize)> = ordered
                    .windows(2)
                    .map(|pair| (pair[0], pair[1]))
                    .filter(|(a, b)| board.bands[&units[*a]] == board.bands[&units[*b]])
                    .collect();
                if pairs.is_empty() {
                    continue;
                }
                let (a, b) = pairs[pair.index(pairs.len())];
                let band = board.bands[&units[a]];
                let (key_a, key_b) = (units[a].clone(), units[b].clone());
                let mut theirs = store.read_wt_state().unwrap();
                let (order_a, order_b) =
                    (stored_order(&theirs, &key_a), stored_order(&theirs, &key_b));
                theirs["slugs"][&key_a]["order"] = json!(order_b);
                theirs["slugs"][&key_b]["order"] = json!(order_a);
                store
                    .write_repository_state_json(&theirs.to_string())
                    .unwrap();
                let theirs = store.read_wt_state().unwrap();
                // A press within that band: only its band is compared.
                let members: Vec<usize> = (0..units.len())
                    .filter(|index| board.bands[&units[*index]] == band)
                    .collect();
                let at = members[at.index(members.len())];
                let past = if down { at + 1 } else { at.wrapping_sub(1) };
                if !members.contains(&past) {
                    store
                        .write_repository_state_json(&before.to_string())
                        .unwrap();
                    continue;
                }
                let outcome = store
                    .swap_shown_units(
                        ShownSection {
                            name: name(section),
                            drawn: &shown(&board.bands, units),
                        },
                        &units[at],
                        &units[past],
                    )
                    .unwrap();
                refused(&mut store, &theirs, outcome)?;
                // The other writer's change stands; the board reads it.
                board.listed[section].swap(a, b);
            }
            Press::StaleFiled {
                section,
                stray,
                at,
                down,
            } => {
                let section = section.index(count);
                let units = board.listed[section].clone();
                let others: Vec<String> = board
                    .listed
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != section)
                    .flat_map(|(_, units)| units.iter().cloned())
                    .collect();
                if units.is_empty() || others.is_empty() {
                    continue;
                }
                let stray = others[stray.index(others.len())].clone();
                let mut listing = units.clone();
                listing.insert(at.index(listing.len() + 1), stray.clone());
                let at = listing.iter().position(|unit| *unit == units[0]).unwrap();
                let past = if down { at + 1 } else { at.wrapping_sub(1) };
                if past >= listing.len() {
                    continue;
                }
                let outcome = store
                    .swap_shown_units(
                        ShownSection {
                            name: name(section),
                            drawn: &shown(&board.bands, &listing),
                        },
                        &listing[at],
                        &listing[past],
                    )
                    .unwrap();
                refused(&mut store, &before, outcome)?;
                if count >= 2 {
                    let to = (section + 1) % count;
                    let outcome = store
                        .move_shown_unit(
                            std::slice::from_ref(&listing[at]),
                            &listing[at],
                            ShownSection {
                                name: name(section),
                                drawn: &shown(&board.bands, &listing),
                            },
                            ShownSection {
                                name: name(to),
                                drawn: &shown(&board.bands, &board.listed[to]),
                            },
                            down,
                            wt_store::Join::default(),
                        )
                        .unwrap();
                    refused(&mut store, &before, outcome)?;
                }
            }
            Press::Section { at, down } => {
                let sections = board.sections.clone();
                if sections.len() < 2 {
                    continue;
                }
                let at = at.index(sections.len());
                let past = if down { at + 1 } else { at.wrapping_sub(1) };
                if past >= sections.len() {
                    continue;
                }
                let moved = store
                    .move_group_past(&sections[at], &sections[past], !down, &sections)
                    .unwrap();
                prop_assert_eq!(moved, Ok(true));
                board.sections.swap(at, past);
            }
            Press::StaleSection { pair, at, down } => {
                let sections = board.sections.clone();
                if sections.len() < 2 {
                    continue;
                }
                let first = pair.index(sections.len() - 1);
                let mut theirs = before.clone();
                let mut order = sections.clone();
                order.swap(first, first + 1);
                theirs["sectionsOrder"] = json!(order);
                store
                    .write_repository_state_json(&theirs.to_string())
                    .unwrap();
                let theirs = store.read_wt_state().unwrap();
                let at = at.index(sections.len());
                let past = if down { at + 1 } else { at.wrapping_sub(1) };
                if past >= sections.len() {
                    store
                        .write_repository_state_json(&before.to_string())
                        .unwrap();
                    continue;
                }
                let moved = store
                    .move_group_past(&sections[at], &sections[past], !down, &sections)
                    .unwrap();
                refused(&mut store, &theirs, moved)?;
                board.sections = order;
            }
        }
        check(&mut store, &board, &unlisted)?;
        prop_assert_eq!(&unlisted_order(&mut store, &unlisted), &unlisted_before);
    }
    // Every unit is still filed somewhere, once.
    let mut all: Vec<String> = board.listed.iter().flatten().cloned().collect();
    all.sort();
    let mut expected: Vec<String> = layout
        .units
        .iter()
        .enumerate()
        .filter(|(_, (_, _, listed, _))| *listed)
        .map(|(unit, _)| key(unit))
        .collect();
    expected.sort();
    prop_assert_eq!(all, expected);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn presses_on_the_layout_shown_store_exactly_that_move_and_stale_ones_write_nothing(
        layout in layout(),
        presses in proptest::collection::vec(press(), 1..16),
    ) {
        run(layout, presses)?;
    }
}
