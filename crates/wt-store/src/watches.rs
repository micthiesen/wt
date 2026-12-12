//! Watches in the durable state: `state["watches"]`, an array of
//! [`wt_core::watch::Watch`] records.
//!
//! Records are rewritten through their typed form, which carries keys this
//! build does not know. An entry this build cannot read at all is left
//! exactly as it is: it is listed nowhere and changed by nothing but an
//! explicit cancel of its id.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use wt_core::{
    OwedRecord, OwnerLanding, WatchChange, WorktreeEventKind,
    watch::{
        Condition, OwnerRemoval, WATCHES_MAX, WATCHES_PER_SLUG_MAX, Watch, WatchAction,
        WatchActions, WatchCondition, WatchStamps,
    },
};

use crate::{RemovedWorktree, Store, StoreError, WakeCompletion, WtState, events::EventLog};

const KEY: &str = "watches";
const ID_ALPHABET: &[u8; 32] = b"abcdefghjkmnopqrstuvwxyz23456789";
const ID_LENGTH: usize = 6;
const CLEARED_GATE: &str = "clearedGate";
/// When the last notice of timed watches missed in a gap was raised.
const MISSED_WAKE_NOTICE: &str = "missedWakeNoticeAt";

/// The gate text a watch has already cleared, for the wake that follows.
pub fn cleared_gate(watch: &Watch) -> Option<&str> {
    watch.extra.get(CLEARED_GATE)?.as_str()
}

/// A watch to set. The store assigns its id and its owner's incarnation.
#[derive(Clone, Debug, PartialEq)]
pub struct NewWatch {
    pub slug: String,
    pub by: String,
    /// The setter's local UTC offset, for text written about the watch later.
    pub utc_offset_minutes: i32,
    pub when: Vec<WatchCondition>,
    pub then: WatchActions,
    /// What the watch wakes its session for must happen before the next
    /// production release (`wt wake --before-release`). Kept with the watch
    /// and carried to the due step it becomes.
    pub before_release: bool,
}

/// Why [`Store::add_watch`] wrote nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum WatchRefusal {
    NoConditions,
    NoActions,
    TooManyForSlug {
        slug: String,
    },
    TooMany,
    /// The watch would clear a gate the worktree does not have now.
    GateChanged {
        current: Option<String>,
    },
    /// The worktree the setter saw is not the one that has the slug now.
    OwnerChanged,
    /// This exact watch is already pending.
    AlreadySet {
        watch: Box<Watch>,
    },
}

impl std::fmt::Display for WatchRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoConditions => f.write_str("a watch needs at least one condition"),
            Self::NoActions => {
                f.write_str("a watch needs something to do once its conditions hold")
            }
            Self::TooManyForSlug { slug } => write!(
                f,
                "{slug} already has {WATCHES_PER_SLUG_MAX} watches; cancel one first"
            ),
            Self::TooMany => write!(
                f,
                "this repository already has {WATCHES_MAX} watches; cancel one first"
            ),
            Self::GateChanged { current: None } => f.write_str("there is no gate to clear"),
            Self::GateChanged {
                current: Some(current),
            } => write!(f, "the gate now reads: {current}"),
            Self::OwnerChanged => f.write_str("the worktree was removed or created again"),
            Self::AlreadySet { watch } => write!(f, "watch {} already waits for that", watch.id),
        }
    }
}

impl std::error::Error for WatchRefusal {}

/// Why [`Store::move_wake`] wrote nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveRefusal {
    /// Every condition has held: the wake is on its way.
    Met,
    /// The watch clears a gate; what clears a gate is set with its status.
    ClearsGate,
    /// The watch wakes no session.
    NoWake,
}

impl std::fmt::Display for MoveRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Met => "its conditions have held and its wake is being delivered",
            Self::ClearsGate => "it clears a gate, which wt status --until sets",
            Self::NoWake => "it wakes no session",
        })
    }
}

impl std::error::Error for MoveRefusal {}

/// What [`Store::deliver_unblock`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnblockDelivery {
    Cleared,
    /// The watch is gone or no longer owes the gate: nothing was written.
    NotOwed,
    /// The gate reads something else; the watch was dropped.
    GateChanged,
}

