//! Reorder writes pinned to the exact layout they store, from states as a
//! running wt keeps them: already at the current version, so a write that
//! reports no change writes nothing.
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

use crate::{Join, LayoutChanged, RepositoryIdentity, ShownSection, ShownUnit, Store};

fn store_with(state: Value) -> (TempDir, Store) {
    let temp = tempdir().unwrap();
    let mut store = Store::open(
        temp.path().join("wt.sqlite"),
        RepositoryIdentity::new("repo", "/repo"),
    )
    .unwrap();
    store
        .write_repository_state_json(&state.to_string())
        .unwrap();
    store.read_wt_state().unwrap();
    let raw: Value =
        serde_json::from_str(&store.read_repository_state_json().unwrap().unwrap()).unwrap();
    assert!(crate::raw_wt_state_version(&raw) >= crate::CURRENT_WT_STATE_VERSION);
    (temp, store)
}

fn at(key: &str) -> ShownUnit {
    ShownUnit {
        key: key.to_owned(),
        band: 0,
        anchored: false,
    }
}

fn anchored(key: &str) -> ShownUnit {
    ShownUnit {
        anchored: true,
        ..at(key)
    }
}

fn section<'a>(name: &'a str, drawn: &'a [ShownUnit]) -> ShownSection<'a> {
    ShownSection {
        name: Some(name),
        drawn,
    }
}

fn layout(store: &mut Store, key: &str) -> Value {
    let collection = if key.starts_with("@remote/") {
        "remoteLayouts"
    } else {
        "slugs"
    };
    store.read_wt_state().unwrap()[collection][key].clone()
}

fn orders(store: &mut Store, keys: &[&str]) -> Vec<Option<f64>> {
    keys.iter()
        .map(|key| layout(store, key)["order"].as_f64())
        .collect()
}

fn cross(
    store: &mut Store,
    unit: &str,
    from: ShownSection<'_>,
    to: ShownSection<'_>,
    at_top: bool,
) -> Result<Vec<String>, LayoutChanged> {
    let rows = [unit.to_owned()];
    store
        .move_shown_unit(&rows, unit, from, to, at_top, Join::default())
        .unwrap()
}

#[test]
fn a_pass_between_units_with_orders_of_their_own_exchanges_just_those_two() {
    let (_temp, mut store) = store_with(json!({"slugs": {
        "a": {"section": "S", "order": 10},
        "b": {"section": "S", "order": 20},
        "c": {"section": "S", "order": 30},
    }}));
    let drawn = [at("a"), at("b"), at("c")];
    assert_eq!(
        store
            .swap_shown_units(section("S", &drawn), "a", "b")
            .unwrap(),
        Ok(())
    );
    assert_eq!(
        orders(&mut store, &["a", "b", "c"]),
        [Some(20.0), Some(10.0), Some(30.0)]
    );
}

#[test]
fn units_tied_on_one_order_are_as_shown_and_a_pass_numbers_them_apart() {
    let (_temp, mut store) = store_with(json!({"slugs": {
        "a": {"section": "S", "order": 1},
        "b": {"section": "S", "order": 1},
    }}));
    let drawn = [at("a"), at("b")];
    assert_eq!(
        store
            .swap_shown_units(section("S", &drawn), "a", "b")
            .unwrap(),
        Ok(())
    );
    assert_eq!(orders(&mut store, &["a", "b"]), [Some(2.0), Some(1.0)]);
}

#[test]
fn a_section_numbered_afresh_starts_from_its_own_lowest_order() {
    let (_temp, mut store) = store_with(json!({"slugs": {
        "inbox": {"order": 100},
        "new": {"section": "S"},
        "a": {"section": "S", "order": 5},
    }}));
    let drawn = [at("new"), at("a")];
    assert_eq!(
        store
            .swap_shown_units(section("S", &drawn), "new", "a")
            .unwrap(),
        Ok(())
    );
    assert_eq!(
        orders(&mut store, &["a", "new", "inbox"]),
        [Some(5.0), Some(6.0), Some(100.0)]
    );
}

