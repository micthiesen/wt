//! Per-target session choices: the harness a worktree or slot last used, and
//! which conversation each of its harness slots holds.
//!
//! Kept under the state's top-level `sessions` map, keyed by the target's
//! slug (a worktree's, or a slot's: `wt`, `main`, `dotfiles`,
//! `manager`). A target with no entry uses the primary harness and its
//! slots' first conversations, which is what every target had before.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Store, StoreError, mutations::object_mut};

const SESSIONS: &str = "sessions";

/// The slot targets that are not worktrees, whose entries outlive any
/// worktree inventory (the names `wt_app_core::harness` gives them).
pub const SLOT_SLUGS: [&str; 4] = ["wt", "main", "dotfiles", "manager"];

/// One target's recorded choices.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TargetSessions {
    /// The harness last attached to or started here (`HarnessId::as_str`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Each harness slot's conversation, keyed by [`conversation_key`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub conversations: BTreeMap<String, SlotConversation>,
}

/// Which conversation a slot holds. A Claude slot's conversation id is
/// derived from its `generation` (0 is the id wt always used); other
/// harnesses record the conversation to go back to by id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SlotConversation {
    pub generation: u32,
    /// The generation a back step returns to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<u32>,
    /// The highest generation ever used, so a fresh start after a back
    /// step never reuses a conversation.
    pub highest: u32,
    /// The conversation a back step resumes, for harnesses whose ids wt
    /// does not derive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_id: Option<String>,
}

/// The key of one harness slot's conversation within a target: the
/// harness, and the managed name for a named Claude slot.
pub fn conversation_key(harness: &str, managed_name: Option<&str>) -> String {
    match managed_name {
        Some(name) => format!("{harness}~{name}"),
        None => harness.to_owned(),
    }
}

/// What a fresh start or a back step changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationSwap {
    pub before: SlotConversation,
    pub after: SlotConversation,
}

fn read_all(state: &Value) -> BTreeMap<String, TargetSessions> {
    state
        .get(SESSIONS)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(slug, value)| {
            Some((
                slug.clone(),
                serde_json::from_value::<TargetSessions>(value.clone()).ok()?,
            ))
        })
        .collect()
}

fn write_one(state: &mut Value, slug: &str, entry: &TargetSessions) -> Result<(), StoreError> {
    object_mut(state, SESSIONS).insert(slug.to_owned(), serde_json::to_value(entry)?);
    Ok(())
}

impl Store {
    /// Every target's recorded session choices.
    pub fn read_target_sessions(&mut self) -> Result<BTreeMap<String, TargetSessions>, StoreError> {
        Ok(read_all(&self.read_wt_state()?))
    }

    /// Record the harness a target uses from now on. Returns whether it
    /// changed.
    pub fn set_target_harness(&mut self, slug: &str, harness: &str) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = read_all(state).remove(slug).unwrap_or_default();
            if entry.harness.as_deref() == Some(harness) {
                return Ok((false, false));
            }
            entry.harness = Some(harness.to_owned());
            write_one(state, slug, &entry)?;
            Ok((true, true))
        })
    }

    /// Move a slot to a new conversation: the next unused generation, with
    /// the current one (and `current_id`, when the harness names it) kept
    /// to go back to.
    pub fn start_fresh_conversation(
        &mut self,
        slug: &str,
        key: &str,
        current_id: Option<&str>,
    ) -> Result<ConversationSwap, StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = read_all(state).remove(slug).unwrap_or_default();
            let before = entry.conversations.get(key).cloned().unwrap_or_default();
            let highest = before.highest.max(before.generation) + 1;
            let after = SlotConversation {
                generation: highest,
                previous: Some(before.generation),
                highest,
                previous_id: current_id.map(str::to_owned),
            };
            entry.conversations.insert(key.to_owned(), after.clone());
            write_one(state, slug, &entry)?;
            Ok((ConversationSwap { before, after }, true))
        })
    }

    /// Return a slot to the conversation it held before its last fresh
    /// start; the one it leaves becomes the one to go back to, so a second
    /// back step undoes the first. `None` when there is nothing to go back
    /// to, and then nothing is written.
    pub fn back_conversation(
        &mut self,
        slug: &str,
        key: &str,
        current_id: Option<&str>,
    ) -> Result<Option<ConversationSwap>, StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = read_all(state).remove(slug).unwrap_or_default();
            let Some(before) = entry.conversations.get(key).cloned() else {
                return Ok((None, false));
            };
            let Some(previous) = before.previous else {
                return Ok((None, false));
            };
            let after = SlotConversation {
                generation: previous,
                previous: Some(before.generation),
                highest: before.highest.max(before.generation),
                previous_id: current_id.map(str::to_owned),
            };
            entry.conversations.insert(key.to_owned(), after.clone());
            write_one(state, slug, &entry)?;
            Ok((Some(ConversationSwap { before, after }), true))
        })
    }
}

