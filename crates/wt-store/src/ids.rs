//! Worktree IDs: the two-character alias (`B4`) each
//! live worktree carries beside its slug. Durable state, not a cache: an ID
//! is issued once at creation (or by the engine's backfill, for a worktree
//! it lists without one), kept for the worktree's life, and held for
//! [`WORKTREE_ID_HOLD_MS`] after the worktree goes so that an ID someone
//! wrote down never names a different worktree soon after.
//!
//! State shape, under `worktreeIds`:
//! `{"last": "B4", "bySlug": {"<slug>": "B4"}, "retired": [{"id": "NH",
//! "slug": "<slug>", "at": <epoch ms>}], "issuedAt": {"<slug>": <epoch ms>}}`.
//! The numeric `worktreeNumbers` of v0.2.8 is left as it was, for that
//! build; this one neither reads nor writes it.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use wt_core::{WORKTREE_ID_COUNT, WorktreeId};

use crate::{Store, StoreError, WtState};

/// How long a removed worktree's ID is held before it is issued again.
const WORKTREE_ID_HOLD_MS: i64 = 30 * 24 * 60 * 60 * 1000;

const KEY: &str = "worktreeIds";

/// The ID stored for `slug`, if it has one.
pub fn stored_worktree_id(state: &Value, slug: &str) -> Option<WorktreeId> {
    as_id(&state[KEY]["bySlug"][slug])
}

/// Every stored ID by slug.
pub fn stored_worktree_ids(state: &Value) -> BTreeMap<String, WorktreeId> {
    state[KEY]["bySlug"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(slug, id)| Some((slug.clone(), as_id(id)?)))
        .collect()
}

/// The ID `slug` holds, or the one it held last when it has been
/// removed, so a line about a removed worktree can still name it.
pub fn last_worktree_id(state: &Value, slug: &str) -> Option<WorktreeId> {
    stored_worktree_id(state, slug).or_else(|| {
        state[KEY]["retired"]
            .as_array()?
            .iter()
            .filter(|entry| entry["slug"].as_str() == Some(slug))
            .max_by_key(|entry| entry["at"].as_i64().unwrap_or(0))
            .and_then(|entry| as_id(&entry["id"]))
    })
}

/// [`last_worktree_id`] of every slug that has held an ID.
pub fn last_worktree_ids(state: &Value) -> BTreeMap<String, WorktreeId> {
    let mut retired: Vec<&Value> = state[KEY]["retired"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    retired.sort_by_key(|entry| entry["at"].as_i64().unwrap_or(0));
    let mut ids: BTreeMap<String, WorktreeId> = retired
        .into_iter()
        .filter_map(|entry| Some((entry["slug"].as_str()?.to_owned(), as_id(&entry["id"])?)))
        .collect();
    ids.extend(stored_worktree_ids(state));
    ids
}

fn as_id(value: &Value) -> Option<WorktreeId> {
    value.as_str().and_then(WorktreeId::parse)
}

fn ids_mut(state: &mut WtState) -> &mut Map<String, Value> {
    let ids = crate::mutations::object_mut(state, KEY);
    if !ids.get("bySlug").is_some_and(Value::is_object) {
        ids.insert("bySlug".to_owned(), json!({}));
    }
    if !ids.get("retired").is_some_and(Value::is_array) {
        ids.insert("retired".to_owned(), json!([]));
    }
    ids
}

/// IDs retired within the hold window, each with when it was retired.
fn held(ids: &Map<String, Value>, now_ms: i64) -> BTreeMap<WorktreeId, i64> {
    let mut held = BTreeMap::new();
    for entry in ids["retired"].as_array().into_iter().flatten() {
        let (Some(id), Some(at)) = (as_id(&entry["id"]), entry["at"].as_i64()) else {
            continue;
        };
        if now_ms.saturating_sub(at) < WORKTREE_ID_HOLD_MS {
            let latest = held.entry(id).or_insert(at);
            *latest = (*latest).max(at);
        }
    }
    held
}

/// Issue the next ID to `slug`: the first after the last one issued, in
/// [`WorktreeId::next`]'s fixed order, that is issuable, that no live
/// worktree holds and that was not retired within the hold window. With
/// none free, the ID retired longest ago is reused.
fn issue(state: &mut WtState, slug: &str, now_ms: i64) -> Option<WorktreeId> {
    let ids = ids_mut(state);
    let live: BTreeSet<WorktreeId> = ids["bySlug"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, id)| as_id(id))
        .collect();
    let held = held(ids, now_ms);
    let first = WorktreeId::from_index(0)?;
    let last = ids.get("last").and_then(as_id).unwrap_or(first);
    let free = std::iter::successors(Some(last.next()), |id| Some(id.next()))
        .take(usize::from(WORKTREE_ID_COUNT))
        .find(|id| id.issuable() && !live.contains(id) && !held.contains_key(id));
    let id = match free {
        Some(id) => id,
        None => {
            let (id, at) = held
                .iter()
                .filter(|(id, _)| !live.contains(id))
                .min_by_key(|(id, at)| (**at, **id))
                .map(|(id, at)| (*id, *at))?;
            tracing::warn!(
                id = %id,
                retired_at_ms = at,
                slug,
                "every worktree ID is live or held; reusing the one retired longest ago"
            );
            id
        }
    };
    if let Some(retired) = ids.get_mut("retired").and_then(Value::as_array_mut) {
        retired.retain(|entry| as_id(&entry["id"]) != Some(id));
    }
    ids.insert("last".to_owned(), json!(id));
    if let Some(by_slug) = ids.get_mut("bySlug").and_then(Value::as_object_mut) {
        by_slug.insert(slug.to_owned(), json!(id));
    }
    stamp_issued(ids, slug, now_ms);
    Some(id)
}