/// Which watches [`Store::cancel_watches`] removes.
#[derive(Clone, Copy, Debug)]
pub enum WatchSelector<'a> {
    Ids(&'a [String]),
    /// Every watch on `slug` that `by` set.
    SetBy {
        slug: &'a str,
        by: &'a str,
    },
}

/// The watches in a state snapshot that this build can read.
pub fn stored_watches(state: &WtState) -> Vec<Watch> {
    entries(state).iter().filter_map(read).collect()
}

impl Store {
    /// Set a watch. A watch that clears the gate must name the gate text the
    /// worktree has at this moment, and replaces the pending one that would
    /// have cleared it; given no wake of its own, it keeps that one's.
    /// Refused as [`WatchRefusal::AlreadySet`] when the same setter already
    /// has a pending watch there with the same conditions and actions.
    pub fn add_watch(
        &mut self,
        new: NewWatch,
        now_ms: i64,
    ) -> Result<Result<Watch, WatchRefusal>, StoreError> {
        self.add_watch_checked(new, now_ms, None)
    }

    /// Set a watch from a menu that showed the worktree as `incarnation`
    /// (its `createdAt`). Refused when the slug names another worktree now.
    pub fn add_watch_seen(
        &mut self,
        new: NewWatch,
        now_ms: i64,
        incarnation: Option<&str>,
    ) -> Result<Result<Watch, WatchRefusal>, StoreError> {
        self.add_watch_checked(new, now_ms, Some(incarnation))
    }

    fn add_watch_checked(
        &mut self,
        new: NewWatch,
        now_ms: i64,
        seen: Option<Option<&str>>,
    ) -> Result<Result<Watch, WatchRefusal>, StoreError> {
        let candidates = candidate_ids()?;
        self.mutate_wt_state_logged(|state, log| {
            let set = insert_watch(state, log, new, now_ms, seen, &candidates)?;
            let changed = set.is_ok();
            Ok((set, changed))
        })
    }

