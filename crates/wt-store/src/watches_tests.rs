use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use tempfile::{TempDir, tempdir};
use wt_core::{
    OwedChange, WatchChange, WorktreeEventKind,
    watch::{
        Condition, LocalClock, PrFacts, PrLife, WATCHES_MAX, WATCHES_PER_SLUG_MAX, Watch,
        WatchAction, WatchActions, WatchFacts, evaluate, parse,
    },
};

use crate::{
    MoveRefusal, NewWatch, RepositoryIdentity, Store, UnblockDelivery, WatchRefusal, WatchSelector,
    WorkStatusRecord,
};

/// 2026-11-24 12:00:00 UTC.
const NOON: i64 = 1_795_521_600_000;
const CREATED: &str = "2026-11-01T00:00:00Z";

fn store() -> (TempDir, Store) {
    let temp = tempdir().unwrap();
    let mut store = Store::open(
        temp.path().join("wt.sqlite"),
        RepositoryIdentity::new("repo", "/repo"),
    )
    .unwrap();
    store.record_slug_created("one", CREATED).unwrap();
    (temp, store)
}

fn then(set: impl FnOnce(&mut WatchActions)) -> WatchActions {
    let mut then = WatchActions::default();
    set(&mut then);
    then
}

fn wake() -> WatchActions {
    then(|then| then.wake = Some("test it".into()))
}

fn new(slug: &str, conditions: &[&str], then: WatchActions) -> NewWatch {
    let clock = LocalClock {
        now_ms: NOON,
        utc_offset_minutes: 0,
    };
    NewWatch {
        slug: slug.into(),
        by: slug.into(),
        utc_offset_minutes: 0,
        when: conditions
            .iter()
            .map(|arg| parse(arg, clock).unwrap())
            .collect(),
        then,
        before_release: false,
    }
}

fn add(store: &mut Store, slug: &str, conditions: &[&str], then: WatchActions) -> Watch {
    store
        .add_watch(new(slug, conditions, then), NOON)
        .unwrap()
        .unwrap()
}

fn status(blocked_on: Option<&str>) -> WorkStatusRecord {
    WorkStatusRecord {
        state: "ready".into(),
        at: "2026-11-24T12:00:00Z".into(),
        note: None,
        risk: None,
        sha: None,
        by: None,
        blocked_on: blocked_on.map(str::to_owned),
        verify_after_merge: None,
        verify_in: None,
        extra: Map::new(),
    }
}

fn watch_events(store: &Store, slug: &str) -> Vec<(WatchChange, String, Option<String>)> {
    store
        .read_worktree_events(slug, 500)
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.event {
            WorktreeEventKind::Watch {
                change,
                what,
                reason,
                by: _,
                then: _,
                id: _,
                unconfirmed: _,
            } => Some((change, what, reason)),
            _ => None,
        })
        .collect()
}

fn changes(store: &Store, slug: &str) -> Vec<WatchChange> {
    watch_events(store, slug)
        .into_iter()
        .map(|(change, ..)| change)
        .collect()
}

fn raw(store: &Store) -> Value {
    serde_json::from_str(&store.read_repository_state_json().unwrap().unwrap()).unwrap()
}

fn live(slugs: &[(&str, &str)]) -> BTreeMap<String, Option<String>> {
    slugs
        .iter()
        .map(|(slug, created)| ((*slug).to_owned(), Some((*created).to_owned())))
        .collect()
}

fn pr_merged(number: u64) -> WatchFacts {
    WatchFacts {
        prs: [(
            number,
            PrFacts {
                life: Some(PrLife::Merged),
                ..PrFacts::default()
            },
        )]
        .into(),
        ..WatchFacts::default()
    }
}