/// Drop the entries of targets that are neither live worktrees nor slots.
pub(crate) fn reap(state: &mut Value, live_slugs: &BTreeSet<String>) -> bool {
    let Some(sessions) = state.get_mut(SESSIONS).and_then(Value::as_object_mut) else {
        return false;
    };
    let before = sessions.len();
    sessions.retain(|slug, _| live_slugs.contains(slug) || SLOT_SLUGS.contains(&slug.as_str()));
    sessions.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path().join("state.db"),
            crate::RepositoryIdentity::new("repo", "/repo"),
        )
        .unwrap();
        (dir, store)
    }

    #[test]
    fn a_target_without_an_entry_is_on_its_first_conversation() {
        let (_dir, mut store) = store();
        assert!(store.read_target_sessions().unwrap().is_empty());
        assert!(
            store
                .back_conversation("one", "claude", None)
                .unwrap()
                .is_none()
        );
        assert!(store.read_target_sessions().unwrap().is_empty());
    }

    /// Fresh moves to a generation never used before; back toggles with
    /// the one before it, and a fresh start after a back step does not
    /// reuse the conversation that was left.
    #[test]
    fn fresh_and_back_move_between_generations_without_reuse() {
        let (_dir, mut store) = store();
        let fresh = store
            .start_fresh_conversation("one", "claude", None)
            .unwrap();
        assert_eq!(fresh.before.generation, 0);
        assert_eq!(fresh.after.generation, 1);
        let back = store
            .back_conversation("one", "claude", None)
            .unwrap()
            .unwrap();
        assert_eq!(back.after.generation, 0);
        assert_eq!(back.after.previous, Some(1));
        let again = store
            .back_conversation("one", "claude", None)
            .unwrap()
            .unwrap();
        assert_eq!(again.after.generation, 1);
        store.back_conversation("one", "claude", None).unwrap();
        let next = store
            .start_fresh_conversation("one", "claude", None)
            .unwrap();
        assert_eq!(next.after.generation, 2);
        assert_eq!(next.after.previous, Some(0));
        // Another slot of the same target is untouched.
        assert!(
            !store.read_target_sessions().unwrap()["one"]
                .conversations
                .contains_key(&conversation_key("claude", Some("review")))
        );
    }

    #[test]
    fn back_swaps_the_recorded_conversation_ids() {
        let (_dir, mut store) = store();
        store
            .start_fresh_conversation("one", "codex", Some("old"))
            .unwrap();
        let back = store
            .back_conversation("one", "codex", Some("new"))
            .unwrap()
            .unwrap();
        assert_eq!(back.before.previous_id.as_deref(), Some("old"));
        assert_eq!(back.after.previous_id.as_deref(), Some("new"));
    }

    #[test]
    fn the_harness_choice_is_kept_beside_conversations_and_reaped_with_its_worktree() {
        let (_dir, mut store) = store();
        assert!(store.set_target_harness("one", "codex").unwrap());
        assert!(!store.set_target_harness("one", "codex").unwrap());
        store
            .start_fresh_conversation("one", "claude", None)
            .unwrap();
        store.set_target_harness("gone", "pi").unwrap();
        store.set_target_harness("wt", "claude").unwrap();
        let all = store.read_target_sessions().unwrap();
        assert_eq!(all["one"].harness.as_deref(), Some("codex"));
        assert_eq!(all["one"].conversations["claude"].generation, 1);
        store
            .reap_wt_state(&BTreeSet::from(["one".to_owned()]))
            .unwrap();
        let all = store.read_target_sessions().unwrap();
        assert!(all.contains_key("one") && all.contains_key("wt"));
        assert!(!all.contains_key("gone"));
    }
}