    /// Move a pending wake to the time `at`: it replaces the times the
    /// watch waits for, or joins its other conditions when it has none, so
    /// the wake comes no sooner than `at` and only once the rest hold as
    /// before. The watch keeps its id, prompt, setter and what it has seen
    /// of its other conditions; `by` is who moved it, for the history.
    /// `None` when the worktree `slug` has no pending watch `id`.
    pub fn move_wake(
        &mut self,
        slug: &str,
        id: &str,
        at: WatchCondition,
        by: &str,
    ) -> Result<Option<Result<Watch, MoveRefusal>>, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let incarnation = created_at(state, slug).map(str::to_owned);
            let Some((index, mut watch)) = entries(state)
                .iter()
                .enumerate()
                .filter(|(_, entry)| {
                    text(entry, "id") == Some(id) && text(entry, "slug") == Some(slug)
                })
                .find_map(|(index, entry)| read(entry).map(|watch| (index, watch)))
                .filter(|(_, watch)| watch.owned_by(incarnation.as_deref()))
            else {
                return Ok((None, false));
            };
            let refusal = if watch.then.unblock.is_some() {
                Some(MoveRefusal::ClearsGate)
            } else if !watch.wakes_owner() {
                Some(MoveRefusal::NoWake)
            } else if watch.is_met() {
                Some(MoveRefusal::Met)
            } else {
                None
            };
            if let Some(refusal) = refusal {
                return Ok((Some(Err(refusal)), false));
            }
            let timed = |cond: &WatchCondition| matches!(cond.cond, Condition::At { .. });
            // The time keeps its place, so an evaluation judged on the old
            // time finds its stamp stale and cannot mark the watch met.
            match watch.when.iter().position(timed) {
                Some(first) => {
                    watch.when[first] = at;
                    let mut index = 0;
                    watch.when.retain(|cond| {
                        let keep = index == first || !timed(cond);
                        index += 1;
                        keep
                    });
                }
                None => watch.when.push(at),
            }
            entries_mut(state)[index] = serde_json::to_value(&watch)?;
            crate::owed::wake_moved(state, &watch);
            log.best_effort(|log| crate::owed::log_wake_moved(log, &watch, by));
            Ok((Some(Ok(watch)), true))
        })
    }

    /// The watches this build can read: all of them, or one worktree's.
    pub fn list_watches(&mut self, slug: Option<&str>) -> Result<Vec<Watch>, StoreError> {
        let mut watches = stored_watches(&self.read_wt_state()?);
        watches.retain(|watch| slug.is_none_or(|slug| watch.slug == slug));
        Ok(watches)
    }

    /// Remove watches, recording who cancelled them (`None` for the person).
    /// Returns the ones removed.
    pub fn cancel_watches(
        &mut self,
        which: WatchSelector<'_>,
        by: Option<&str>,
    ) -> Result<Vec<Watch>, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let removed = remove_where(state, |entry| match which {
                WatchSelector::Ids(ids) => {
                    text(entry, "id").is_some_and(|id| ids.iter().any(|wanted| wanted == id))
                }
                WatchSelector::SetBy { slug, by } => {
                    text(entry, "slug") == Some(slug) && text(entry, "by") == Some(by)
                }
            });
            let changed = !removed.is_empty();
            let cancelled: Vec<Watch> = removed.iter().filter_map(read).collect();
            crate::owed::forget_kept(state, cancelled.iter().map(|watch| watch.id.as_str()));
            log.best_effort(|log| {
                cancelled
                    .iter()
                    .try_for_each(|watch| record(log, watch, WatchChange::Cancelled, by, None))
            });
            Ok((cancelled, changed))
        })
    }

    /// Cancel one watch from a menu that showed it on the worktree
    /// `incarnation` names, set by `by`. `None` when that watch is no longer
    /// there to cancel: it fired, was cancelled, or its slug names another
    /// worktree now. Recorded as cancelled by the person.
    pub fn cancel_watch_seen(
        &mut self,
        id: &str,
        slug: &str,
        by: &str,
        incarnation: Option<&str>,
    ) -> Result<Option<Watch>, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            if created_at(state, slug) != incarnation {
                return Ok((None, false));
            }
            let removed = remove_where(state, |entry| {
                text(entry, "id") == Some(id)
                    && text(entry, "slug") == Some(slug)
                    && text(entry, "by") == Some(by)
            });
            let cancelled = removed.first().and_then(read);
            crate::owed::forget_kept(state, cancelled.iter().map(|watch| watch.id.as_str()));
            log.best_effort(|log| match &cancelled {
                Some(watch) => record(log, watch, WatchChange::Cancelled, None, None),
                None => Ok(()),
            });
            Ok((cancelled, !removed.is_empty()))
        })
    }

    /// Store what evaluations found. Writes only when a record changes, and
    /// returns whether it wrote. A watch met by this call gets its history
    /// event here, once.
    pub fn apply_evaluation(&mut self, stamps: &[WatchStamps]) -> Result<bool, StoreError> {
        if stamps.is_empty() {
            return Ok(false);
        }
        self.mutate_wt_state_logged(|state, log| {
            let mut met = Vec::new();
            let mut changed = false;
            for entry in stored_mut(state) {
                let Some(stamps) = stamps
                    .iter()
                    .find(|stamps| text(entry, "id") == Some(stamps.id.as_str()))
                else {
                    continue;
                };
                let Some(mut watch) = read(entry) else {
                    continue;
                };
                let applied = stamps.apply(&mut watch);
                if applied.changed {
                    *entry = serde_json::to_value(&watch)?;
                    changed = true;
                }
                if applied.newly_met {
                    met.push(watch);
                }
            }
            log.best_effort(|log| {
                met.iter()
                    .try_for_each(|watch| record(log, watch, WatchChange::Held, None, None))
            });
            Ok((changed, changed))
        })
    }

    /// Record that one action of a watch is done: it is no longer owed, and
    /// a watch that owes nothing more is deleted. Returns whether the action
    /// was still owed, so a second call changes nothing.
    ///
    /// A wake completed here closes on delivery whatever its worktree has
    /// landed. Whoever delivers a wake uses [`Self::complete_wake`], which
    /// keeps it owed after landing.
    pub fn complete_action(&mut self, id: &str, action: WatchAction) -> Result<bool, StoreError> {
        Ok(self.finish_action(id, action, false, None)? != WakeCompletion::NotOwed)
    }

    /// Record that a watch's wake was delivered. Delivery is not
    /// completion: when the worktree's own work had landed (or may have:
    /// `landing` unknown), the wake becomes a due step that stays owed
    /// until it is closed with [`Self::close_owed`]. The wake leaves the
    /// watch and the step is stored in one transaction, so no crash loses
    /// both, and a second call finds nothing owed. A wake delivered before
    /// landing closes here, as coordination always has, unless it is what
    /// an earlier pull request's check became ([`Watch::owed_on_delivery`]).
    ///
    /// `unconfirmed` is a wake sent without proof it reached the session;
    /// it is not sent again and the step and its history say so. `now_ms`
    /// is when the step came due.
    pub fn complete_wake(
        &mut self,
        id: &str,
        landing: OwnerLanding,
        unconfirmed: bool,
        now_ms: i64,
    ) -> Result<WakeCompletion, StoreError> {
        self.finish_action(id, WatchAction::Wake, unconfirmed, Some((landing, now_ms)))
    }

    fn finish_action(
        &mut self,
        id: &str,
        action: WatchAction,
        unconfirmed: bool,
        delivered: Option<(OwnerLanding, i64)>,
    ) -> Result<WakeCompletion, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let Some(index) = entries(state)
                .iter()
                .position(|entry| text(entry, "id") == Some(id))
            else {
                return Ok((WakeCompletion::NotOwed, false));
            };
            let Some(mut watch) = read(&entries(state)[index]) else {
                return Ok((WakeCompletion::NotOwed, false));
            };
            // An earlier pull request's check stays owed wherever the
            // worktree's current work stands.
            // It has been due since its check was, where that was seen.
            let due_at_ms = delivered
                .filter(|(landing, _)| landing.owes() || watch.owed_on_delivery())
                .map(|(_, now_ms)| {
                    crate::owed::kept_due_since(state, &watch.id)
                        .map_or(now_ms, |since| since.min(now_ms))
                });
            // A watch that outlived its worktree has no row left to owe it.
            let step = due_at_ms
                .filter(|_| !watch.owner_gone)
                .and_then(|due_at_ms| OwedRecord::from_wake(&watch, due_at_ms, unconfirmed));
            let Some(text) = watch.then.take(action) else {
                return Ok((WakeCompletion::NotOwed, false));
            };
            // The wake that follows tells the session its gate is gone.
            if action == WatchAction::Unblock {
                watch
                    .extra
                    .insert(CLEARED_GATE.to_owned(), Value::String(text));
            }
            if watch.then.is_empty() {
                entries_mut(state).remove(index);
            } else {
                entries_mut(state)[index] = serde_json::to_value(&watch)?;
            }
            let change = match action {
                WatchAction::Unblock => WatchChange::ClearedGate,
                WatchAction::Notify => WatchChange::Notified,
                WatchAction::Wake => WatchChange::Woken,
            };
            let Some(step) = step else {
                log.best_effort(|log| record_event(log, &watch, change, None, None, unconfirmed));
                return Ok((WakeCompletion::Closed, true));
            };
            let evicted = crate::owed::push_due(state, &step)?;
            log.best_effort(|log| crate::owed::log_due(log, &step, &evicted));
            Ok((WakeCompletion::Due(Box::new(step)), true))
        })
    }

    /// Clear the gate a met watch was set to clear, in one transaction with
    /// the record that it did, so no crash leaves one without the other and
    /// a second call finds nothing owed. The gate is cleared only while it
    /// still reads the text the watch witnessed; state, risk, note, author
    /// and timestamp are kept. When it reads anything else the gate the
    /// watch belonged to is gone, and the whole watch goes with it, its
    /// wake included.
    pub fn deliver_unblock(&mut self, id: &str) -> Result<UnblockDelivery, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let Some(index) = entries(state)
                .iter()
                .position(|entry| text(entry, "id") == Some(id))
            else {
                return Ok((UnblockDelivery::NotOwed, false));
            };
            let Some(mut watch) = read(&entries(state)[index]) else {
                return Ok((UnblockDelivery::NotOwed, false));
            };
            let Some(witness) = watch.then.unblock.clone() else {
                return Ok((UnblockDelivery::NotOwed, false));
            };
            if gate(state, &watch.slug) != Some(witness.as_str()) {
                entries_mut(state).remove(index);
                log.best_effort(|log| {
                    record(
                        log,
                        &watch,
                        WatchChange::Dropped,
                        None,
                        Some("the gate it was to clear was cleared or changed"),
                    )
                });
                return Ok((UnblockDelivery::GateChanged, true));
            }
            watch.then.unblock = None;
            // The wake that follows tells the session its gate is gone.
            watch
                .extra
                .insert(CLEARED_GATE.to_owned(), Value::String(witness));
            // Before the status write, which drops what still clears the
            // slug's gate.
            if watch.then.is_empty() {
                entries_mut(state).remove(index);
            } else {
                entries_mut(state)[index] = serde_json::to_value(&watch)?;
            }
            crate::mutations::clear_gate(state, log, &watch.slug)?;
            log.best_effort(|log| record(log, &watch, WatchChange::ClearedGate, None, None));
            Ok((UnblockDelivery::Cleared, true))
        })
    }

    /// Claim the one notice of timed watches missed in a gap that began at
    /// `since_ms`. Every engine judging this repository's watches (the
    /// service, in-process boards) sees the same gap within seconds of the
    /// others; the first to claim it raises the notice. False when a notice
    /// was raised after the gap began, which covers this gap too.
    pub fn claim_missed_wake_notice(
        &mut self,
        since_ms: i64,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let raised = state.get(MISSED_WAKE_NOTICE).and_then(Value::as_i64);
            if raised.is_some_and(|at| at >= since_ms) {
                return Ok((false, false));
            }
            if let Some(state) = state.as_object_mut() {
                state.insert(MISSED_WAKE_NOTICE.to_owned(), Value::from(now_ms));
            }
            Ok((true, true))
        })
    }

    /// Settle the watches whose worktree is gone. `live` maps every live
    /// worktree's slug to its `createdAt` and must come from a confirmed
    /// inventory: a slug missing from it is treated as removed.
    /// `landing_commits` gives, per removed slug, the commit that carried
    /// its work onto the base branch, where one is known.
    ///
    /// A watch that only tells the person outlives an owner whose removal
    /// record says it landed, with its own-row conditions rewritten onto the
    /// landing commit. Every other ownerless watch is dropped, with a
    /// history event saying why. Returns the dropped watches.
    ///
    /// A due step whose worktree is gone moves onto that worktree's removal
    /// record, where it can still be closed; with no such record retained
    /// it is dropped, with a history event.
    pub fn drop_orphans(
        &mut self,
        live: &BTreeMap<String, Option<String>>,
        landing_commits: &BTreeMap<String, String>,
        now_ms: i64,
    ) -> Result<Vec<Watch>, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let removed: Vec<RemovedWorktree> = state
                .get("removed")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
                .collect();
            let mut dropped = Vec::new();
            let mut changed = false;
            let mut kept = Vec::new();
            for entry in entries(state) {
                let orphan = read(entry).filter(|watch| {
                    !watch.owner_gone
                        && !live
                            .get(&watch.slug)
                            .is_some_and(|created_at| watch.owned_by(created_at.as_deref()))
                });
                let Some(watch) = orphan else {
                    kept.push(entry.clone());
                    continue;
                };
                changed = true;
                // A record older than the watch is an earlier incarnation's.
                let landed = removed.iter().any(|record| {
                    record.slug == watch.slug
                        && wt_core::parse_iso_millis(&record.removed_at)
                            .is_some_and(|removed_at| removed_at >= watch.created_at_ms)
                        && crate::is_merged_removal(record)
                });
                let removal = OwnerRemoval {
                    landed,
                    landing_commit: landing_commits.get(&watch.slug).map(String::as_str),
                };
                match watch.without_owner(removal, now_ms) {
                    Ok(next) => kept.push(serde_json::to_value(&next)?),
                    Err(reason) => dropped.push((watch, reason)),
                }
            }
            if changed {
                *entries_mut(state) = kept;
            }
            let (dropped_steps, steps_changed) = crate::owed::settle_orphans(state, live);
            changed |= steps_changed;
            log.best_effort(|log| {
                crate::owed::log_dropped(log, &dropped_steps, live)?;
                dropped
                    .iter()
                    // The slug's history now belongs to a later worktree.
                    .filter(|(watch, _)| !live.contains_key(&watch.slug))
                    .try_for_each(|(watch, reason)| {
                        record(
                            log,
                            watch,
                            WatchChange::Dropped,
                            None,
                            Some(reason.as_str()),
                        )
                    })
            });
            let dropped = dropped.into_iter().map(|(watch, _)| watch).collect();
            Ok((dropped, changed))
        })
    }
}