/// When `slug`'s ID was issued, or last confirmed by its creation.
fn stamp_issued(ids: &mut Map<String, Value>, slug: &str, now_ms: i64) {
    let issued = ids.entry("issuedAt").or_insert_with(|| json!({}));
    if !issued.is_object() {
        *issued = json!({});
    }
    issued[slug] = json!(now_ms);
}

/// Take `slug`'s ID back and hold it from `now_ms`. Entries past the
/// hold are dropped here, which keeps the list to a month of removals.
fn retire(state: &mut WtState, slug: &str, now_ms: i64) -> Option<WorktreeId> {
    let ids = ids_mut(state);
    let id = ids
        .get_mut("bySlug")
        .and_then(Value::as_object_mut)
        .and_then(|by_slug| by_slug.remove(slug))
        .as_ref()
        .and_then(as_id)?;
    if let Some(issued) = ids.get_mut("issuedAt").and_then(Value::as_object_mut) {
        issued.remove(slug);
    }
    if let Some(retired) = ids.get_mut("retired").and_then(Value::as_array_mut) {
        retired.retain(|entry| {
            entry["at"]
                .as_i64()
                .is_some_and(|at| now_ms.saturating_sub(at) < WORKTREE_ID_HOLD_MS)
        });
        retired.push(json!({"id": id, "slug": slug, "at": now_ms}));
    }
    Some(id)
}

/// What a backfill would change, from facts that hold inside the write
/// it runs in. A listing only says which worktrees to look at; whether one
/// gets an ID, or gives one back, is decided by the durable record:
///
/// - A given IDs slug gives its ID back when that ID predates the
///   slug's current `createdAt` (the slug was reused by a build that did
///   not retire it), or when a removal record is not older than the ID
///   (removed by a build that did not retire it). A worktree the listing
///   left out keeps its ID: only removal retires one.
/// - A listed slug without an ID gets one unless a removal of it (a
///   retired ID or a removal record) is at or after its current
///   creation. A listing read before a removal names a worktree that is
///   gone by the time this runs, and must not ID it again.
///
/// Creation and removal are the writers for their own slug; this is the
/// backfill for worktrees made before IDs or by an older build.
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
    let holding = stored_worktree_ids(state);
    let issued = |slug: &str| state[KEY]["issuedAt"][slug].as_i64();
    let stale: Vec<String> = holding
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
        .filter(|slug| !holding.contains_key(*slug) || stale.contains(slug))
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

