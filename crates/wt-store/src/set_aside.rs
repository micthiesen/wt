//! Rows the person set aside from the board, some of them until a day. Only
//! the board reads the mark: it lists a marked row in its own view instead of
//! in the row's section, which stays stored as it was.
//!
//! A row is back when its day starts, by the stored day alone. The engine
//! then clears the mark ([`Store::end_set_aside`]) and keeps the day it did,
//! so that the row is told of once, and shown as back on the first day
//! anyone could see it rather than on a day the computer slept through.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use wt_core::{Day, SetAside};

use crate::{
    Store, StoreError,
    mutations::{layout_collection, object_entry, object_mut},
};

/// `true` on a row set aside. Builds before the return day wrote it alone.
const LATER: &str = "later";
/// The day it is back, beside [`LATER`]; a row without one has no day.
const UNTIL: &str = "laterUntil";
/// The day the engine found it back.
const BACK: &str = "laterBack";

/// How long the row of this layout entry is set aside, as stored: its day
/// may have come. A day that cannot be read is none, so the row stays where
/// the person put it.
pub fn stored_set_aside(entry: &Value) -> Option<SetAside> {
    (entry[LATER] == true).then(|| {
        entry[UNTIL]
            .as_str()
            .and_then(|day| day.parse().ok())
            .map_or(SetAside::Open, SetAside::Until)
    })
}

/// Whether the row came back today: its day has come, or was found to have
/// come earlier today.
pub fn stored_back_today(entry: &Value, today: Option<Day>) -> bool {
    match stored_set_aside(entry) {
        Some(aside) => aside.over(today),
        None => today.is_some_and(|today| entry[BACK].as_str() == Some(&today.to_string())),
    }
}

impl Store {
    /// Set rows aside, or bring them back (`None`). Returns the keys whose
    /// mark changed, or `None`, with nothing written, when a row to set aside
    /// already is: the menu that asked showed it on the board.
    pub fn set_worktrees_aside(
        &mut self,
        keys: &[String],
        aside: Option<SetAside>,
        today: Option<Day>,
    ) -> Result<Option<Vec<String>>, StoreError> {
        self.mutate_wt_state(|state| {
            let current = |state: &Value, key: &str| {
                stored_set_aside(&state[layout_collection(key)][key])
                    .filter(|aside| !aside.over(today))
            };
            if aside.is_some() && keys.iter().any(|key| current(state, key).is_some()) {
                return Ok((None, false));
            }
            let mut changed = Vec::new();
            for key in keys {
                if current(state, key) == aside {
                    continue;
                }
                let layout = object_entry(object_mut(state, layout_collection(key)), key);
                for stored in [LATER, UNTIL, BACK] {
                    layout.remove(stored);
                }
                if let Some(aside) = aside {
                    layout.insert(LATER.to_owned(), Value::Bool(true));
                    if let Some(day) = aside.until() {
                        layout.insert(UNTIL.to_owned(), json!(day));
                    }
                }
                changed.push(key.clone());
            }
            let mutated = !changed.is_empty();
            Ok((Some(changed), mutated))
        })
    }