/// Whether `slug` and the repository have room for `more` watches.
pub(crate) fn room_for(state: &WtState, slug: &str, more: usize) -> Result<(), WatchRefusal> {
    let of_slug = entries(state)
        .iter()
        .filter(|entry| text(entry, "slug") == Some(slug))
        .count();
    if of_slug + more > WATCHES_PER_SLUG_MAX {
        return Err(WatchRefusal::TooManyForSlug {
            slug: slug.to_owned(),
        });
    }
    if entries(state).len() + more > WATCHES_MAX {
        return Err(WatchRefusal::TooMany);
    }
    Ok(())
}

/// Whether `id` names a watch that still owes its wake.
pub(crate) fn wake_pending(state: &WtState, id: &str) -> bool {
    entries(state)
        .iter()
        .filter(|entry| text(entry, "id") == Some(id))
        // One this build cannot read is still someone's pending watch.
        .any(|entry| read(entry).is_none_or(|watch| watch.then.wake.is_some()))
}

/// Add a watch to `state` after every check [`Store::add_watch`] makes; the
/// one place a watch is created. `seen` is the incarnation a menu showed,
/// when the watch comes from one. Nothing is written when it refuses.
pub(crate) fn insert_watch(
    state: &mut WtState,
    log: &EventLog<'_>,
    new: NewWatch,
    now_ms: i64,
    seen: Option<Option<&str>>,
    candidates: &[String],
) -> Result<Result<Watch, WatchRefusal>, StoreError> {
    insert_watch_marked(state, log, new, now_ms, seen, candidates, false)
}

