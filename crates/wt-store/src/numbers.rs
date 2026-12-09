//! Worktree numbers: the short alias (`WT-204`) each live worktree carries
//! beside its slug. Durable state, not a cache: a number is issued once at
//! creation (or on the first sync that finds a worktree without one), kept
//! for the worktree's life, and held for [`WORKTREE_NUMBER_HOLD_MS`] after
//! the worktree goes so that a number someone wrote down never names a
//! different worktree soon after.
//!
//! State shape, under `worktreeNumbers`:
//! `{"last": 204, "bySlug": {"<slug>": 204}, "retired": [{"number": 203,
//! "slug": "<slug>", "at": <epoch ms>}]}`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use wt_core::WORKTREE_NUMBER_MAX;

use crate::{Store, StoreError, WtState};

/// How long a removed worktree's number is held before it is issued again.
pub const WORKTREE_NUMBER_HOLD_MS: i64 = 30 * 24 * 60 * 60 * 1000;

const KEY: &str = "worktreeNumbers";

/// The number stored for `slug`, if it has one.
pub fn stored_worktree_number(state: &Value, slug: &str) -> Option<u16> {
    as_number(&state[KEY]["bySlug"][slug])
}

/// Every stored number by slug.
pub fn stored_worktree_numbers(state: &Value) -> BTreeMap<String, u16> {
    state[KEY]["bySlug"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(slug, number)| Some((slug.clone(), as_number(number)?)))
        .collect()
}

/// The number `slug` holds, or the one it held last when it has been
/// removed, so a line about a removed worktree can still name it.
pub fn last_worktree_number(state: &Value, slug: &str) -> Option<u16> {
    stored_worktree_number(state, slug).or_else(|| {
        state[KEY]["retired"]
            .as_array()?
            .iter()
            .filter(|entry| entry["slug"].as_str() == Some(slug))
            .max_by_key(|entry| entry["at"].as_i64().unwrap_or(0))
            .and_then(|entry| as_number(&entry["number"]))
    })
}

/// [`last_worktree_number`] of every slug that has held a number.
pub fn last_worktree_numbers(state: &Value) -> BTreeMap<String, u16> {
    let mut retired: Vec<&Value> = state[KEY]["retired"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    retired.sort_by_key(|entry| entry["at"].as_i64().unwrap_or(0));
    let mut numbers: BTreeMap<String, u16> = retired
        .into_iter()
        .filter_map(|entry| {
            Some((
                entry["slug"].as_str()?.to_owned(),
                as_number(&entry["number"])?,
            ))
        })
        .collect();
    numbers.extend(stored_worktree_numbers(state));
    numbers
}

fn as_number(value: &Value) -> Option<u16> {
    value
        .as_u64()
        .and_then(|number| u16::try_from(number).ok())
        .filter(|number| (1..=WORKTREE_NUMBER_MAX).contains(number))
}

fn numbers_mut(state: &mut WtState) -> &mut Map<String, Value> {
    let numbers = crate::mutations::object_mut(state, KEY);
    if !numbers.get("bySlug").is_some_and(Value::is_object) {
        numbers.insert("bySlug".to_owned(), json!({}));
    }
    if !numbers.get("retired").is_some_and(Value::is_array) {
        numbers.insert("retired".to_owned(), json!([]));
    }
    numbers
}

/// Numbers retired within the hold window, each with when it was retired.
fn held(numbers: &Map<String, Value>, now_ms: i64) -> BTreeMap<u16, i64> {
    let mut held = BTreeMap::new();
    for entry in numbers["retired"].as_array().into_iter().flatten() {
        let (Some(number), Some(at)) = (as_number(&entry["number"]), entry["at"].as_i64()) else {
            continue;
        };
        if now_ms.saturating_sub(at) < WORKTREE_NUMBER_HOLD_MS {
            let latest = held.entry(number).or_insert(at);
            *latest = (*latest).max(at);
        }
    }
    held
}

/// Issue the next number to `slug`: the first after the last one issued,
/// wrapping from [`WORKTREE_NUMBER_MAX`] to 1, that no live worktree holds
/// and that was not retired within the hold window. With none free, the
/// number retired longest ago is reused.
fn issue(state: &mut WtState, slug: &str, now_ms: i64) -> Option<u16> {
    let numbers = numbers_mut(state);
    let live: BTreeSet<u16> = numbers["bySlug"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, number)| as_number(number))
        .collect();
    let held = held(numbers, now_ms);
    let last = numbers.get("last").and_then(as_number).unwrap_or(0);
    let free = (1..=WORKTREE_NUMBER_MAX)
        .map(|step| (last + step - 1) % WORKTREE_NUMBER_MAX + 1)
        .find(|number| !live.contains(number) && !held.contains_key(number));
    let number = match free {
        Some(number) => number,
        None => {
            let (number, at) = held
                .iter()
                .filter(|(number, _)| !live.contains(number))
                .min_by_key(|(number, at)| (**at, **number))
                .map(|(number, at)| (*number, *at))?;
            tracing::warn!(
                number,
                retired_at_ms = at,
                slug,
                "every worktree number is live or held; reusing the one retired longest ago"
            );
            number
        }
    };
    if let Some(retired) = numbers.get_mut("retired").and_then(Value::as_array_mut) {
        retired.retain(|entry| as_number(&entry["number"]) != Some(number));
    }
    numbers.insert("last".to_owned(), json!(number));
    if let Some(by_slug) = numbers.get_mut("bySlug").and_then(Value::as_object_mut) {
        by_slug.insert(slug.to_owned(), json!(number));
    }
    stamp_issued(numbers, slug, now_ms);
    Some(number)
}