#[test]
fn a_unit_at_its_creation_position_passes_by_its_anchor_and_no_order_is_written() {
    let (_temp, mut store) = store_with(json!({"slugs": {
        "x": {"section": "S", "order": 10},
        "new": {"section": "S", "order": null, "creationAfter": "x"},
        "y": {"section": "S", "order": 20},
    }}));
    let drawn = [at("x"), anchored("new"), at("y")];
    assert_eq!(
        store
            .swap_shown_units(section("S", &drawn), "new", "y")
            .unwrap(),
        Ok(())
    );
    assert_eq!(
        orders(&mut store, &["x", "new", "y"]),
        [Some(10.0), None, Some(20.0)]
    );
    assert_eq!(layout(&mut store, "new")["creationAfter"], "y");
}

#[test]
fn a_unit_entering_at_the_top_numbers_nothing_when_every_unit_there_is_placed() {
    // "a" follows "t" from its creation position: it has no order, and
    // needs none to be drawn where it is.
    let (_temp, mut store) = store_with(json!({"sectionsOrder": ["S", "T"], "slugs": {
        "u": {"section": "S", "order": 1},
        "t": {"section": "T", "order": 10},
        "a": {"section": "T", "order": null, "creationAfter": "t"},
    }}));
    let (here, there) = ([at("u")], [at("t"), anchored("a")]);
    assert!(
        cross(
            &mut store,
            "u",
            section("S", &here),
            section("T", &there),
            true
        )
        .is_ok()
    );
    assert_eq!(
        orders(&mut store, &["u", "t", "a"]),
        [Some(9.0), Some(10.0), None]
    );
    assert_eq!(layout(&mut store, "a")["creationAfter"], "t");
}

#[test]
fn a_unit_leaving_hands_its_follower_to_the_unit_drawn_before_it() {
    let (_temp, mut store) = store_with(json!({"sectionsOrder": ["S", "T"], "slugs": {
        "y": {"section": "S", "order": 10},
        "x": {"section": "S", "order": 20},
        "n": {"section": "S", "order": null, "creationAfter": "x"},
        "z": {"section": "S", "order": 30},
    }}));
    let here = [at("y"), at("x"), anchored("n"), at("z")];
    assert!(
        cross(
            &mut store,
            "x",
            section("S", &here),
            section("T", &[]),
            false
        )
        .is_ok()
    );
    // Nothing else in the section is renumbered.
    assert_eq!(
        orders(&mut store, &["y", "z", "n"]),
        [Some(10.0), Some(30.0), None]
    );
    let n = layout(&mut store, "n");
    assert_eq!(n["creationAfter"], "y");
    assert_eq!(n.get("creationSlot"), None);
}

#[test]
fn a_unit_listed_by_manual_sort_takes_an_order_where_the_one_it_followed_left() {
    // "m" was created after "x" and is listed as any other unit.
    let (_temp, mut store) = store_with(json!({"sectionsOrder": ["S", "T"], "slugs": {
        "x": {"section": "S", "order": 10},
        "m": {"section": "S", "order": null, "creationAfter": "x"},
        "y": {"section": "S", "order": 30},
    }}));
    let here = [at("x"), at("m"), at("y")];
    assert!(
        cross(
            &mut store,
            "x",
            section("S", &here),
            section("T", &[]),
            false
        )
        .is_ok()
    );
    assert_eq!(orders(&mut store, &["m", "y"]), [Some(30.0), Some(31.0)]);
}