/// [`insert_watch`] for a wake that stays owed once delivered whatever its
/// worktree has landed; see [`Watch::owed_on_delivery`].
pub(crate) fn insert_watch_marked(
    state: &mut WtState,
    log: &EventLog<'_>,
    mut new: NewWatch,
    now_ms: i64,
    seen: Option<Option<&str>>,
    candidates: &[String],
    owed_on_delivery: bool,
) -> Result<Result<Watch, WatchRefusal>, StoreError> {
    let refuse = |refusal| Ok(Err(refusal));
    if new.when.is_empty() {
        return refuse(WatchRefusal::NoConditions);
    }
    if new.then.is_empty() {
        return refuse(WatchRefusal::NoActions);
    }
    if let Some(incarnation) = seen
        && created_at(state, &new.slug) != incarnation
    {
        return refuse(WatchRefusal::OwnerChanged);
    }
    if new.then.unblock.is_some() && new.then.wake.is_none() {
        new.then.wake = entries(state)
            .iter()
            .filter(|entry| pending_gate(entry, &new.slug) == new.then.unblock.as_deref())
            .filter_map(read)
            .find_map(|replaced| replaced.then.wake);
    }
    let incarnation = created_at(state, &new.slug);
    let same = entries(state).iter().filter_map(read).find(|watch| {
        watch.slug == new.slug
            && watch.by == new.by
            && !watch.owner_gone
            && watch.owned_by(incarnation)
            && watch.then == new.then
            && watch
                .when
                .iter()
                .map(|cond| (&cond.cond, cond.delay))
                .eq(new.when.iter().map(|cond| (&cond.cond, cond.delay)))
    });
    if let Some(same) = same {
        return refuse(WatchRefusal::AlreadySet {
            watch: Box::new(same),
        });
    }
    let current = gate(state, &new.slug);
    if new.then.unblock.is_some() && new.then.unblock.as_deref() != current {
        return refuse(WatchRefusal::GateChanged {
            current: current.map(str::to_owned),
        });
    }
    let (slug, clears_gate) = (new.slug.clone(), new.then.unblock.is_some());
    let replaces = move |entry: &Value| clears_gate && pending_gate(entry, &slug).is_some();
    let staying = || entries(state).iter().filter(|entry| !replaces(entry));
    if staying()
        .filter(|entry| text(entry, "slug") == Some(new.slug.as_str()))
        .count()
        >= WATCHES_PER_SLUG_MAX
    {
        return refuse(WatchRefusal::TooManyForSlug {
            slug: new.slug.clone(),
        });
    }
    if staying().count() >= WATCHES_MAX {
        return refuse(WatchRefusal::TooMany);
    }
    let unused = |id: &&String| {
        !entries(state)
            .iter()
            .any(|entry| text(entry, "id") == Some(id.as_str()))
    };
    let Some(id) = candidates.iter().find(unused) else {
        return Err(StoreError::Io(std::io::Error::other(
            "could not choose an unused watch id",
        )));
    };
    let mut watch = Watch {
        id: id.clone(),
        incarnation: created_at(state, &new.slug).map(str::to_owned),
        slug: new.slug,
        by: new.by,
        created_at_ms: now_ms,
        utc_offset_minutes: new.utc_offset_minutes,
        when: new.when,
        then: new.then,
        met_at_ms: None,
        last_error: None,
        owner_gone: false,
        extra: Map::new(),
    };
    watch.set_before_release(new.before_release);
    watch.set_owed_on_delivery(owed_on_delivery);
    let replaced = remove_where(state, &replaces);
    entries_mut(state).push(serde_json::to_value(&watch)?);
    log.best_effort(|log| {
        crate::mutations::log_incarnation(log, state, &watch.slug)?;
        for replaced in replaced.iter().filter_map(read) {
            record(
                log,
                &replaced,
                WatchChange::Cancelled,
                Some(&watch.by),
                None,
            )?;
        }
        record(log, &watch, WatchChange::Set, Some(&watch.by), None)
    });
    Ok(Ok(watch))
}