/// When `slug`'s number was issued, or last confirmed by its creation.
fn stamp_issued(numbers: &mut Map<String, Value>, slug: &str, now_ms: i64) {
    let issued = numbers.entry("issuedAt").or_insert_with(|| json!({}));
    if !issued.is_object() {
        *issued = json!({});
    }
    issued[slug] = json!(now_ms);
}

/// Take `slug`'s number back and hold it from `now_ms`. Entries past the
/// hold are dropped here, which keeps the list to a month of removals.
fn retire(state: &mut WtState, slug: &str, now_ms: i64) -> Option<u16> {
    let numbers = numbers_mut(state);
    let number = numbers
        .get_mut("bySlug")
        .and_then(Value::as_object_mut)
        .and_then(|by_slug| by_slug.remove(slug))
        .as_ref()
        .and_then(as_number)?;
    if let Some(issued) = numbers.get_mut("issuedAt").and_then(Value::as_object_mut) {
        issued.remove(slug);
    }
    if let Some(retired) = numbers.get_mut("retired").and_then(Value::as_array_mut) {
        retired.retain(|entry| {
            entry["at"]
                .as_i64()
                .is_some_and(|at| now_ms.saturating_sub(at) < WORKTREE_NUMBER_HOLD_MS)
        });
        retired.push(json!({"number": number, "slug": slug, "at": now_ms}));
    }
    Some(number)
}