    /// End the marks that are over among the board's rows `shown`: of those
    /// whose day has come, and of those that `landed`, for good, so that
    /// nothing brings a landed row up again. Returns the rows that came back
    /// on their day, each exactly once.
    pub fn end_set_aside(
        &mut self,
        shown: &[String],
        landed: &BTreeSet<String>,
        today: Day,
    ) -> Result<Vec<String>, StoreError> {
        self.mutate_wt_state(|state| {
            let mut back = Vec::new();
            let mut ended = false;
            for key in shown {
                let Some(aside) = stored_set_aside(&state[layout_collection(key)][key]) else {
                    continue;
                };
                let landed = landed.contains(key);
                if !landed && !aside.over(Some(today)) {
                    continue;
                }
                let layout = object_entry(object_mut(state, layout_collection(key)), key);
                for stored in [LATER, UNTIL, BACK] {
                    layout.remove(stored);
                }
                if !landed {
                    layout.insert(BACK.to_owned(), json!(today));
                    back.push(key.clone());
                }
                ended = true;
            }
            Ok((back, ended))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fresh_store;

    fn day(text: &str) -> Day {
        text.parse().unwrap()
    }

    fn entry(store: &mut Store, key: &str) -> Value {
        store.read_wt_state().unwrap()[layout_collection(key)][key].clone()
    }

    /// The mark goes with the row's record, so a slug made again starts on
    /// the board; everything else that is written about the row keeps it.
    #[test]
    fn the_mark_and_its_day_stay_through_moves_and_titles_until_the_row_is_removed() {
        let (_temp, mut store) = fresh_store();
        store.place_slug("a", Some("S"), false).unwrap();
        let keys = ["a".to_owned(), "@remote/box/one".to_owned()];
        let monday = SetAside::Until(day("2026-12-28"));
        let friday = Some(day("2026-12-25"));
        assert_eq!(
            store
                .set_worktrees_aside(&keys, Some(monday), friday)
                .unwrap()
                .as_deref(),
            Some(&keys[..])
        );
        store
            .move_worktrees_to_section(&["a".to_owned()], Some("T"))
            .unwrap();
        store.place_slug("a", Some("U"), true).unwrap();
        store
            .set_slug_title("a", "Another name", crate::TitleSource::User, None)
            .unwrap();
        assert_eq!(entry(&mut store, "a")["section"], "U");
        for key in &keys {
            assert_eq!(stored_set_aside(&entry(&mut store, key)), Some(monday));
        }
        store.set_worktrees_aside(&keys[1..], None, friday).unwrap();
        assert_eq!(stored_set_aside(&entry(&mut store, &keys[1])), None);
        assert!(entry(&mut store, &keys[1]).get(UNTIL).is_none());
        // Nothing is stored for a row that was never set aside.
        store
            .set_worktrees_aside(&["never".to_owned()], None, friday)
            .unwrap();
        assert!(entry(&mut store, "never").is_null());
        store.clear_slug_state("a").unwrap();
        store.place_slug("a", Some("S"), false).unwrap();
        assert_eq!(stored_set_aside(&entry(&mut store, "a")), None);
    }

    /// A menu shows rows of the board. One set aside from another board
    /// since is not given a day nobody saw it lose.
    #[test]
    fn a_row_already_set_aside_refuses_the_whole_write() {
        let (_temp, mut store) = fresh_store();
        let today = Some(day("2026-12-25"));
        let [one, two] = ["one", "two"].map(str::to_owned);
        store
            .set_worktrees_aside(
                std::slice::from_ref(&two),
                Some(SetAside::Until(day("2026-12-28"))),
                today,
            )
            .unwrap();
        let both = [one, two];
        assert_eq!(
            store
                .set_worktrees_aside(&both, Some(SetAside::Open), today)
                .unwrap(),
            None
        );
        assert_eq!(stored_set_aside(&entry(&mut store, "one")), None);
        // Once its day has come it is on the board, told of or not.
        assert!(
            store
                .set_worktrees_aside(&both, Some(SetAside::Open), Some(day("2026-12-28")))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            stored_set_aside(&entry(&mut store, "two")),
            Some(SetAside::Open)
        );
    }

    #[test]
    fn a_row_comes_back_once_on_the_first_day_it_is_seen() {
        let (_temp, mut store) = fresh_store();
        let shown = ["dated", "open", "landed"].map(str::to_owned);
        let friday = day("2026-12-25");
        let until = SetAside::Until(day("2026-12-27"));
        for (key, aside) in shown.iter().zip([until, SetAside::Open, until]) {
            store
                .set_worktrees_aside(std::slice::from_ref(key), Some(aside), Some(friday))
                .unwrap();
        }
        let none = BTreeSet::new();
        let landed = BTreeSet::from(["landed".to_owned()]);
        assert!(
            store
                .end_set_aside(&shown, &none, friday)
                .unwrap()
                .is_empty()
        );
        // Landing ends the mark and its day before the day comes.
        assert!(
            store
                .end_set_aside(&shown, &landed, friday)
                .unwrap()
                .is_empty()
        );
        assert_eq!(stored_set_aside(&entry(&mut store, "landed")), None);

        // The computer slept through Sunday: Tuesday is the day it is back.
        let tuesday = day("2026-12-29");
        let sleeping = entry(&mut store, "dated");
        assert!(stored_back_today(&sleeping, Some(tuesday)));
        assert!(!stored_back_today(&sleeping, Some(friday)));
        assert_eq!(
            store.end_set_aside(&shown, &none, tuesday).unwrap(),
            ["dated"]
        );
        assert!(
            store
                .end_set_aside(&shown, &none, tuesday)
                .unwrap()
                .is_empty()
        );
        let back = entry(&mut store, "dated");
        assert_eq!(stored_set_aside(&back), None);
        assert!(stored_back_today(&back, Some(tuesday)));
        assert!(!stored_back_today(&back, Some(tuesday.plus_days(1))));
        let landed = entry(&mut store, "landed");
        assert!(!stored_back_today(&landed, Some(day("2026-12-27"))));
        assert_eq!(
            stored_set_aside(&entry(&mut store, "open")),
            Some(SetAside::Open)
        );
    }

    #[test]
    fn a_mark_from_an_older_build_or_with_an_unreadable_day_has_no_day() {
        for stored in [
            json!({"later": true}),
            json!({"later": true, "laterUntil": "soon"}),
        ] {
            assert_eq!(stored_set_aside(&stored), Some(SetAside::Open));
            assert!(!stored_back_today(&stored, Some(day("2099-01-01"))));
        }
        // An older build that brings a row back leaves the day behind.
        assert_eq!(stored_set_aside(&json!({"laterUntil": "2026-12-28"})), None);
    }
}
