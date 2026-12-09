//! The babysat marker: a worktree whose agent was handed the merge of its
//! branch (`wt babysit`) and drives it until it lands. It belongs to one
//! branch, so a worktree that moves to another branch (`wt next`) leaves it
//! behind, and it ends when that branch's pull request merges or closes, when
//! the branch lands, or when the work is dropped.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Store, StoreError, WtState,
    mutations::{has_slug, object_mut, slug_entry},
};

/// The key of the record in a worktree's slug entry.
pub(crate) const BABYSAT: &str = "babysat";

/// Who holds a branch's merge: its worktree's agent, since `at`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BabysatRecord {
    pub at: String,
    /// The branch handed over; the record says nothing about any other.
    pub branch: String,
    /// The branch's pull request when it was handed over, if it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
}

/// The worktree's babysat record, when it is for `branch`.
pub fn stored_babysat(state: &Value, slug: &str, branch: &str) -> Option<BabysatRecord> {
    let record = state.get("slugs")?.get(slug)?.get(BABYSAT)?;
    serde_json::from_value::<BabysatRecord>(record.clone())
        .ok()
        .filter(|record| record.branch == branch)
}

/// Remove the slug's record unless it is for `keep`. Returns whether one went.
pub(crate) fn drop_babysat(state: &mut WtState, slug: &str, keep: Option<&str>) -> bool {
    let Some(entry) = state
        .get_mut("slugs")
        .and_then(|slugs| slugs.get_mut(slug))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let kept = keep.is_some_and(|keep| {
        entry
            .get(BABYSAT)
            .and_then(|record| record.get("branch"))
            .and_then(Value::as_str)
            == Some(keep)
    });
    !kept && entry.remove(BABYSAT).is_some()
}

impl Store {
    /// Record that the worktree's agent holds the merge of `record.branch`.
    /// Asking again for the same branch keeps the first time, and adds a
    /// pull request the first did not know. Returns the stored record and
    /// whether anything was written.
    pub fn set_slug_babysat(
        &mut self,
        slug: &str,
        record: &BabysatRecord,
    ) -> Result<(BabysatRecord, bool), StoreError> {
        self.mutate_wt_state(|state| {
            let mut next = record.clone();
            if let Some(stored) = stored_babysat(state, slug, &record.branch) {
                next = BabysatRecord {
                    pr: record.pr.or(stored.pr),
                    ..stored.clone()
                };
                if next == stored {
                    return Ok(((stored, false), false));
                }
            }
            let mut entry = slug_entry(state, slug);
            entry.insert(BABYSAT.to_owned(), serde_json::to_value(&next)?);
            object_mut(state, "slugs").insert(slug.to_owned(), Value::Object(entry));
            Ok(((next, true), true))
        })
    }

    /// Clear the worktree's record, whatever branch it is for. Returns
    /// whether one was stored.
    pub fn clear_slug_babysat(&mut self, slug: &str) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let cleared = has_slug(state, slug) && drop_babysat(state, slug, None);
            Ok((cleared, cleared))
        })
    }

    /// The merge of `branch` is over: its pull request merged or closed, or
    /// it landed. Clears the record only while it is still for `branch`, so
    /// a late observation of a branch the worktree has left cannot end the
    /// handover of its next one. Returns whether a record was cleared.
    pub fn end_slug_babysat(&mut self, slug: &str, branch: &str) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let ended =
                stored_babysat(state, slug, branch).is_some() && drop_babysat(state, slug, None);
            Ok((ended, ended))
        })
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::BabysatRecord;
    use crate::{RepositoryIdentity, Store, WorkStatusRecord};

    fn store(dir: &tempfile::TempDir) -> Store {
        Store::open(
            dir.path().join("wt.sqlite"),
            RepositoryIdentity::new("repo", "/repo"),
        )
        .unwrap()
    }

    fn handed(at: &str, branch: &str, pr: Option<u64>) -> BabysatRecord {
        BabysatRecord {
            at: at.into(),
            branch: branch.into(),
            pr,
        }
    }

    fn stored(store: &mut Store, branch: &str) -> Option<BabysatRecord> {
        super::stored_babysat(&store.read_wt_state().unwrap(), "one", branch)
    }

    #[test]
    fn a_handover_is_kept_once_per_branch_and_survives_a_reopen() {
        let dir = tempdir().unwrap();
        let mut store = store(&dir);
        let first = handed("t1", "feature/one", None);
        assert_eq!(
            store.set_slug_babysat("one", &first).unwrap(),
            (first.clone(), true)
        );
        // Asking again keeps the first time and learns the pull request.
        assert_eq!(
            store
                .set_slug_babysat("one", &handed("t2", "feature/one", Some(7)))
                .unwrap(),
            (handed("t1", "feature/one", Some(7)), true)
        );
        assert!(
            !store
                .set_slug_babysat("one", &handed("t3", "feature/one", None))
                .unwrap()
                .1
        );
        drop(store);
        let mut store = self::store(&dir);
        assert_eq!(
            stored(&mut store, "feature/one"),
            Some(handed("t1", "feature/one", Some(7)))
        );
        // It is only ever about its own branch.
        assert_eq!(stored(&mut store, "feature/two"), None);
        assert!(store.clear_slug_babysat("one").unwrap());
        assert!(!store.clear_slug_babysat("one").unwrap());
        assert_eq!(stored(&mut store, "feature/one"), None);
    }

    #[test]
    fn a_merge_ends_only_the_handover_of_the_branch_it_was_about() {
        let dir = tempdir().unwrap();
        let mut store = store(&dir);
        store
            .set_slug_babysat("one", &handed("t1", "feature/next", None))
            .unwrap();
        // A late observation of the branch the worktree left changes nothing.
        assert!(!store.end_slug_babysat("one", "feature/one").unwrap());
        assert!(stored(&mut store, "feature/next").is_some());
        assert!(store.end_slug_babysat("one", "feature/next").unwrap());
        assert_eq!(stored(&mut store, "feature/next"), None);
    }

    #[test]
    fn moving_to_another_branch_leaves_the_handover_behind() {
        let dir = tempdir().unwrap();
        let mut store = store(&dir);
        store
            .set_slug_babysat("one", &handed("t1", "feature/one", Some(7)))
            .unwrap();
        // Recording the branch it is for keeps it.
        store.set_slug_branch("one", "feature/one").unwrap();
        assert!(stored(&mut store, "feature/one").is_some());
        store.set_slug_branch("one", "feature/one-next").unwrap();
        assert!(store.read_wt_state().unwrap()["slugs"]["one"]["babysat"].is_null());
    }

    #[test]
    fn dropping_the_work_ends_the_handover_and_other_statuses_keep_it() {
        let dir = tempdir().unwrap();
        let mut store = store(&dir);
        store
            .set_slug_babysat("one", &handed("t1", "feature/one", Some(7)))
            .unwrap();
        let status = |state: &str| -> WorkStatusRecord {
            serde_json::from_value(serde_json::json!({"state": state, "at": "t"})).unwrap()
        };
        store
            .set_slug_work_status("one", Some(&status("ready")))
            .unwrap();
        assert!(stored(&mut store, "feature/one").is_some());
        store
            .update_slug_work_status("one", |_| Ok::<_, ()>(Some(status("dropped"))))
            .unwrap()
            .unwrap();
        assert_eq!(stored(&mut store, "feature/one"), None);
    }
}