/// What a backfill would change, from facts that hold inside the write
/// it runs in. A listing only says which worktrees to look at; whether one
/// gets a number, or gives one back, is decided by the durable record:
///
/// - A numbered slug gives its number back when that number predates the
///   slug's current `createdAt` (the slug was reused by a build that did
///   not retire it), or when a removal record is newer than the number
///   (removed by a build that did not retire it). A worktree the listing
///   left out keeps its number: only removal retires one.
/// - A listed slug without a number gets one unless a removal of it (a
///   retired number or a removal record) is at or after its current
///   creation. A listing read before a removal names a worktree that is
///   gone by the time this runs, and must not number it again.
///
/// Creation and removal are the writers for their own slug; this is the
/// backfill for worktrees made before numbers or by an older build.
fn backfill_plan(state: &WtState, listed: &BTreeSet<String>) -> (Vec<String>, Vec<String>) {
    let created = |slug: &str| {
        state["slugs"][slug]["createdAt"]
            .as_str()
            .and_then(wt_core::parse_iso_millis)
    };
    let latest = |entries: Vec<(&'_ str, i64)>| {
        let mut latest: BTreeMap<String, i64> = BTreeMap::new();
        for (slug, at) in entries {
            let at_most = latest.entry(slug.to_owned()).or_insert(at);
            *at_most = (*at_most).max(at);
        }
        latest
    };
    let removed = latest(
        state["removed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                Some((
                    entry["slug"].as_str()?,
                    wt_core::parse_iso_millis(entry["removedAt"].as_str()?)?,
                ))
            })
            .collect(),
    );
    let mut gone = latest(
        state[KEY]["retired"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| Some((entry["slug"].as_str()?, entry["at"].as_i64()?)))
            .collect(),
    );
    for (slug, at) in &removed {
        let at_most = gone.entry(slug.clone()).or_insert(*at);
        *at_most = (*at_most).max(*at);
    }
    let numbered = stored_worktree_numbers(state);
    let issued = |slug: &str| state[KEY]["issuedAt"][slug].as_i64();
    let stale: Vec<String> = numbered
        .keys()
        .filter(|slug| {
            let Some(issued) = issued(slug) else {
                return false;
            };
            created(slug).is_some_and(|created| issued < created)
                || removed
                    .get(slug.as_str())
                    .is_some_and(|removed| *removed >= issued)
        })
        .cloned()
        .collect();
    let mut missing: Vec<(i64, String)> = listed
        .iter()
        .filter(|slug| !numbered.contains_key(*slug) || stale.contains(slug))
        .filter(|slug| {
            let created = created(slug);
            match (gone.get(slug.as_str()).copied(), created) {
                (None, _) => true,
                (Some(gone), Some(created)) => created > gone,
                (Some(_), None) => false,
            }
        })
        .map(|slug| (created(slug).unwrap_or(i64::MAX), slug.clone()))
        .collect();
    missing.sort();
    (stale, missing.into_iter().map(|(_, slug)| slug).collect())
}

/// Apply [`backfill_plan`]: stale numbers are retired, then the eligible
/// worktrees are numbered, oldest creation first (slugs with no recorded
/// creation last, by name), so the first run over an existing fleet numbers
/// it the same way every time.
fn backfill(state: &mut WtState, listed: &BTreeSet<String>, now_ms: i64) -> bool {
    let (stale, missing) = backfill_plan(state, listed);
    for slug in &stale {
        retire(state, slug, now_ms);
    }
    for slug in &missing {
        issue(state, slug, now_ms);
    }
    !stale.is_empty() || !missing.is_empty()
}

impl Store {
    /// The stored numbers, after a [`backfill`] for the worktrees in
    /// `listed` (local worktrees from an inventory read that succeeded, the
    /// main clone excluded) when it would change anything. That is how an
    /// existing fleet is numbered on the first run of a build that has
    /// numbers. The listing may be older than the write: the backfill
    /// decides from the durable record inside it. A read-only store only
    /// reads.
    pub fn worktree_numbers(
        &mut self,
        listed: &BTreeSet<String>,
        now_ms: i64,
    ) -> Result<BTreeMap<String, u16>, StoreError> {
        let state = self.read_wt_state()?;
        let (stale, missing) = backfill_plan(&state, listed);
        if self.is_read_only() || (stale.is_empty() && missing.is_empty()) {
            return Ok(stored_worktree_numbers(&state));
        }
        self.mutate_wt_state(|state| {
            let changed = backfill(state, listed, now_ms);
            Ok((stored_worktree_numbers(state), changed))
        })
    }