#[test]
fn a_watch_is_stored_with_an_id_and_its_owners_incarnation() {
    let (_temp, mut store) = store();
    let watch = add(
        &mut store,
        "one",
        &["#3806:production", "release:staging+1h"],
        wake(),
    );
    assert_eq!(watch.id.len(), 6);
    assert!(
        watch
            .id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    );
    assert_eq!(watch.incarnation.as_deref(), Some(CREATED));
    assert_eq!((watch.created_at_ms, watch.met_at_ms), (NOON, None));
    assert_eq!(
        store.list_watches(None).unwrap(),
        std::slice::from_ref(&watch)
    );
    assert_eq!(
        store.list_watches(Some("one")).unwrap(),
        std::slice::from_ref(&watch)
    );
    assert_eq!(store.list_watches(Some("two")).unwrap(), []);
    assert_eq!(
        raw(&store)["watches"][0]["when"],
        json!([{"cond": "#3806:production"}, {"cond": "release:staging", "delayMs": 3_600_000}])
    );
    assert_eq!(
        watch_events(&store, "one"),
        [(
            WatchChange::Set,
            "#3806 in production and 1h after next staging release".to_owned(),
            None
        )]
    );
    // A worktree with no recorded creation still gets a watch.
    let unrecorded = add(&mut store, "old", &["merged"], wake());
    assert_eq!(unrecorded.incarnation, None);
    assert_ne!(unrecorded.id, watch.id);
}

#[test]
fn a_watch_with_nothing_to_wait_for_or_to_do_is_refused() {
    let (_temp, mut store) = store();
    assert_eq!(
        store.add_watch(new("one", &[], wake()), NOON).unwrap(),
        Err(WatchRefusal::NoConditions)
    );
    assert_eq!(
        store
            .add_watch(new("one", &["merged"], WatchActions::default()), NOON)
            .unwrap(),
        Err(WatchRefusal::NoActions)
    );
    assert!(raw(&store)["watches"].is_null());
}

#[test]
fn watches_are_capped_per_worktree_and_per_repository() {
    let (_temp, mut store) = store();
    // Each wakes for something else: the same watch twice is one.
    let telling = |index: usize| then(|then| then.wake = Some(format!("news {index}")));
    for index in 0..WATCHES_PER_SLUG_MAX {
        add(&mut store, "one", &["merged"], telling(index));
    }
    let refusal = store
        .add_watch(new("one", &["merged"], wake()), NOON)
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal, WatchRefusal::TooManyForSlug { slug: "one".into() });
    assert!(refusal.to_string().contains("one already has 20 watches"));
    for slug in 1..WATCHES_MAX / WATCHES_PER_SLUG_MAX {
        for index in 0..WATCHES_PER_SLUG_MAX {
            add(
                &mut store,
                &format!("slug-{slug}"),
                &["merged"],
                telling(index),
            );
        }
    }
    assert_eq!(
        store
            .add_watch(new("fresh", &["merged"], wake()), NOON)
            .unwrap(),
        Err(WatchRefusal::TooMany)
    );
    let watches = store.list_watches(None).unwrap();
    assert_eq!(watches.len(), WATCHES_MAX);
    let ids: std::collections::BTreeSet<_> = watches.iter().map(|watch| &watch.id).collect();
    assert_eq!(ids.len(), WATCHES_MAX);
    // Cancelling makes room.
    let first = [watches[0].id.clone()];
    assert_eq!(
        store
            .cancel_watches(WatchSelector::Ids(&first), None)
            .unwrap()
            .len(),
        1
    );
    add(&mut store, "fresh", &["merged"], wake());
}

