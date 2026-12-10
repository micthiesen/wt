//! Counts of events an `mcp.event` rule's filter dropped: kept per day and
//! field beside the cursor, and bounded however busy the channel.
use std::collections::BTreeMap;

use serde_json::json;
use wt_store::{RepositoryIdentity, Store};

#[test]
fn filtered_counts_add_up_per_day_and_keep_seven_days() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(
        temp.path().join("wt.sqlite"),
        RepositoryIdentity::new("repo", "/repo"),
    )
    .unwrap();
    let dropped = BTreeMap::from([("exclude senderId".to_owned(), 2)]);
    for day in 1..=9 {
        let day = format!("2026-12-{day:02}");
        store
            .record_mcp_poll("qa", "s", Some(&day), &[], &dropped, &day, 0)
            .unwrap();
    }
    store
        .record_mcp_poll("qa", "s", Some("c"), &[], &dropped, "2026-12-09", 0)
        .unwrap();
    let state = store.read_wt_state().unwrap();
    let days = state["mcpEvents"]["qa"]["filtered"].as_object().unwrap();
    assert_eq!(
        days.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "2026-12-03",
            "2026-12-04",
            "2026-12-05",
            "2026-12-06",
            "2026-12-07",
            "2026-12-08",
            "2026-12-09"
        ]
    );
    assert_eq!(days["2026-12-09"], json!({"exclude senderId": 4}));
    assert_eq!(state["mcpEvents"]["qa"]["cursor"], json!("c"));
    assert_eq!(state["mcpEvents"]["qa"]["pending"], json!([]));
}