#[test]
fn rows_created_after_the_entering_unit_go_on_following_it_and_the_rest_are_restated() {
    // "a" was created after "x" and is drawn behind it once it arrives.
    let (_temp, mut store) = store_with(json!({"sectionsOrder": ["S", "T"], "slugs": {
        "x": {"section": "S", "order": 1},
        "t": {"section": "T", "order": 10},
        "a": {"section": "T", "order": null, "creationAfter": "x"},
    }}));
    let (here, there) = ([at("x")], [at("t"), anchored("a")]);
    assert!(
        cross(
            &mut store,
            "x",
            section("S", &here),
            section("T", &there),
            false
        )
        .is_ok()
    );
    assert_eq!(layout(&mut store, "a")["creationAfter"], "x");

    // "b" lost the row it followed and is drawn behind "t", which has an
    // order of its own however it was created: it states that it follows
    // "t", and keeps no slot.
    let (_temp, mut store) = store_with(json!({"sectionsOrder": ["S", "T"], "slugs": {
        "x": {"section": "S", "order": 1},
        "t": {"section": "T", "order": 10, "creationAfter": "x"},
        "b": {"section": "T", "order": null, "creationAfter": null,
              "creationSlot": {"key": "gone", "order": 5}},
    }}));
    let there = [at("t"), anchored("b")];
    assert!(
        cross(
            &mut store,
            "x",
            section("S", &here),
            section("T", &there),
            false
        )
        .is_ok()
    );
    let b = layout(&mut store, "b");
    assert_eq!(b["creationAfter"], "t");
    assert_eq!(b.get("creationSlot"), None);
}

#[test]
fn a_remote_row_refiled_releases_its_followers_only_when_it_leaves() {
    let remote = "@remote/host/x";
    let (_temp, mut store) = store_with(json!({"sectionsOrder": ["S", "T"],
        "remoteLayouts": {remote: {"section": "S", "order": 1, "work": {"state": "ready"}}},
        "slugs": {"new": {"section": "S", "order": null, "creationAfter": remote}},
    }));
    store.set_worktree_section(remote, Some("S")).unwrap();
    assert_eq!(layout(&mut store, "new")["creationAfter"], remote);
    store.set_worktree_section(remote, Some("T")).unwrap();
    let new = layout(&mut store, "new");
    assert!(new["creationAfter"].is_null());
    assert_eq!(new["creationSlot"]["key"], remote);
    // Its status is its host's to know.
    assert_eq!(new["creationSlot"].get("work"), None);
}

#[test]
fn a_row_with_an_order_leaving_leaves_its_place_and_status_to_its_followers() {
    // "x" was itself created after "w", and has been ordered since.
    let (_temp, mut store) = store_with(json!({"sectionsOrder": ["S", "T"], "slugs": {
        "w": {"section": "S", "order": 0},
        "x": {"section": "S", "order": 1, "creationAfter": "w",
              "work": {"state": "ready", "at": "2026-11-24T12:00:00Z"}},
        "new": {"section": "S", "order": null, "creationAfter": "x"},
    }}));
    store.set_worktree_section("x", Some("T")).unwrap();
    let new = layout(&mut store, "new");
    assert!(new["creationAfter"].is_null());
    assert_eq!(new["creationSlot"]["key"], "x");
    assert_eq!(new["creationSlot"]["order"], 1.0);
    assert_eq!(new["creationSlot"]["work"]["state"], "ready");
    assert_eq!(new.get("creationAs"), None);
}

#[test]
fn a_removed_section_files_its_rows_after_the_inbox_in_the_order_they_had() {
    let (_temp, mut store) = store_with(json!({
        "sectionsOrder": ["S", "Other"],
        "foldedSections": ["S", "Other"],
        "slugs": {
            "inbox": {"order": 5},
            "a": {"section": "S", "order": 1},
            "b": {"section": "S", "order": 2},
            "never": {"section": "S"},
            "new": {"section": "S", "order": null, "creationAfter": "a"},
        },
    }));
    assert_eq!(store.remove_section("S").unwrap(), 4);
    assert_eq!(
        orders(&mut store, &["inbox", "never", "a", "b", "new"]),
        [Some(5.0), Some(6.0), Some(7.0), Some(8.0), None]
    );
    let state = store.read_wt_state().unwrap();
    assert_eq!(state["foldedSections"], json!(["Other"]));
    assert!(
        !state["sectionsOrder"]
            .as_array()
            .unwrap()
            .contains(&json!("S"))
    );
    assert_eq!(state["slugs"]["new"]["creationAfter"], "a");
}