#[test]
fn keys_and_entries_from_a_newer_build_survive_every_write() {
    let (_temp, mut store) = store();
    let unreadable = json!({"id": "zzzzzz", "slug": "one", "shape": "of the future"});
    store
        .write_repository_state_json(
            &json!({
                "version": 99,
                "slugs": {"one": {"createdAt": CREATED}},
                "watches": [
                    {
                        "id": "aaaaaa", "slug": "one", "incarnation": CREATED, "by": "one",
                        "createdAtMs": NOON, "utcOffsetMinutes": 0, "futureTop": {"x": 1},
                        "when": [{"cond": "#7", "futureCond": 2}, {"cond": "moon:full"}],
                        "then": {"wake": "go", "futureAction": true}
                    },
                    unreadable
                ]
            })
            .to_string(),
        )
        .unwrap();
    let watch = store.list_watches(None).unwrap().remove(0);
    assert_eq!(store.list_watches(None).unwrap().len(), 1);
    assert_eq!(watch.when[1].cond, Condition::Unknown("moon:full".into()));

    let stamps = evaluate(&watch, &pr_merged(7), NOON).stamps.unwrap();
    assert!(store.apply_evaluation(&[stamps]).unwrap());
    add(&mut store, "one", &["merged"], wake());
    store.set_branch_tip("trunk", "new-sha").unwrap();

    let state = raw(&store);
    assert_eq!(state["version"], 99);
    assert_eq!(state["watches"].as_array().unwrap().len(), 3);
    let kept = &state["watches"][0];
    assert_eq!(kept["futureTop"]["x"], 1);
    assert_eq!(
        kept["when"][0],
        json!({"cond": "#7:merged", "futureCond": 2, "firstHeldAtMs": NOON})
    );
    assert_eq!(kept["when"][1], json!({"cond": "moon:full"}));
    assert_eq!(kept["then"], json!({"wake": "go", "futureAction": true}));
    assert_eq!(state["watches"][1], unreadable);

    // Only an explicit cancel of its id removes what this build cannot read.
    assert!(!store.complete_action("zzzzzz", WatchAction::Wake).unwrap());
    store.drop_orphans(&BTreeMap::new()).unwrap();
    assert_eq!(raw(&store)["watches"], json!([unreadable]));
    let ids = ["zzzzzz".to_owned()];
    assert_eq!(
        store
            .cancel_watches(WatchSelector::Ids(&ids), None)
            .unwrap(),
        []
    );
    assert_eq!(raw(&store)["watches"], json!([]));
}

