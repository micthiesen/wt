//! How far a worktree's agent has been told what people said on its pull
//! request. It holds one moment of GitHub's clock per worktree, so whatever is
//! said while wt is stopped or the computer sleeps still counts as new, and
//! nothing said before the first look does.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Store, StoreError,
    mutations::{object_entry, object_mut},
};

/// The key of the record in a worktree's slug entry.
const COMMENTS_SEEN: &str = "commentsSeen";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentsSeen {
    /// A worktree that switches branches starts over on the other one.
    pub branch: String,
    /// The branch's pull request, or 0 while it had none.
    pub pr: u64,
    /// The time of the latest comment that was old at the first look, RFC
    /// 3339 in UTC as GitHub writes it. Empty: none was.
    pub from: String,
    /// The time of the latest comment told of, from [`Self::from`] on.
    pub after: String,
}

pub fn stored_comments_seen(state: &Value, slug: &str) -> Option<CommentsSeen> {
    serde_json::from_value(state["slugs"][slug][COMMENTS_SEEN].clone()).ok()
}

fn set(state: &mut Value, slug: &str, seen: &CommentsSeen) {
    object_entry(object_mut(state, "slugs"), slug).insert(COMMENTS_SEEN.to_owned(), json!(seen));
}

impl Store {
    /// Record a first look at each worktree's pull request. A record of the
    /// same one is kept.
    pub fn begin_comments_seen(
        &mut self,
        looks: &BTreeMap<String, CommentsSeen>,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            let mut changed = false;
            for (slug, look) in looks {
                let known = stored_comments_seen(state, slug)
                    .is_some_and(|seen| seen.branch == look.branch && seen.pr == look.pr);
                if !known {
                    set(state, slug, look);
                    changed = true;
                }
            }
            Ok(((), changed))
        })
    }

    /// Record that the worktree's agent was told what was said until `after`
    /// on the pull request `pr` of `branch`. Says nothing about another one.
    pub fn note_comments_told(
        &mut self,
        slug: &str,
        branch: &str,
        pr: u64,
        after: &str,
    ) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            let told = stored_comments_seen(state, slug).filter(|seen| {
                seen.branch == branch && seen.pr == pr && seen.after.as_str() < after
            });
            let Some(mut seen) = told else {
                return Ok(((), false));
            };
            seen.after = after.to_owned();
            set(state, slug, &seen);
            Ok(((), true))
        })
    }

    /// Forget every record: with no rule to tell anyone, what is said now is
    /// not news for when there is one again.
    pub fn forget_comments_seen(&mut self) -> Result<(), StoreError> {
        self.mutate_wt_state(|state| {
            let mut changed = false;
            for entry in object_mut(state, "slugs").values_mut() {
                changed |= entry
                    .as_object_mut()
                    .is_some_and(|entry| entry.remove(COMMENTS_SEEN).is_some());
            }
            Ok(((), changed))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fresh_store;

    #[test]
    fn what_was_told_moves_one_pull_requests_record_forward_and_no_other() {
        let (_root, mut store) = fresh_store();
        let look = |branch: &str, pr, at: &str| CommentsSeen {
            branch: branch.into(),
            pr,
            from: at.into(),
            after: at.into(),
        };
        let (first, last) = ("2027-01-01T00:00:00Z", "2027-01-03T00:00:00Z");
        let read = |store: &mut Store| {
            stored_comments_seen(&store.read_wt_state().unwrap(), "one")
                .map(|seen| (seen.branch, seen.pr, seen.from, seen.after))
        };
        let is = |branch: &str, pr, from: &str, after: &str| {
            Some((branch.to_owned(), pr, from.to_owned(), after.to_owned()))
        };
        let begin = |store: &mut Store, seen| {
            store
                .begin_comments_seen(&[("one".to_owned(), seen)].into())
                .unwrap();
        };
        begin(&mut store, look("a", 7, first));
        store.note_comments_told("one", "a", 7, last).unwrap();
        store.note_comments_told("one", "a", 7, first).unwrap();
        begin(&mut store, look("a", 7, first));
        assert_eq!(read(&mut store), is("a", 7, first, last));
        // Delivered on the branch it has left since.
        begin(&mut store, look("b", 0, ""));
        store.note_comments_told("one", "a", 7, last).unwrap();
        assert_eq!(read(&mut store), is("b", 0, "", ""));
        store.forget_comments_seen().unwrap();
        assert_eq!(read(&mut store), None);
    }
}