/// A removal is being recorded. When its record says the branch landed, the
/// owner's own `merged` conditions are held for good, so they stay true once
/// the row that showed it is gone.
pub(crate) fn owner_removed(state: &mut WtState, record: &Map<String, Value>, now_ms: i64) {
    let Ok(record) = serde_json::from_value::<RemovedWorktree>(Value::Object(record.clone()))
    else {
        return;
    };
    if !crate::is_merged_removal(&record) {
        return;
    }
    let incarnation = created_at(state, &record.slug).map(str::to_owned);
    let removed_at = wt_core::parse_iso_millis(&record.removed_at);
    for entry in stored_mut(state) {
        let Some(mut watch) = read(entry).filter(|watch| {
            watch.slug == record.slug
                && watch.owned_by(incarnation.as_deref())
                && removed_at.is_none_or(|removed_at| removed_at >= watch.created_at_ms)
        }) else {
            continue;
        };
        if watch.latch_own_merged(now_ms)
            && let Ok(next) = serde_json::to_value(&watch)
        {
            *entry = next;
        }
    }
}

/// A worktree's status was written: its gate read `previous` and now reads
/// `gate`. A watch that was to clear another gate text has nothing left to
/// clear. Neither has any watch set before the gate changed, met or not:
/// the new gate may read the same as one it witnessed earlier (cleared by a
/// build that cancels no watches, then set again), and is not its to clear.
/// Each goes whole, with the wake that was to follow its gate. Returns the
/// watches cancelled.
pub(crate) fn gate_written(
    state: &mut WtState,
    slug: &str,
    previous: Option<&str>,
    gate: Option<&str>,
) -> Vec<Watch> {
    remove_where(state, |entry| {
        text(entry, "slug") == Some(slug)
            && entry["then"]["unblock"]
                .as_str()
                .is_some_and(|witness| Some(witness) != gate || previous != gate)
    })
    .iter()
    .filter_map(read)
    .collect()
}