    /// Give `slug` a number unless it has one: a creation calls this once
    /// the worktree exists and its `createdAt` is recorded. A backfill that
    /// ran while the checkout was being prepared may have numbered it
    /// already: that number stays, stamped as confirmed now so it does not
    /// read as predating the creation.
    pub fn ensure_worktree_number(
        &mut self,
        slug: &str,
        now_ms: i64,
    ) -> Result<Option<u16>, StoreError> {
        self.mutate_wt_state(|state| {
            if let Some(number) = stored_worktree_number(state, slug) {
                stamp_issued(numbers_mut(state), slug, now_ms);
                return Ok((Some(number), true));
            }
            let number = issue(state, slug, now_ms);
            Ok((number, number.is_some()))
        })
    }

    /// Take back `slug`'s number and hold it: its worktree was removed, or
    /// a new worktree is about to reuse the slug and must not inherit it.
    pub fn retire_worktree_number(
        &mut self,
        slug: &str,
        now_ms: i64,
    ) -> Result<Option<u16>, StoreError> {
        self.mutate_wt_state(|state| {
            let number = retire(state, slug, now_ms);
            Ok((number, number.is_some()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutations::empty_state;

    const NOW: i64 = 1_800_000_000_000;
    const DAY: i64 = 24 * 60 * 60 * 1000;

    fn live(slugs: &[&str]) -> BTreeSet<String> {
        slugs.iter().map(|slug| (*slug).to_owned()).collect()
    }

    #[test]
    fn numbers_are_issued_in_sequence_after_the_last_one() {
        let mut state = empty_state();
        assert_eq!(issue(&mut state, "a", NOW), Some(1));
        assert_eq!(issue(&mut state, "b", NOW), Some(2));
        // Retiring does not rewind: the next is still after the last issued.
        assert_eq!(retire(&mut state, "b", NOW), Some(2));
        assert_eq!(issue(&mut state, "c", NOW), Some(3));
        assert_eq!(stored_worktree_number(&state, "a"), Some(1));
        assert_eq!(stored_worktree_number(&state, "b"), None);
    }

    #[test]
    fn allocation_wraps_after_999_and_skips_live_and_held_numbers() {
        let mut state = empty_state();
        state[KEY] = json!({
            "last": 998,
            "bySlug": {"live-one": 1, "live-999": 999},
            "retired": [
                {"number": 2, "slug": "recent", "at": NOW - 29 * DAY},
                {"number": 3, "slug": "old", "at": NOW - 31 * DAY},
            ],
        });
        // 999 is live, 1 is live, 2 is held: 3's hold has run out.
        assert_eq!(issue(&mut state, "new", NOW), Some(3));
        assert_eq!(state[KEY]["last"], 3);
        // A reissued number leaves the retired list.
        assert!(
            state[KEY]["retired"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["number"] != 3)
        );
        // Wrapping from 999 itself.
        let mut state = empty_state();
        state[KEY] = json!({"last": 999, "bySlug": {}, "retired": []});
        assert_eq!(issue(&mut state, "first", NOW), Some(1));
    }

    #[test]
    fn a_held_number_is_released_after_thirty_days() {
        let mut state = empty_state();
        state[KEY] = json!({"last": WORKTREE_NUMBER_MAX, "bySlug": {}, "retired": []});
        issue(&mut state, "a", NOW);
        assert_eq!(retire(&mut state, "a", NOW), Some(1));
        state[KEY]["last"] = json!(WORKTREE_NUMBER_MAX);
        assert_eq!(issue(&mut state, "b", NOW + 29 * DAY), Some(2));
        state[KEY]["last"] = json!(WORKTREE_NUMBER_MAX);
        assert_eq!(issue(&mut state, "c", NOW + 30 * DAY), Some(1));
    }

    #[test]
    fn with_nothing_free_the_number_retired_longest_ago_is_reused() {
        let mut state = empty_state();
        let mut by_slug = Map::new();
        for number in 1..=WORKTREE_NUMBER_MAX {
            if ![10, 20, 30].contains(&number) {
                by_slug.insert(format!("s{number}"), json!(number));
            }
        }
        state[KEY] = json!({
            "last": 5,
            "bySlug": by_slug,
            "retired": [
                {"number": 10, "slug": "x", "at": NOW - DAY},
                {"number": 20, "slug": "y", "at": NOW - 3 * DAY},
                {"number": 30, "slug": "z", "at": NOW - 2 * DAY},
            ],
        });
        assert_eq!(issue(&mut state, "new", NOW), Some(20));
        assert_eq!(issue(&mut state, "newer", NOW), Some(30));
        assert_eq!(issue(&mut state, "newest", NOW), Some(10));
        // Every number live: there is nothing to issue.
        assert_eq!(issue(&mut state, "none", NOW), None);
        assert_eq!(stored_worktree_number(&state, "none"), None);
    }

    #[test]
    fn the_first_sync_numbers_a_fleet_by_creation_and_is_stable() {
        let fleet = || {
            let mut state = empty_state();
            state["slugs"] = json!({
                "late": {"createdAt": "2026-03-01T00:00:00Z"},
                "early": {"createdAt": "2026-01-01T00:00:00Z"},
                "unknown-b": {},
                "middle": {"createdAt": "2026-02-01T00:00:00Z"},
            });
            state
        };
        let slugs = live(&["late", "early", "unknown-b", "unknown-a", "middle"]);
        let mut state = fleet();
        assert!(backfill(&mut state, &slugs, NOW));
        let expected: BTreeMap<String, u16> = [
            ("early", 1),
            ("middle", 2),
            ("late", 3),
            ("unknown-a", 4),
            ("unknown-b", 5),
        ]
        .into_iter()
        .map(|(slug, number)| (slug.to_owned(), number))
        .collect();
        assert_eq!(stored_worktree_numbers(&state), expected);
        // Idempotent: a second sync changes nothing, and a fresh run over
        // the same fleet gives the same numbers.
        let before = state.clone();
        assert!(!backfill(&mut state, &slugs, NOW + DAY));
        assert_eq!(state, before);
        let mut again = fleet();
        backfill(&mut again, &slugs, NOW + 5 * DAY);
        assert_eq!(stored_worktree_numbers(&again), expected);
    }

    #[test]
    fn a_listing_that_leaves_a_worktree_out_retires_nothing() {
        let mut state = empty_state();
        backfill(&mut state, &live(&["a", "b"]), NOW);
        assert!(!backfill(&mut state, &live(&[]), NOW));
        assert!(backfill(&mut state, &live(&["a", "c"]), NOW));
        // Only removal gives a number back; a listing that misses `b` is
        // not evidence that it is gone.
        assert_eq!(stored_worktree_number(&state, "b"), Some(2));
        assert_eq!(stored_worktree_number(&state, "c"), Some(3));
    }

    fn removal(slug: &str, removed_at: &str) -> crate::RemovedWorktree {
        crate::RemovedWorktree {
            slug: slug.into(),
            branch: format!("feature/{slug}"),
            removed_at: removed_at.into(),
            work: None,
            automations_paused: None,
            extra: Default::default(),
        }
    }

    fn store_with(slugs: Value) -> (tempfile::TempDir, Store) {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::open(
            temp.path().join("wt.sqlite"),
            crate::RepositoryIdentity::new("repo", "/repo"),
        )
        .unwrap();
        store
            .mutate_wt_state(|state| {
                state["slugs"] = slugs;
                Ok(((), true))
            })
            .unwrap();
        (temp, store)
    }

    /// `NOW` and a day after it, as removal records write them.
    const NOW_ISO: &str = "2027-01-15T08:00:00Z";
    const DAY_AFTER_ISO: &str = "2027-01-16T08:00:00Z";

    #[test]
    fn a_listing_read_before_a_removal_does_not_number_the_removed_worktree() {
        let (_temp, mut store) = store_with(json!({
            "x": {"createdAt": "2027-01-01T00:00:00Z"},
            "y": {"createdAt": "2027-01-02T00:00:00Z"},
        }));
        let listing = live(&["x", "y"]);
        assert_eq!(store.worktree_numbers(&listing, NOW).unwrap().len(), 2);
        // Another command listed x, then x was removed before its write.
        store
            .record_removed_worktrees(&[removal("x", NOW_ISO)], NOW)
            .unwrap();
        store.retire_worktree_number("x", NOW).unwrap();
        let numbers = store.worktree_numbers(&listing, NOW + 1).unwrap();
        assert_eq!(numbers.get("x"), None, "no phantom live number");
        let state = store.read_wt_state().unwrap();
        assert_eq!(last_worktree_number(&state, "x"), Some(1));
        assert_eq!(state["removed"][0]["number"], 1);
    }

    #[test]
    fn a_listing_read_before_a_creation_does_not_take_the_new_worktrees_number() {
        let (_temp, mut store) = store_with(json!({"x": {"createdAt": "2027-01-01T00:00:00Z"}}));
        let listing = live(&["x"]);
        store.worktree_numbers(&listing, NOW).unwrap();
        // y is created after the listing was read: its slug is reset, its
        // creation recorded, and it is numbered.
        store.retire_worktree_number("y", NOW).unwrap();
        store
            .mutate_wt_state(|state| {
                state["slugs"]["y"] = json!({"createdAt": NOW_ISO});
                Ok(((), true))
            })
            .unwrap();
        assert_eq!(store.ensure_worktree_number("y", NOW + 1).unwrap(), Some(2));
        let numbers = store.worktree_numbers(&listing, NOW + 2).unwrap();
        assert_eq!(
            numbers.get("y"),
            Some(&2),
            "WT_ID stays what creation issued"
        );
        assert_eq!(
            store
                .worktree_numbers(&live(&["x", "y"]), NOW + 3)
                .unwrap()
                .get("y"),
            Some(&2)
        );
    }

    #[test]
    fn a_number_backfilled_during_creation_is_kept_by_it() {
        let (_temp, mut store) = store_with(json!({}));
        // A backfill numbers a new checkout before its creation is recorded.
        store.worktree_numbers(&live(&["y"]), NOW).unwrap();
        store
            .mutate_wt_state(|state| {
                state["slugs"]["y"] = json!({"createdAt": DAY_AFTER_ISO});
                Ok(((), true))
            })
            .unwrap();
        assert_eq!(
            store.ensure_worktree_number("y", NOW + DAY).unwrap(),
            Some(1)
        );
        assert_eq!(
            store
                .worktree_numbers(&live(&["y"]), NOW + 2 * DAY)
                .unwrap()
                .get("y"),
            Some(&1)
        );
    }

    /// The shape of a fleet upgraded from a build without numbers: slug
    /// records outlive their worktrees, and the worktrees that build removed
    /// left removal records with no number. Removed history shows those
    /// rows beside the live ones, but only the listed live worktrees are
    /// numbered, once.
    #[test]
    fn an_upgraded_fleet_numbers_its_live_worktrees_and_not_its_history() {
        let (_temp, mut store) = store_with(json!({
            "live-a": {"createdAt": "2027-01-01T00:00:00Z"},
            "live-b": {"createdAt": "2027-01-02T00:00:00Z"},
            "gone": {"createdAt": "2027-01-03T00:00:00Z"},
        }));
        store
            .record_removed_worktrees(&[removal("gone", NOW_ISO)], NOW)
            .unwrap();
        // A listing read just before `gone` was removed still names it.
        let numbers = store
            .worktree_numbers(&live(&["live-a", "live-b", "gone"]), NOW + 1)
            .unwrap();
        let expected: BTreeMap<String, u16> = [("live-a".to_owned(), 1), ("live-b".to_owned(), 2)]
            .into_iter()
            .collect();
        assert_eq!(numbers, expected);
        let state = store.read_wt_state().unwrap();
        assert_eq!(last_worktree_number(&state, "gone"), None);
        assert_eq!(
            store
                .worktree_numbers(&live(&["live-a", "live-b"]), NOW + 2)
                .unwrap(),
            expected
        );
        assert_eq!(
            store.read_wt_state().unwrap(),
            state,
            "a second backfill writes nothing"
        );
    }

    #[test]
    fn a_slug_reused_or_removed_by_an_older_build_gives_its_number_back() {
        let (_temp, mut store) = store_with(json!({
            "x": {"createdAt": "2027-01-01T00:00:00Z"},
            "z": {"createdAt": "2027-01-01T00:00:00Z"},
        }));
        store.worktree_numbers(&live(&["x", "z"]), NOW).unwrap();
        // An older build removes x and makes a new worktree with its slug,
        // and removes z; neither retires a number.
        store
            .mutate_wt_state(|state| {
                state["slugs"]["x"]["createdAt"] = json!(DAY_AFTER_ISO);
                Ok(((), true))
            })
            .unwrap();
        store
            .record_removed_worktrees(&[removal("z", DAY_AFTER_ISO)], NOW + DAY)
            .unwrap();
        let numbers = store
            .worktree_numbers(&live(&["x"]), NOW + 2 * DAY)
            .unwrap();
        assert_eq!(numbers.get("x"), Some(&3), "the new x is not the old WT-1");
        assert_eq!(numbers.get("z"), None);
        let state = store.read_wt_state().unwrap();
        assert_eq!(last_worktree_number(&state, "z"), Some(2));
    }

    #[test]
    fn store_numbers_survive_reopen_and_a_reused_slug_gets_a_fresh_number() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wt.sqlite");
        let identity = || crate::RepositoryIdentity::new("repo", "/repo");
        let mut store = Store::open(&path, identity()).unwrap();
        let numbers = store.worktree_numbers(&live(&["a", "b"]), NOW).unwrap();
        assert_eq!(numbers.get("a"), Some(&1));
        drop(store);
        let mut store = Store::open(&path, identity()).unwrap();
        assert_eq!(store.ensure_worktree_number("a", NOW).unwrap(), Some(1));
        assert_eq!(store.ensure_worktree_number("c", NOW).unwrap(), Some(3));
        assert_eq!(store.retire_worktree_number("a", NOW).unwrap(), Some(1));
        assert_eq!(store.ensure_worktree_number("a", NOW).unwrap(), Some(4));
        let mut read_only = Store::open_read_only(&path, identity()).unwrap();
        // A read-only store reports what is stored and writes nothing.
        let numbers = read_only.worktree_numbers(&live(&["a", "z"]), NOW).unwrap();
        assert_eq!(numbers.get("z"), None);
        assert_eq!(numbers.get("b"), Some(&2));
    }

    #[test]
    fn a_removed_worktree_is_still_named_by_the_number_it_held_last() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wt.sqlite");
        let mut store =
            Store::open(&path, crate::RepositoryIdentity::new("repo", "/repo")).unwrap();
        store.worktree_numbers(&live(&["a", "b"]), NOW).unwrap();
        store
            .record_removed_worktrees(
                &[crate::RemovedWorktree {
                    slug: "a".into(),
                    branch: "feature/a".into(),
                    // NOW, so the record is inside history's age window.
                    removed_at: "2027-01-15T08:00:00Z".into(),
                    work: None,
                    automations_paused: None,
                    extra: Default::default(),
                }],
                NOW,
            )
            .unwrap();
        store.retire_worktree_number("a", NOW).unwrap();
        store.ensure_worktree_number("a", NOW + 1).unwrap();
        store.retire_worktree_number("a", NOW + 2).unwrap();
        let state = store.read_wt_state().unwrap();
        assert_eq!(stored_worktree_number(&state, "a"), None);
        // Restored once and removed again: the later number names it.
        assert_eq!(last_worktree_number(&state, "a"), Some(3));
        assert_eq!(
            last_worktree_numbers(&state),
            [("a".into(), 3), ("b".into(), 2)].into()
        );
        // The removal record keeps the number it held then.
        assert_eq!(state["removed"][0]["number"], 1);
    }
}