/// Watches lost their `notify` action. A state written before that keeps
/// each watch's other actions; one that only notified is cancelled.
#[test]
fn a_watch_that_only_notified_is_cancelled_on_first_read() {
    let (_temp, mut store) = store();
    let watch = |id: &str, then: Value| {
        json!({
            "id": id, "slug": "one", "incarnation": CREATED, "by": "human",
            "createdAtMs": NOON, "utcOffsetMinutes": 0,
            "when": [{"cond": "merged"}], "then": then
        })
    };
    store
        .write_repository_state_json(
            &json!({
                "version": 18,
                "slugs": {"one": {"createdAt": CREATED}},
                "watches": [
                    watch("tell22", json!({"notify": ""})),
                    watch("both22", json!({"notify": "it merged", "wake": "go"})),
                    watch("wake22", json!({"wake": "go"})),
                ]
            })
            .to_string(),
        )
        .unwrap();
    let watches = store.list_watches(None).unwrap();
    assert_eq!(
        watches
            .iter()
            .map(|watch| (
                watch.id.as_str(),
                watch.then.remaining().collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>(),
        [
            ("both22", vec![WatchAction::Wake]),
            ("wake22", vec![WatchAction::Wake])
        ]
    );
    let state = raw(&store);
    assert_eq!(state["version"], crate::CURRENT_WT_STATE_VERSION);
    assert_eq!(state["watches"][0]["then"], json!({"wake": "go"}));
    // The engine's next pass keeps the rest: their owner is live.
    assert_eq!(store.drop_orphans(&live(&[("one", CREATED)])).unwrap(), []);
    assert_eq!(store.list_watches(None).unwrap().len(), 2);
}

#[test]
fn a_build_that_predates_watches_does_not_lose_them() {
    let (_temp, mut store) = store();
    add(&mut store, "one", &["#7:production+1h"], wake());
    let before = raw(&store)["watches"].clone();
    // Writes that know nothing of watches, and a whole-state read and write
    // back as an older build's file-based path did.
    store.set_branch_tip("trunk", "sha").unwrap();
    store.set_slug_dev_port("one", Some(4500)).unwrap();
    store.reap_wt_state(&["one".to_owned()].into()).unwrap();
    store.reap_wt_state(&Default::default()).unwrap();
    let state = store.read_wt_state().unwrap();
    assert_eq!(state["watches"], before);
    store
        .write_repository_state_json(&state.to_string())
        .unwrap();
    store.set_branch_tip("trunk", "other").unwrap();
    assert_eq!(raw(&store)["watches"], before);
    assert_eq!(store.list_watches(None).unwrap().len(), 1);
}

#[test]
fn storing_an_evaluation_twice_writes_once() {
    let (_temp, mut store) = store();
    let watch = add(&mut store, "one", &["#7"], wake());
    assert!(!store.apply_evaluation(&[]).unwrap());
    let stamps = evaluate(&watch, &pr_merged(7), NOON + 5).stamps.unwrap();
    assert!(
        store
            .apply_evaluation(std::slice::from_ref(&stamps))
            .unwrap()
    );
    let stored = store.list_watches(None).unwrap().remove(0);
    assert_eq!(stored.met_at_ms, Some(NOON + 5));
    assert_eq!(stored.when[0].first_held_at_ms, Some(NOON + 5));
    assert!(
        !store
            .apply_evaluation(std::slice::from_ref(&stamps))
            .unwrap()
    );
    // A met watch is never met again, at another time or by a stale pass.
    let later = evaluate(&watch, &pr_merged(7), NOON + 9).stamps.unwrap();
    store.apply_evaluation(&[later]).unwrap();
    assert_eq!(
        store.list_watches(None).unwrap()[0].met_at_ms,
        Some(NOON + 5)
    );
    assert_eq!(evaluate(&stored, &pr_merged(7), NOON + 9).stamps, None);
    assert_eq!(
        changes(&store, "one"),
        [WatchChange::Set, WatchChange::Held]
    );

    // Stamps for a watch that is gone write nothing.
    store
        .cancel_watches(WatchSelector::Ids(&[watch.id]), None)
        .unwrap();
    assert!(!store.apply_evaluation(&[stamps]).unwrap());
}

#[test]
fn a_probe_error_is_written_when_it_changes_and_not_again() {
    let (_temp, mut store) = store();
    let watch = add(&mut store, "one", &["check:secret=FOO"], wake());
    let key = wt_core::watch::CheckKey {
        slug: "one".into(),
        id: "secret".into(),
        arg: Some("FOO".into()),
    };
    let failing = WatchFacts {
        checks: [(key, Err("exit 2".to_owned()))].into(),
        ..WatchFacts::default()
    };
    let stamps = evaluate(&watch, &failing, NOON).stamps.unwrap();
    assert!(store.apply_evaluation(&[stamps]).unwrap());
    let stored = store.list_watches(None).unwrap().remove(0);
    assert_eq!(stored.last_error.as_deref(), Some("exit 2"));
    assert_eq!(evaluate(&stored, &failing, NOON + 60_000).stamps, None);
}

#[test]
fn a_finished_action_is_no_longer_owed_and_the_last_one_ends_the_watch() {
    let (_temp, mut store) = store();
    store
        .set_slug_work_status("one", Some(&status(Some("after #7"))))
        .unwrap();
    let watch = add(
        &mut store,
        "one",
        &["#7"],
        then(|then| {
            then.unblock = Some("after #7".into());
            then.wake = Some("test it".into());
        }),
    );
    assert!(!store.complete_action("nosuch", WatchAction::Wake).unwrap());
    assert!(
        store
            .complete_action(&watch.id, WatchAction::Unblock)
            .unwrap()
    );
    assert!(
        !store
            .complete_action(&watch.id, WatchAction::Unblock)
            .unwrap()
    );
    let left = store.list_watches(None).unwrap().remove(0);
    assert_eq!(
        left.then.remaining().collect::<Vec<_>>(),
        [WatchAction::Wake]
    );
    assert!(store.complete_action(&watch.id, WatchAction::Wake).unwrap());
    assert_eq!(store.list_watches(None).unwrap(), []);
    assert!(!store.complete_action(&watch.id, WatchAction::Wake).unwrap());
    assert_eq!(
        changes(&store, "one"),
        [
            WatchChange::Set,
            WatchChange::ClearedGate,
            WatchChange::Woken
        ]
    );
}

#[test]
fn an_unconfirmed_wake_ends_the_watch_and_its_history_says_so() {
    let (_temp, mut store) = store();
    let watch = add(&mut store, "one", &["merged"], wake());
    let deliver = |store: &mut Store| {
        store
            .complete_wake(&watch.id, wt_core::OwnerLanding::NotLanded, true, NOON)
            .unwrap()
    };
    assert_eq!(deliver(&mut store), crate::WakeCompletion::Closed);
    assert_eq!(store.list_watches(None).unwrap(), []);
    assert_eq!(deliver(&mut store), crate::WakeCompletion::NotOwed);
    let woken: Vec<bool> = store
        .read_worktree_events("one", 500)
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.event {
            WorktreeEventKind::Watch {
                change: WatchChange::Woken,
                unconfirmed,
                ..
            } => Some(unconfirmed),
            _ => None,
        })
        .collect();
    assert_eq!(woken, [true]);
}

#[test]
fn a_gate_watch_lives_and_dies_with_the_gate_text_it_witnessed() {
    let (_temp, mut store) = store();
    let gate = |text: &str| {
        then(|then| {
            then.unblock = Some(text.into());
            then.wake = Some("go on".into());
        })
    };
    // No gate, or another gate: nothing to clear.
    assert_eq!(
        store
            .add_watch(new("one", &["#7"], gate("after #7")), NOON)
            .unwrap(),
        Err(WatchRefusal::GateChanged { current: None })
    );
    store
        .set_slug_work_status("one", Some(&status(Some("after #7"))))
        .unwrap();
    assert_eq!(
        store
            .add_watch(new("one", &["#7"], gate("after #8")), NOON)
            .unwrap(),
        Err(WatchRefusal::GateChanged {
            current: Some("after #7".into())
        })
    );
    let reminder = add(&mut store, "one", &["#7"], wake());
    let first = add(&mut store, "one", &["#7"], gate("after #7"));
    // The gate has one watch: setting it again replaces the pending one.
    let second = add(&mut store, "one", &["#7:production"], gate("after #7"));
    let ids = |store: &mut Store| {
        store
            .list_watches(Some("one"))
            .unwrap()
            .into_iter()
            .map(|watch| watch.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&mut store), [reminder.id.clone(), second.id.clone()]);
    assert_ne!(first.id, second.id);

    // Re-asserting the same gate keeps its watch.
    let mut same = status(Some("after #7"));
    same.note = Some("still waiting".into());
    store.set_slug_work_status("one", Some(&same)).unwrap();
    assert_eq!(ids(&mut store).len(), 2);

    // A different gate cancels it; other watches are not the gate's.
    store
        .set_slug_work_status("one", Some(&status(Some("after #9"))))
        .unwrap();
    assert_eq!(ids(&mut store), std::slice::from_ref(&reminder.id));

    // Clearing the gate cancels it.
    let third = add(&mut store, "one", &["#9"], gate("after #9"));
    store
        .update_slug_work_status("one", |_| Ok::<_, ()>(Some(status(None))))
        .unwrap()
        .unwrap();
    assert_eq!(ids(&mut store), std::slice::from_ref(&reminder.id));

    // Clearing the status cancels it.
    store
        .set_slug_work_status("one", Some(&status(Some("after #9"))))
        .unwrap();
    add(&mut store, "one", &["#9"], gate("after #9"));
    assert!(store.clear_slug_work_status("one", None).unwrap());
    assert_eq!(ids(&mut store), std::slice::from_ref(&reminder.id));

    // So does a met watch not yet delivered, wake included: left behind,
    // it would clear a later gate that reads the same.
    let met_gate = |store: &mut Store| {
        store
            .set_slug_work_status("one", Some(&status(Some("after #9"))))
            .unwrap();
        let met = add(store, "one", &["#9"], gate("after #9"));
        let stamps = evaluate(&met, &pr_merged(9), NOON).stamps.unwrap();
        store.apply_evaluation(&[stamps]).unwrap();
        met
    };
    met_gate(&mut store);
    store
        .set_slug_work_status("one", Some(&status(None)))
        .unwrap();
    assert_eq!(ids(&mut store), std::slice::from_ref(&reminder.id));
    assert_eq!(changes(&store, "one").last(), Some(&WatchChange::Cancelled));

    // A build that cancels no watches cleared the gate, and it is set again
    // with the same words: the met watch witnessed the earlier gate.
    let met = met_gate(&mut store);
    let mut state = store.read_wt_state().unwrap();
    state["slugs"]["one"]["work"]
        .as_object_mut()
        .unwrap()
        .remove("blockedOn");
    store
        .write_repository_state_json(&state.to_string())
        .unwrap();
    assert_eq!(ids(&mut store), [reminder.id.clone(), met.id.clone()]);
    let mut again = status(Some("after #9"));
    again.note = Some("set again".into());
    let write = store
        .update_slug_work_status("one", |_| Ok::<_, ()>(Some(again)))
        .unwrap()
        .unwrap();
    assert_eq!(
        write
            .cancelled_watches
            .iter()
            .map(|watch| (watch.id.as_str(), watch.then.wake.as_deref()))
            .collect::<Vec<_>>(),
        [(met.id.as_str(), Some("go on"))]
    );
    assert_eq!(ids(&mut store), std::slice::from_ref(&reminder.id));
    let _ = third;
}

#[test]
fn watches_are_cancelled_by_id_or_by_who_set_them() {
    let (_temp, mut store) = store();
    let mine = add(&mut store, "one", &["merged"], wake());
    let mut human = new("one", &["green"], wake());
    human.by = "human".into();
    let human = store.add_watch(human, NOON).unwrap().unwrap();
    let other = add(&mut store, "two", &["merged"], wake());
    assert_eq!(
        store
            .cancel_watches(
                WatchSelector::SetBy {
                    slug: "one",
                    by: "one"
                },
                Some("one")
            )
            .unwrap(),
        [mine]
    );
    let ids = [human.id.clone(), other.id.clone(), "nosuch".to_owned()];
    assert_eq!(
        store
            .cancel_watches(WatchSelector::Ids(&ids), None)
            .unwrap(),
        [human, other]
    );
    assert_eq!(
        store
            .cancel_watches(WatchSelector::Ids(&ids), None)
            .unwrap(),
        []
    );
    assert_eq!(
        changes(&store, "one"),
        [
            WatchChange::Set,
            WatchChange::Set,
            WatchChange::Cancelled,
            WatchChange::Cancelled
        ]
    );
}

#[test]
fn a_watch_does_not_pass_to_the_next_worktree_with_its_slug() {
    let (_temp, mut store) = store();
    let old = add(&mut store, "one", &["merged"], wake());
    let unrecorded = add(&mut store, "old", &["merged"], wake());
    // The same incarnation, and a worktree whose creation is still not
    // recorded, keep their watches.
    let mut same = live(&[("one", CREATED)]);
    same.insert("old".to_owned(), None);
    assert_eq!(store.drop_orphans(&same).unwrap(), []);
    assert_eq!(store.list_watches(None).unwrap().len(), 2);

    // A worktree created later has a recorded creation: it is not the
    // unrecorded one, whatever the slug.
    let reborn = live(&[
        ("one", "2026-11-24T13:00:00Z"),
        ("old", "2026-11-24T13:00:00Z"),
    ]);
    let dropped = store.drop_orphans(&reborn).unwrap();
    assert_eq!(dropped, [old, unrecorded]);
    assert_eq!(store.list_watches(None).unwrap(), []);
    // The new worktree's history does not report the old one's watch.
    assert_eq!(changes(&store, "one"), [WatchChange::Set]);
    assert_eq!(changes(&store, "old"), [WatchChange::Set]);
    assert_eq!(store.drop_orphans(&reborn).unwrap(), []);
}

#[test]
fn clearing_the_gate_is_one_write_and_a_changed_gate_takes_the_watch_with_it() {
    let (_temp, mut store) = store();
    let mut gated = status(Some("after #7"));
    gated.extra.insert(
        crate::GATE_ORIGIN.into(),
        serde_json::json!({"state": "ready", "gate": "after #7"}),
    );
    store.set_slug_work_status("one", Some(&gated)).unwrap();
    assert!(
        store.read_wt_state().unwrap()["slugs"]["one"]["work"]
            .get(crate::GATE_ORIGIN)
            .is_some()
    );
    let both = || {
        then(|then| {
            then.unblock = Some("after #7".into());
            then.wake = Some("test it".into());
        })
    };
    let gate = |store: &mut Store| {
        store.read_wt_state().unwrap()["slugs"]["one"]["work"]["blockedOn"]
            .as_str()
            .map(str::to_owned)
    };
    let watch = add(&mut store, "one", &["#7"], both());
    assert_eq!(crate::cleared_gate(&watch), None);
    // The gate is cleared with the record that it was, and the watch keeps
    // its wake through its own write.
    assert_eq!(
        store.deliver_unblock(&watch.id).unwrap(),
        UnblockDelivery::Cleared
    );
    assert_eq!(gate(&mut store), None);
    // Where the gate was asserted goes with it: left behind, it would be
    // read as the origin of the next gate with the same text.
    assert!(
        store.read_wt_state().unwrap()["slugs"]["one"]["work"]
            .get(crate::GATE_ORIGIN)
            .is_none()
    );
    let left = store.list_watches(None).unwrap().remove(0);
    assert_eq!(crate::cleared_gate(&left), Some("after #7"));
    assert_eq!(
        left.then.remaining().collect::<Vec<_>>(),
        [WatchAction::Wake]
    );
    // A second delivery (a retried fire, or the pass that finds the fire
    // in the ledger) owes nothing, even with the same gate set again.
    store
        .set_slug_work_status("one", Some(&status(Some("after #7"))))
        .unwrap();
    assert_eq!(
        store.deliver_unblock(&watch.id).unwrap(),
        UnblockDelivery::NotOwed
    );
    assert_eq!(gate(&mut store).as_deref(), Some("after #7"));
    assert_eq!(
        store.deliver_unblock("nosuch").unwrap(),
        UnblockDelivery::NotOwed
    );
    store.complete_action(&watch.id, WatchAction::Wake).unwrap();

    // A build that cancels no watches rewrote the gate: it stays, and the
    // watch goes whole, because the gate its wake was to follow is gone.
    let watch = add(&mut store, "one", &["#7"], both());
    let mut state = store.read_wt_state().unwrap();
    state["slugs"]["one"]["work"]["blockedOn"] = "after #7 and #8".into();
    store
        .write_repository_state_json(&state.to_string())
        .unwrap();
    assert_eq!(
        store.deliver_unblock(&watch.id).unwrap(),
        UnblockDelivery::GateChanged
    );
    assert_eq!(gate(&mut store).as_deref(), Some("after #7 and #8"));
    assert_eq!(store.list_watches(None).unwrap(), []);
    assert_eq!(
        watch_events(&store, "one").last().unwrap(),
        &(
            WatchChange::Dropped,
            watch.summary(),
            Some("the gate it was to clear was cleared or changed".to_owned())
        )
    );
}

#[test]
fn setting_the_same_watch_again_returns_the_one_already_set() {
    let (_temp, mut store) = store();
    let first = add(&mut store, "one", &["#7", "17:00"], wake());
    assert_eq!(
        store
            .add_watch(new("one", &["pr:7:merged", "17:00"], wake()), NOON + 5)
            .unwrap(),
        Err(WatchRefusal::AlreadySet {
            watch: Box::new(first)
        })
    );
    // Another prompt, another condition or another setter is another watch.
    add(
        &mut store,
        "one",
        &["#7", "17:00"],
        then(|then| then.wake = Some("something else".into())),
    );
    add(&mut store, "one", &["#7"], wake());
    let managers = NewWatch {
        by: "manager".into(),
        ..new("one", &["#7", "17:00"], wake())
    };
    store.add_watch(managers, NOON).unwrap().unwrap();
    assert_eq!(store.list_watches(None).unwrap().len(), 4);
}

#[test]
fn a_gate_watch_set_again_without_a_wake_keeps_the_one_it_had() {
    let (_temp, mut store) = store();
    store
        .set_slug_work_status("one", Some(&status(Some("after #7"))))
        .unwrap();
    let gate = |wake: Option<&str>| {
        then(|then| {
            then.unblock = Some("after #7".into());
            then.wake = wake.map(str::to_owned);
        })
    };
    add(&mut store, "one", &["#7"], gate(Some("verify it")));
    let again = add(&mut store, "one", &["#7:production"], gate(None));
    assert_eq!(again.then.wake.as_deref(), Some("verify it"));
    // A wake given now replaces it.
    let replaced = add(&mut store, "one", &["#7:production"], gate(Some("other")));
    assert_eq!(replaced.then.wake.as_deref(), Some("other"));
    assert_eq!(store.list_watches(None).unwrap(), [replaced]);
}

/// Two engines (the service and a board, or two boards) see the same gap
/// after a sleep, each from its own last pass: one claims the notice. A
/// later gap is a new one.
#[test]
fn one_engine_claims_the_missed_wake_notice_for_a_gap() {
    let (temp, mut first) = store();
    let mut second = Store::open(
        temp.path().join("wt.sqlite"),
        RepositoryIdentity::new("repo", "/repo"),
    )
    .unwrap();
    let woke = NOON + 8 * 3_600_000;
    assert!(first.claim_missed_wake_notice(NOON, woke).unwrap());
    assert!(
        !second
            .claim_missed_wake_notice(NOON + 400, woke + 700)
            .unwrap()
    );
    assert!(!first.claim_missed_wake_notice(NOON, woke + 1_000).unwrap());
    let later = woke + 3_600_000;
    assert!(
        second
            .claim_missed_wake_notice(woke + 60_000, later)
            .unwrap()
    );
    assert!(
        !first
            .claim_missed_wake_notice(woke + 59_000, later + 300)
            .unwrap()
    );
}

/// Moving a pending wake keeps its id, prompt, setter and other
/// conditions. The new time takes the old one's place, or joins the rest,
/// and the wake comes no sooner than it, even past an evaluation judged on
/// the old time.
#[test]
fn a_pending_wake_moves_to_a_time_and_keeps_the_rest() {
    let (_temp, mut store) = store();
    let clock = LocalClock {
        now_ms: NOON,
        utc_offset_minutes: 0,
    };
    let monday = || parse("2026-11-26T09:00", clock).unwrap();
    let monday_ms = NOON + 45 * 3_600_000;
    let timed = add(&mut store, "one", &["pr:7:merged", "13:00"], wake());
    let untimed = add(
        &mut store,
        "one",
        &["pr:8:merged"],
        then(|then| then.wake = Some("rebase".into())),
    );
    let judged = evaluate(&timed, &pr_merged(7), NOON + 3_600_000)
        .stamps
        .unwrap();
    assert!(judged.met_at_ms.is_some());

    for watch in [&timed, &untimed] {
        let moved = store
            .move_wake("one", &watch.id, monday(), "manager")
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(moved.id, watch.id);
        assert_eq!(moved.by, "one");
        assert_eq!(moved.then, watch.then);
        assert_eq!(moved.created_at_ms, watch.created_at_ms);
        assert_eq!(
            moved
                .when
                .iter()
                .map(|cond| cond.cond.clone())
                .collect::<Vec<_>>(),
            vec![
                watch.when[0].cond.clone(),
                Condition::At { at_ms: monday_ms }
            ]
        );
    }
    store.apply_evaluation(&[judged]).unwrap();
    let mut facts = pr_merged(7);
    facts.prs.extend(pr_merged(8).prs);
    for watch in store.list_watches(Some("one")).unwrap() {
        assert!(!watch.is_met());
        assert!(!evaluate(&watch, &facts, monday_ms - 60_000).met);
        assert!(evaluate(&watch, &facts, monday_ms).met);
    }
    let moves = store
        .read_worktree_events("one", 50)
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.event {
            WorktreeEventKind::Owed {
                id,
                change: OwedChange::Again,
                by,
                when,
                what,
                ..
            } => Some((id, by, when, what)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(moves.len(), 2, "{moves:?}");
    assert!(moves.iter().all(|(id, by, when, _)| {
        [&timed.id, &untimed.id].contains(&id.as_ref().unwrap())
            && by.as_deref() == Some("manager")
            && when
                .as_deref()
                .is_some_and(|when| when.contains("Nov 26 09:00AM"))
    }));

    // Only a wake still waiting moves.
    let fired = add(
        &mut store,
        "one",
        &["pr:9:merged"],
        then(|then| then.wake = Some("deploy".into())),
    );
    store
        .apply_evaluation(&[evaluate(&fired, &pr_merged(9), NOON).stamps.unwrap()])
        .unwrap();
    store
        .set_slug_work_status("one", Some(&status(Some("after #9"))))
        .unwrap();
    let gate = add(
        &mut store,
        "one",
        &["pr:9:production"],
        then(|then| {
            then.unblock = Some("after #9".into());
            then.wake = Some("go on".into());
        }),
    );
    for (id, refusal) in [
        (&fired.id, MoveRefusal::Met),
        (&gate.id, MoveRefusal::ClearsGate),
    ] {
        assert_eq!(
            store.move_wake("one", id, monday(), "manager").unwrap(),
            Some(Err(refusal))
        );
    }
    assert_eq!(
        store
            .move_wake("two", &timed.id, monday(), "manager")
            .unwrap(),
        None
    );
}