/// Apply [`backfill_plan`]: stale IDs are retired, then the eligible
/// worktrees are given IDs, oldest creation first (slugs with no recorded
/// creation last, by name), so the first run over an existing fleet IDs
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
    /// Run a [`backfill`] for the worktrees in `listed` (local worktrees
    /// from an inventory read that succeeded, the main clone excluded) and
    /// return the stored IDs after it. That is how an existing fleet, or a
    /// worktree made outside wt, is given an ID. The listing may be older
    /// than the write: the backfill decides from the durable record inside
    /// it, and writes only when it would change something.
    pub fn backfill_worktree_ids(
        &mut self,
        listed: &BTreeSet<String>,
        now_ms: i64,
    ) -> Result<BTreeMap<String, WorktreeId>, StoreError> {
        let state = self.read_wt_state()?;
        let (stale, missing) = backfill_plan(&state, listed);
        if stale.is_empty() && missing.is_empty() {
            return Ok(stored_worktree_ids(&state));
        }
        self.mutate_wt_state(|state| {
            let changed = backfill(state, listed, now_ms);
            Ok((stored_worktree_ids(state), changed))
        })
    }

    /// Give `slug` an ID unless it has one: a creation calls this once
    /// the worktree exists and its `createdAt` is recorded. A backfill that
    /// ran while the checkout was being prepared may have given IDs it
    /// already: that ID stays, stamped as confirmed now so it does not
    /// read as predating the creation.
    pub fn ensure_worktree_id(
        &mut self,
        slug: &str,
        now_ms: i64,
    ) -> Result<Option<WorktreeId>, StoreError> {
        self.mutate_wt_state(|state| {
            if let Some(id) = stored_worktree_id(state, slug) {
                stamp_issued(ids_mut(state), slug, now_ms);
                return Ok((Some(id), true));
            }
            let id = issue(state, slug, now_ms);
            Ok((id, id.is_some()))
        })
    }

    /// Give a worktree restored from history the ID it held last, when the
    /// hold kept it and no live worktree has it; otherwise as
    /// [`Store::ensure_worktree_id`]. It is the same worktree, so the ID
    /// someone wrote down still names it.
    pub fn restore_worktree_id(
        &mut self,
        slug: &str,
        now_ms: i64,
    ) -> Result<Option<WorktreeId>, StoreError> {
        self.mutate_wt_state(|state| {
            if let Some(id) = stored_worktree_id(state, slug) {
                stamp_issued(ids_mut(state), slug, now_ms);
                return Ok((Some(id), true));
            }
            let live: BTreeSet<WorktreeId> = stored_worktree_ids(state).into_values().collect();
            let ids = ids_mut(state);
            let held_by_slug = ids["retired"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|entry| entry["slug"].as_str() == Some(slug))
                .max_by_key(|entry| entry["at"].as_i64().unwrap_or(0))
                .and_then(|entry| as_id(&entry["id"]))
                .filter(|id| !live.contains(id) && held(ids, now_ms).contains_key(id));
            let Some(id) = held_by_slug else {
                let id = issue(state, slug, now_ms);
                return Ok((id, id.is_some()));
            };
            if let Some(retired) = ids.get_mut("retired").and_then(Value::as_array_mut) {
                retired.retain(|entry| as_id(&entry["id"]) != Some(id));
            }
            if let Some(by_slug) = ids.get_mut("bySlug").and_then(Value::as_object_mut) {
                by_slug.insert(slug.to_owned(), json!(id));
            }
            stamp_issued(ids, slug, now_ms);
            Ok((Some(id), true))
        })
    }

    /// Take back `slug`'s ID and hold it: its worktree was removed, or
    /// a new worktree is about to reuse the slug and must not inherit it.
    pub fn retire_worktree_id(
        &mut self,
        slug: &str,
        now_ms: i64,
    ) -> Result<Option<WorktreeId>, StoreError> {
        self.mutate_wt_state(|state| {
            let id = retire(state, slug, now_ms);
            Ok((id, id.is_some()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutations::empty_state;

    const NOW: i64 = 1_800_000_000_000;
    const DAY: i64 = 24 * 60 * 60 * 1000;

    /// The `k`th ID a fresh repository issues (from 1).
    fn nth(k: usize) -> WorktreeId {
        let mut state = empty_state();
        (1..=k)
            .map(|index| issue(&mut state, &format!("s{index}"), NOW).unwrap())
            .last()
            .unwrap()
    }

    fn live(slugs: &[&str]) -> BTreeSet<String> {
        slugs.iter().map(|slug| (*slug).to_owned()).collect()
    }

    #[test]
    fn ids_are_issued_in_a_fixed_order_after_the_last_one() {
        let mut state = empty_state();
        let a = issue(&mut state, "a", NOW).unwrap();
        let b = issue(&mut state, "b", NOW).unwrap();
        assert_eq!(b, a.next());
        // Retiring does not rewind: the next is still after the last issued.
        assert_eq!(retire(&mut state, "b", NOW), Some(b));
        assert_eq!(issue(&mut state, "c", NOW), Some(b.next()));
        assert_eq!(stored_worktree_id(&state, "a"), Some(a));
        assert_eq!(stored_worktree_id(&state, "b"), None);
        assert_eq!(state[KEY]["bySlug"]["a"], json!(a.to_string()));
    }

    #[test]
    fn allocation_skips_live_held_and_withheld_ids() {
        let id = |text: &str| WorktreeId::parse(text).unwrap();
        // Find a last ID whose next three are all issuable, then make the
        // first live and the second held: the third is issued.
        let last = (0..WORKTREE_ID_COUNT)
            .filter_map(WorktreeId::from_index)
            .find(|id| {
                [id.next(), id.next().next(), id.next().next().next()]
                    .iter()
                    .all(|id| id.issuable())
            })
            .unwrap();
        let (live, held, free) = (last.next(), last.next().next(), last.next().next().next());
        let mut state = empty_state();
        state[KEY] = json!({
            "last": last,
            "bySlug": {"live": live},
            "retired": [
                {"id": held, "slug": "recent", "at": NOW - 29 * DAY},
                {"id": free, "slug": "old", "at": NOW - 31 * DAY},
            ],
        });
        assert_eq!(issue(&mut state, "new", NOW), Some(free));
        assert_eq!(state[KEY]["last"], json!(free));
        // A reissued ID leaves the retired list.
        assert!(
            state[KEY]["retired"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["id"] != json!(free))
        );
        // An ID that reads as something else is stepped over.
        let before_wt = (0..WORKTREE_ID_COUNT)
            .filter_map(WorktreeId::from_index)
            .find(|candidate| candidate.next() == id("WT"))
            .unwrap();
        let mut state = empty_state();
        state[KEY] = json!({"last": before_wt, "bySlug": {}, "retired": []});
        assert_eq!(issue(&mut state, "first", NOW), Some(id("WT").next()));
    }

    #[test]
    fn a_held_id_is_released_after_thirty_days() {
        let mut state = empty_state();
        let a = issue(&mut state, "a", NOW).unwrap();
        assert_eq!(retire(&mut state, "a", NOW), Some(a));
        let before_a = || {
            json!(
                (0..WORKTREE_ID_COUNT)
                    .filter_map(WorktreeId::from_index)
                    .find(|id| id.next() == a)
                    .unwrap()
            )
        };
        state[KEY]["last"] = before_a();
        assert_eq!(issue(&mut state, "b", NOW + 29 * DAY), Some(a.next()));
        state[KEY]["last"] = before_a();
        assert_eq!(issue(&mut state, "c", NOW + 30 * DAY), Some(a));
    }

    /// Retiring prunes holds older than the window, and only those: a
    /// later removal must not release an earlier one's ID early.
    #[test]
    fn retiring_keeps_the_holds_still_running_and_drops_the_expired() {
        let mut state = empty_state();
        let a = issue(&mut state, "a", NOW).unwrap();
        issue(&mut state, "b", NOW).unwrap();
        issue(&mut state, "c", NOW).unwrap();
        retire(&mut state, "a", NOW);
        retire(&mut state, "b", NOW + 29 * DAY);
        assert_eq!(last_worktree_id(&state, "a"), Some(a));
        retire(&mut state, "c", NOW + 30 * DAY);
        assert_eq!(last_worktree_id(&state, "a"), None, "its month is over");
        let held: Vec<&str> = state[KEY]["retired"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["slug"].as_str())
            .collect();
        assert_eq!(held, ["b", "c"]);
    }

    #[test]
    fn with_nothing_free_the_id_retired_longest_ago_is_reused() {
        let mut state = empty_state();
        let all: Vec<WorktreeId> = (0..WORKTREE_ID_COUNT)
            .filter_map(WorktreeId::from_index)
            .collect();
        let (x, y, z) = (all[10], all[20], all[30]);
        let by_slug: Map<String, Value> = all
            .iter()
            .filter(|id| ![x, y, z].contains(id))
            .map(|id| (format!("s{id}"), json!(id)))
            .collect();
        state[KEY] = json!({
            "last": all[5],
            "bySlug": by_slug,
            "retired": [
                {"id": x, "slug": "x", "at": NOW - DAY},
                {"id": y, "slug": "y", "at": NOW - 3 * DAY},
                {"id": z, "slug": "z", "at": NOW - 2 * DAY},
            ],
        });
        assert_eq!(issue(&mut state, "new", NOW), Some(y));
        assert_eq!(issue(&mut state, "newer", NOW), Some(z));
        assert_eq!(issue(&mut state, "newest", NOW), Some(x));
        // Every ID live: there is nothing to issue.
        assert_eq!(issue(&mut state, "none", NOW), None);
        assert_eq!(stored_worktree_id(&state, "none"), None);
    }

    #[test]
    fn the_numeric_ids_of_v0_2_8_are_left_alone_and_every_live_worktree_gets_an_id() {
        let mut state = empty_state();
        state["slugs"] = json!({
            "late": {"createdAt": "2026-03-01T00:00:00Z"},
            "early": {"createdAt": "2026-01-01T00:00:00Z"},
        });
        let old = json!({"last": 7, "bySlug": {"early": 6, "late": 7}, "retired": [{"number": 3, "slug": "gone", "at": NOW}]});
        state["worktreeNumbers"] = old.clone();
        assert!(backfill(&mut state, &live(&["early", "late"]), NOW));
        assert_eq!(stored_worktree_id(&state, "early"), Some(nth(1)));
        assert_eq!(stored_worktree_id(&state, "late"), Some(nth(2)));
        assert_eq!(last_worktree_id(&state, "gone"), None);
        assert_eq!(
            state["worktreeNumbers"], old,
            "the older build's numbers stay for it"
        );
    }

    #[test]
    fn the_first_backfill_gives_a_fleet_ids_by_creation_and_is_stable() {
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
        let expected: BTreeMap<String, WorktreeId> = [
            ("early", 1),
            ("middle", 2),
            ("late", 3),
            ("unknown-a", 4),
            ("unknown-b", 5),
        ]
        .into_iter()
        .map(|(slug, k)| (slug.to_owned(), nth(k)))
        .collect();
        assert_eq!(stored_worktree_ids(&state), expected);
        // Idempotent: a second backfill changes nothing, and a fresh run over
        // the same fleet gives the same IDs.
        let before = state.clone();
        assert!(!backfill(&mut state, &slugs, NOW + DAY));
        assert_eq!(state, before);
        let mut again = fleet();
        backfill(&mut again, &slugs, NOW + 5 * DAY);
        assert_eq!(stored_worktree_ids(&again), expected);
    }

    #[test]
    fn a_listing_that_leaves_a_worktree_out_retires_nothing() {
        let mut state = empty_state();
        backfill(&mut state, &live(&["a", "b"]), NOW);
        assert!(!backfill(&mut state, &live(&[]), NOW));
        assert!(backfill(&mut state, &live(&["a", "c"]), NOW));
        // Only removal gives an ID back; a listing that misses `b` is
        // not evidence that it is gone.
        assert_eq!(stored_worktree_id(&state, "b"), Some(nth(2)));
        assert_eq!(stored_worktree_id(&state, "c"), Some(nth(3)));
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
    fn a_listing_read_before_a_removal_gives_the_removed_worktree_no_id() {
        let (_temp, mut store) = store_with(json!({
            "x": {"createdAt": "2027-01-01T00:00:00Z"},
            "y": {"createdAt": "2027-01-02T00:00:00Z"},
        }));
        let listing = live(&["x", "y"]);
        assert_eq!(store.backfill_worktree_ids(&listing, NOW).unwrap().len(), 2);
        // Another command listed x, then x was removed before its write.
        store
            .record_removed_worktrees(&[removal("x", NOW_ISO)], NOW)
            .unwrap();
        store.retire_worktree_id("x", NOW).unwrap();
        let ids = store.backfill_worktree_ids(&listing, NOW + 1).unwrap();
        assert_eq!(ids.get("x"), None, "no phantom live ID");
        let state = store.read_wt_state().unwrap();
        assert_eq!(last_worktree_id(&state, "x"), Some(nth(1)));
        assert_eq!(state["removed"][0]["id"], json!(nth(1)));
    }

    #[test]
    fn a_listing_read_before_a_creation_does_not_take_the_new_worktrees_id() {
        let (_temp, mut store) = store_with(json!({"x": {"createdAt": "2027-01-01T00:00:00Z"}}));
        let listing = live(&["x"]);
        store.backfill_worktree_ids(&listing, NOW).unwrap();
        // y is created after the listing was read: its slug is reset, its
        // creation recorded, and it is given an ID.
        store.retire_worktree_id("y", NOW).unwrap();
        store
            .mutate_wt_state(|state| {
                state["slugs"]["y"] = json!({"createdAt": NOW_ISO});
                Ok(((), true))
            })
            .unwrap();
        assert_eq!(
            store.ensure_worktree_id("y", NOW + 1).unwrap(),
            Some(nth(2))
        );
        let ids = store.backfill_worktree_ids(&listing, NOW + 2).unwrap();
        assert_eq!(
            ids.get("y"),
            Some(&nth(2)),
            "WT_ID stays what creation issued"
        );
        assert_eq!(
            store
                .backfill_worktree_ids(&live(&["x", "y"]), NOW + 3)
                .unwrap()
                .get("y"),
            Some(&nth(2))
        );
    }

    #[test]
    fn an_id_backfilled_during_creation_is_kept_by_it() {
        let (_temp, mut store) = store_with(json!({}));
        // A backfill gives a new checkout an ID before its creation is recorded.
        store.backfill_worktree_ids(&live(&["y"]), NOW).unwrap();
        store
            .mutate_wt_state(|state| {
                state["slugs"]["y"] = json!({"createdAt": DAY_AFTER_ISO});
                Ok(((), true))
            })
            .unwrap();
        assert_eq!(
            store.ensure_worktree_id("y", NOW + DAY).unwrap(),
            Some(nth(1))
        );
        assert_eq!(
            store
                .backfill_worktree_ids(&live(&["y"]), NOW + 2 * DAY)
                .unwrap()
                .get("y"),
            Some(&nth(1))
        );
    }

    /// The shape of a fleet upgraded from a build without IDs: slug
    /// records outlive their worktrees, and the worktrees that build removed
    /// left removal records with no ID. Removed history shows those
    /// rows beside the live ones, but only the listed live worktrees are
    /// given IDs, once.
    #[test]
    fn an_upgraded_fleet_gives_ids_to_its_live_worktrees_and_not_its_history() {
        let (_temp, mut store) = store_with(json!({
            "live-a": {"createdAt": "2027-01-01T00:00:00Z"},
            "live-b": {"createdAt": "2027-01-02T00:00:00Z"},
            "gone": {"createdAt": "2027-01-03T00:00:00Z"},
        }));
        store
            .record_removed_worktrees(&[removal("gone", NOW_ISO)], NOW)
            .unwrap();
        // A listing read just before `gone` was removed still names it.
        let ids = store
            .backfill_worktree_ids(&live(&["live-a", "live-b", "gone"]), NOW + 1)
            .unwrap();
        let expected: BTreeMap<String, WorktreeId> =
            [("live-a".to_owned(), nth(1)), ("live-b".to_owned(), nth(2))]
                .into_iter()
                .collect();
        assert_eq!(ids, expected);
        let state = store.read_wt_state().unwrap();
        assert_eq!(last_worktree_id(&state, "gone"), None);
        assert_eq!(
            store
                .backfill_worktree_ids(&live(&["live-a", "live-b"]), NOW + 2)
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
    fn a_slug_reused_or_removed_by_an_older_build_gives_its_id_back() {
        let (_temp, mut store) = store_with(json!({
            "x": {"createdAt": "2027-01-01T00:00:00Z"},
            "z": {"createdAt": "2027-01-01T00:00:00Z"},
        }));
        store
            .backfill_worktree_ids(&live(&["x", "z"]), NOW)
            .unwrap();
        // An older build removes x and makes a new worktree with its slug,
        // and removes z; neither retires an ID.
        store
            .mutate_wt_state(|state| {
                state["slugs"]["x"]["createdAt"] = json!(DAY_AFTER_ISO);
                Ok(((), true))
            })
            .unwrap();
        store
            .record_removed_worktrees(&[removal("z", DAY_AFTER_ISO)], NOW + DAY)
            .unwrap();
        let ids = store
            .backfill_worktree_ids(&live(&["x"]), NOW + 2 * DAY)
            .unwrap();
        assert_eq!(
            ids.get("x"),
            Some(&nth(3)),
            "the new x does not keep the old ID"
        );
        assert_eq!(ids.get("z"), None);
        let state = store.read_wt_state().unwrap();
        assert_eq!(stored_worktree_id(&state, "z"), None, "z gave its ID back");
        assert_eq!(last_worktree_id(&state, "z"), Some(nth(2)));
    }

    /// A listed slug is numbered only when its current creation is after
    /// its last removal: one removed in the same instant it was created is
    /// that removal, not a new worktree.
    #[test]
    fn a_slug_is_numbered_again_only_when_created_after_its_removal() {
        let mut state = empty_state();
        state["slugs"] = json!({
            "again": {"createdAt": "2027-01-15T08:00:00.001Z"},
            "same": {"createdAt": NOW_ISO},
        });
        state["removed"] = json!([
            {"slug": "again", "removedAt": NOW_ISO},
            {"slug": "same", "removedAt": NOW_ISO},
        ]);
        backfill(&mut state, &live(&["again", "same"]), NOW + DAY);
        assert_eq!(stored_worktree_id(&state, "again"), Some(nth(1)));
        assert_eq!(stored_worktree_id(&state, "same"), None);
    }

    #[test]
    fn store_ids_survive_reopen_and_a_reused_slug_gets_a_fresh_id() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wt.sqlite");
        let identity = || crate::RepositoryIdentity::new("repo", "/repo");
        let mut store = Store::open(&path, identity()).unwrap();
        let ids = store
            .backfill_worktree_ids(&live(&["a", "b"]), NOW)
            .unwrap();
        assert_eq!(ids.get("a"), Some(&nth(1)));
        drop(store);
        let mut store = Store::open(&path, identity()).unwrap();
        assert_eq!(store.ensure_worktree_id("a", NOW).unwrap(), Some(nth(1)));
        assert_eq!(store.ensure_worktree_id("c", NOW).unwrap(), Some(nth(3)));
        assert_eq!(store.retire_worktree_id("a", NOW).unwrap(), Some(nth(1)));
        assert_eq!(store.ensure_worktree_id("a", NOW).unwrap(), Some(nth(4)));
        let mut read_only = Store::open_read_only(&path, identity()).unwrap();
        let ids = stored_worktree_ids(&read_only.read_wt_state().unwrap());
        assert_eq!(ids.get("a"), Some(&nth(4)));
        assert_eq!(ids.get("b"), Some(&nth(2)));
    }

    #[test]
    fn a_restored_worktree_takes_back_the_id_it_held() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wt.sqlite");
        let mut store =
            Store::open(&path, crate::RepositoryIdentity::new("repo", "/repo")).unwrap();
        store
            .backfill_worktree_ids(&live(&["a", "b"]), NOW)
            .unwrap();
        // The slug is retired again as its creation starts.
        store.retire_worktree_id("a", NOW).unwrap();
        store.retire_worktree_id("a", NOW + 1).unwrap();
        assert_eq!(
            store.ensure_worktree_id("c", NOW + 2).unwrap(),
            Some(nth(3))
        );
        assert_eq!(
            store.restore_worktree_id("a", NOW + 3).unwrap(),
            Some(nth(1))
        );
        assert_eq!(
            store.ensure_worktree_id("d", NOW + 4).unwrap(),
            Some(nth(4))
        );
        // Past the hold nothing says the ID was this worktree's.
        store.retire_worktree_id("b", NOW).unwrap();
        assert_eq!(
            store.restore_worktree_id("b", NOW + 31 * DAY).unwrap(),
            Some(nth(5))
        );
    }

    #[test]
    fn a_removed_worktree_is_still_named_by_the_id_it_held_last() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wt.sqlite");
        let mut store =
            Store::open(&path, crate::RepositoryIdentity::new("repo", "/repo")).unwrap();
        store
            .backfill_worktree_ids(&live(&["a", "b"]), NOW)
            .unwrap();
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
        store.retire_worktree_id("a", NOW).unwrap();
        store.ensure_worktree_id("a", NOW + 1).unwrap();
        store.retire_worktree_id("a", NOW + 2).unwrap();
        let state = store.read_wt_state().unwrap();
        assert_eq!(stored_worktree_id(&state, "a"), None);
        // Restored once and removed again: the later ID names it.
        assert_eq!(last_worktree_id(&state, "a"), Some(nth(3)));
        assert_eq!(
            last_worktree_ids(&state),
            [("a".into(), nth(3)), ("b".into(), nth(2))].into()
        );
        // The removal record keeps the ID it held then.
        assert_eq!(state["removed"][0]["id"], json!(nth(1)));
    }
}