/// Record watches a status write cancelled, by whoever wrote the status.
pub(crate) fn log_cancelled(
    log: &EventLog<'_>,
    cancelled: &[Watch],
    by: Option<&str>,
) -> Result<(), StoreError> {
    cancelled
        .iter()
        .try_for_each(|watch| record(log, watch, WatchChange::Cancelled, by, None))
}

fn entries(state: &WtState) -> &[Value] {
    state
        .get(KEY)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// The stored entries, without creating the key in a state that has none.
fn stored_mut(state: &mut WtState) -> impl Iterator<Item = &mut Value> {
    state
        .get_mut(KEY)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
}

fn entries_mut(state: &mut WtState) -> &mut Vec<Value> {
    if !state.get(KEY).is_some_and(Value::is_array) {
        state[KEY] = Value::Array(Vec::new());
    }
    state[KEY].as_array_mut().expect("array shape established")
}

fn remove_where(state: &mut WtState, remove: impl Fn(&Value) -> bool) -> Vec<Value> {
    let Some(entries) = state.get_mut(KEY).and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let (removed, kept): (Vec<Value>, Vec<Value>) =
        std::mem::take(entries).into_iter().partition(&remove);
    *entries = kept;
    removed
}

fn read(entry: &Value) -> Option<Watch> {
    serde_json::from_value(entry.clone()).ok()
}

fn text<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    entry.get(key)?.as_str()
}

