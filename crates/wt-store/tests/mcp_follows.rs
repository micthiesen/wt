//! Follows of an `mcp.event` rule: one per owner and thing followed, kept
//! until ended, and gone with the worktree that held them.
use std::collections::BTreeMap;

use serde_json::json;
use wt_core::follow::{Follow, MANAGER_OWNER, stored_follows};
use wt_store::{RepositoryIdentity, Store};

fn follow(thread: &str, owner: &str, at: i64) -> Follow {
    Follow {
        key: format!("{{\"parentMessageId\":\"{thread}\"}}"),
        owner: owner.into(),
        url: format!("https://app.example.com/chats?channel=c&thread={thread}"),
        require: BTreeMap::from([("parentMessageId".to_owned(), thread.to_owned())]),
        arguments: BTreeMap::from([("channel_ids".to_owned(), vec!["c".to_owned()])]),
        created_at_ms: at,
        active_at_ms: at,
        label: None,
        note: None,
    }
}

#[test]
fn follows_are_kept_per_owner_refreshed_touched_and_ended() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(
        temp.path().join("wt.sqlite"),
        RepositoryIdentity::new("repo", "/repo"),
    )
    .unwrap();
    assert!(
        store
            .add_mcp_follow("threads", &follow("t1", "one", 10))
            .unwrap()
    );
    assert!(
        store
            .add_mcp_follow("threads", &follow("t1", MANAGER_OWNER, 20))
            .unwrap()
    );
    assert!(
        store
            .add_mcp_follow("threads", &follow("t2", "one", 30))
            .unwrap()
    );
    // Given the same link again: the same follow, active as of now.
    let mut again = follow("t1", "one", 40);
    again.url.push_str("&message=m2");
    assert!(!store.add_mcp_follow("threads", &again).unwrap());
    let read = |store: &mut Store| stored_follows(&store.read_wt_state().unwrap(), "threads");
    let follows = read(&mut store);
    assert_eq!(follows.len(), 3);
    assert_eq!(
        (
            follows[0].created_at_ms,
            follows[0].active_at_ms,
            follows[0].url.as_str()
        ),
        (10, 40, again.url.as_str())
    );

    // An event about t1 names it for both owners; t2 is untouched.
    let touched = BTreeMap::from([(follows[0].key.clone(), Some("QA".to_owned()))]);
    store.touch_mcp_follows("threads", &touched, 50).unwrap();
    let follows = read(&mut store);
    assert_eq!(follows[0].label.as_deref(), Some("QA"));
    assert_eq!(follows[1].active_at_ms, 50);
    assert_eq!(
        (follows[2].active_at_ms, follows[2].label.clone()),
        (30, None)
    );

    let ended = store
        .remove_mcp_follows("threads", |follow| follow.quiet_since(60, 30))
        .unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].require["parentMessageId"], "t2");
    assert!(
        store
            .remove_mcp_follows("threads", |_| false)
            .unwrap()
            .is_empty()
    );

    // What was waiting for a follow that ended is dropped; a copy for one
    // still followed, and an event no follow made, stay.
    let copy = |id: &str, owner: &str, thread: &str| {
        json!({"eventId": format!("{id}@{owner}"), "name": "chat.activity", "data": {},
            "follower": owner, "followed": follow(thread, owner, 0).key})
    };
    store
        .record_mcp_poll(
            "threads",
            "sub",
            Some("c1"),
            &[
                copy("e1", "one", "t1"),
                copy("e2", "one", "t2"),
                copy("e3", MANAGER_OWNER, "t1"),
                json!({"eventId": "e4", "name": "chat.activity", "data": {}}),
            ],
            &BTreeMap::new(),
            "2026-01-01",
            60,
        )
        .unwrap();
    let pending = |store: &mut Store| {
        store.read_wt_state().unwrap()["mcpEvents"]["threads"]["pending"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["eventId"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let follows = read(&mut store);
    store
        .drop_unfollowed_mcp_events("threads", &follows)
        .unwrap();
    assert_eq!(pending(&mut store), ["e1@one", "e3@_fleet", "e4"]);

    // A slug's state going takes its follows and what waited for them;
    // the manager's stay.
    store
        .restore_slug_state("one", json!({"title": "x"}))
        .unwrap();
    store.clear_slug_state("one").unwrap();
    let follows = read(&mut store);
    assert_eq!(follows.len(), 1);
    assert!(follows[0].for_manager());
    assert_eq!(pending(&mut store), ["e3@_fleet", "e4"]);
    store.remove_mcp_follows("threads", |_| true).unwrap();
    assert!(
        store.read_wt_state().unwrap()["mcpFollows"]
            .get("threads")
            .is_none()
    );
}

#[test]
fn a_note_outlives_a_rewrite_by_a_build_that_does_not_know_it_and_goes_with_its_follow() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(
        temp.path().join("wt.sqlite"),
        RepositoryIdentity::new("repo", "/repo"),
    )
    .unwrap();
    let mut noted = follow("t1", "one", 100);
    noted.note = Some("cover QA".into());
    assert!(store.add_mcp_follow("threads", &noted).unwrap());
    let read = |store: &mut Store| stored_follows(&store.read_wt_state().unwrap(), "threads");
    assert_eq!(read(&mut store)[0].note.as_deref(), Some("cover QA"));
    // The follows themselves carry no note, so a build that rewrites them
    // through its own `Follow` cannot drop it.
    let state = store.read_wt_state().unwrap();
    assert!(state["mcpFollows"]["threads"][0].get("note").is_none());
    // Following again without a note keeps it; with one, replaces it.
    assert!(
        !store
            .add_mcp_follow("threads", &follow("t1", "one", 200))
            .unwrap()
    );
    assert_eq!(read(&mut store)[0].note.as_deref(), Some("cover QA"));
    noted.note = Some("until Friday".into());
    store.add_mcp_follow("threads", &noted).unwrap();
    assert_eq!(read(&mut store)[0].note.as_deref(), Some("until Friday"));
    // It ends with the follow, and a later follow of the same thing starts
    // without it.
    store.remove_mcp_follows("threads", |_| true).unwrap();
    assert!(
        store.read_wt_state().unwrap()["mcpFollowNotes"]
            .get("threads")
            .is_none()
    );
    store
        .add_mcp_follow("threads", &follow("t1", "one", 300))
        .unwrap();
    assert_eq!(read(&mut store)[0].note, None);
}