#[test]
fn a_section_move_naming_a_section_not_stored_moves_nothing() {
    let (_temp, mut store) = store_with(json!({"sectionsOrder": ["One", "Two"]}));
    let shown = ["One".to_owned(), "Two".to_owned()];
    let before = store.read_wt_state().unwrap();
    for (key, past) in [("\0stack:x", "Two"), ("Gone", "One"), ("One", "Gone")] {
        assert_eq!(
            store.move_group_past(key, past, false, &shown).unwrap(),
            Ok(false),
            "{key:?} past {past:?}"
        );
    }
    assert_eq!(store.read_wt_state().unwrap(), before);
}

#[test]
fn a_unit_identity_of_exactly_the_limit_is_extended() {
    let long = format!("first\0{}", "x".repeat(250));
    assert_eq!(long.len(), 256);
    let (_temp, mut store) = store_with(json!({"slugs": {
        "root": {"section": "S", "unitIdentity": long},
        "kid": {"section": "S", "baseBranch": "root"},
    }}));
    store
        .reparent_base_references("root", "main", Some("root"))
        .unwrap();
    assert_eq!(
        layout(&mut store, "kid")["unitIdentity"],
        format!("{long}\0kid")
    );
}

#[test]
fn a_removed_row_alone_in_its_section_keeps_where_its_stack_sorted() {
    // Stacked on a row filed elsewhere, and never ordered: it sorted by
    // the first branch of its stack.
    let (_temp, mut store) = store_with(json!({"slugs": {
        "root": {"section": "T", "order": 5},
        "mid": {"section": "S", "baseBranch": "root"},
    }}));
    store
        .reparent_base_references("mid", "main", Some("mid"))
        .unwrap();
    assert_eq!(layout(&mut store, "mid")["unitIdentity"], "root");

    // A stack of its own sorted by its own branch, which is still there.
    let (_temp, mut store) = store_with(json!({"slugs": {"solo": {"section": "S"}}}));
    store
        .reparent_base_references("solo", "main", Some("solo"))
        .unwrap();
    assert_eq!(layout(&mut store, "solo").get("unitIdentity"), None);
}

#[test]
fn a_row_removed_from_inside_a_unit_hands_its_followers_to_the_row_below() {
    let (_temp, mut store) = store_with(json!({"slugs": {
        "root": {"section": "S", "order": 5},
        "mid": {"section": "S", "baseBranch": "root"},
        "h": {"section": "S", "order": null, "creationAfter": "mid"},
    }}));
    store
        .reparent_base_references("mid", "main", Some("mid"))
        .unwrap();
    assert_eq!(layout(&mut store, "h")["creationAfter"], "root");
}

#[test]
fn a_removed_first_row_moves_only_followers_of_its_unit_in_the_section() {
    // "deep" was created after "k1" and stays in the unit behind it; "q"
    // follows "away", which is stacked on the removed row but filed
    // elsewhere, so is no part of the unit here.
    let (_temp, mut store) = store_with(json!({"slugs": {
        "root": {"section": "S", "order": 5},
        "k1": {"section": "S", "order": 2, "baseBranch": "root"},
        "deep": {"section": "S", "baseBranch": "k1", "creationAfter": "k1"},
        "away": {"section": "T", "order": 3, "baseBranch": "root"},
        "q": {"section": "S", "order": null, "creationAfter": "away"},
    }}));
    store
        .reparent_base_references("root", "main", Some("root"))
        .unwrap();
    assert_eq!(layout(&mut store, "deep")["creationAfter"], "k1");
    assert_eq!(layout(&mut store, "q")["creationAfter"], "away");
}