/// The gate text an unmet watch on `slug` is to clear.
fn pending_gate<'a>(entry: &'a Value, slug: &str) -> Option<&'a str> {
    (text(entry, "slug") == Some(slug) && entry["metAtMs"].is_null())
        .then(|| entry["then"]["unblock"].as_str())
        .flatten()
}

fn slug_field<'a>(state: &'a WtState, slug: &str, field: &[&str]) -> Option<&'a str> {
    field
        .iter()
        .try_fold(state.get("slugs")?.get(slug)?, |value, key| value.get(key))?
        .as_str()
}

fn created_at<'a>(state: &'a WtState, slug: &str) -> Option<&'a str> {
    slug_field(state, slug, &["createdAt"])
}

fn gate<'a>(state: &'a WtState, slug: &str) -> Option<&'a str> {
    slug_field(state, slug, &["work", "blockedOn"])
}

fn record(
    log: &EventLog<'_>,
    watch: &Watch,
    change: WatchChange,
    by: Option<&str>,
    reason: Option<&str>,
) -> Result<(), StoreError> {
    record_event(log, watch, change, by, reason, false)
}

fn record_event(
    log: &EventLog<'_>,
    watch: &Watch,
    change: WatchChange,
    by: Option<&str>,
    reason: Option<&str>,
    unconfirmed: bool,
) -> Result<(), StoreError> {
    // The slug may name a new worktree by now; an outlived owner's watch is
    // not part of that one's history.
    if watch.owner_gone
        && log
            .lifecycle(&watch.slug)?
            .is_some_and(|latest| !latest.removed)
    {
        return Ok(());
    }
    log.append(
        &watch.slug,
        &WorktreeEventKind::Watch {
            id: Some(watch.id.clone()),
            change,
            // What it did is read on the day it did it: a wake set
            // yesterday for "09:00 tomorrow" woke the session at 09:00.
            what: if change == WatchChange::Held || change.is_action() {
                watch.summary_met()
            } else {
                watch.summary()
            },
            by: by
                .map(str::trim)
                .filter(|by| !by.is_empty() && *by != "human")
                .map(str::to_owned),
            reason: reason.map(str::to_owned),
            then: if change == WatchChange::Set {
                watch
                    .then
                    .remaining()
                    .map(|action| action.as_str().to_owned())
                    .collect()
            } else {
                Vec::new()
            },
            unconfirmed,
        },
    )
}

/// Random ids to choose an unused one from. An id is typed by people and
/// names the watch's fires in the automation ledger after the watch is gone,
/// so it is short but not reused in practice.
pub(crate) fn candidate_ids() -> Result<Vec<String>, StoreError> {
    let mut bytes = [0u8; ID_LENGTH * 8];
    getrandom::fill(&mut bytes).map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
    Ok(bytes
        .chunks(ID_LENGTH)
        .map(|chunk| {
            chunk
                .iter()
                .map(|byte| char::from(ID_ALPHABET[usize::from(byte & 31)]))
                .collect()
        })
        .collect())
}
