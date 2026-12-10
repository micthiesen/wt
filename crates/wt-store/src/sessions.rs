//! Per-target session choices: the harness a worktree or slot last used, and
//! which conversation each of its harness slots holds.
//!
//! Kept under the state's top-level `sessions` map, keyed by the target's
//! slug (a worktree's, or a slot's: `wt`, `dotfiles`, `manager`). A target with no entry uses the primary harness and its
//! slots' first conversations, which is what every target had before.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Store, StoreError, mutations::object_mut};

const SESSIONS: &str = "sessions";

/// The slot targets that are not worktrees, whose entries outlive any
/// worktree inventory (the names `wt_app_core::harness` gives them).
pub const SLOT_SLUGS: [&str; 3] = ["wt", "dotfiles", "manager"];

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
    /// Start this target's agent sessions without permission prompts
    /// (Claude Code's `bypassPermissions` mode, Codex's approval and
    /// sandbox bypass). Kept until turned off or the target is removed.
    /// Recorded only where it differs from the target's default, so
    /// `None` follows the default: off, or a configured slot's.
    #[serde(rename = "fullPermissions", skip_serializing_if = "Option::is_none")]
    pub full_permissions_choice: Option<bool>,
}

impl TargetSessions {
    /// Whether the target's sessions start in full permissions, once the
    /// default has been applied to an unrecorded choice.
    pub fn full_permissions(&self) -> bool {
        self.full_permissions_choice.unwrap_or(false)
    }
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
    /// How many fresh starts the slot has had, so a fresh start after a
    /// back step never reuses a conversation.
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

    /// Record whether the target's agent sessions start without permission
    /// prompts, against the target's `default`. Returns whether it changed.
    pub fn set_target_full_permissions(
        &mut self,
        slug: &str,
        on: bool,
        default: bool,
    ) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = read_all(state).remove(slug).unwrap_or_default();
            let choice = (on != default).then_some(on);
            if entry.full_permissions_choice == choice {
                return Ok((false, false));
            }
            entry.full_permissions_choice = choice;
            write_one(state, slug, &entry)?;
            Ok((true, true))
        })
    }

    /// Move a slot to a new conversation: a generation it never used, with
    /// the current one (and `current_id`, when the harness names it) kept
    /// to go back to.
    pub fn start_fresh_conversation(
        &mut self,
        slug: &str,
        key: &str,
        current_id: Option<&str>,
    ) -> Result<ConversationSwap, StoreError> {
        let repository = self.identity().id.clone();
        self.mutate_wt_state(|state| {
            let mut entry = read_all(state).remove(slug).unwrap_or_default();
            let before = entry.conversations.get(key).cloned().unwrap_or_default();
            let taken = [before.generation, before.previous.unwrap_or_default()];
            let (generation, highest) = fresh_generation(&repository, before.highest, &taken);
            let after = SlotConversation {
                generation,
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
    /// to, and then nothing is written. `by_id` is for harnesses whose
    /// conversations wt does not derive: there is nothing to go back to
    /// unless the previous one's id was recorded.
    pub fn back_conversation(
        &mut self,
        slug: &str,
        key: &str,
        current_id: Option<&str>,
        by_id: bool,
    ) -> Result<Option<ConversationSwap>, StoreError> {
        self.mutate_wt_state(|state| {
            let mut entry = read_all(state).remove(slug).unwrap_or_default();
            let Some(before) = entry.conversations.get(key).cloned() else {
                return Ok((None, false));
            };
            let Some(previous) = before.previous else {
                return Ok((None, false));
            };
            if by_id && before.previous_id.is_none() {
                return Ok((None, false));
            }
            let after = SlotConversation {
                generation: previous,
                previous: Some(before.generation),
                highest: before.highest,
                previous_id: current_id.map(str::to_owned),
            };
            entry.conversations.insert(key.to_owned(), after.clone());
            write_one(state, slug, &entry)?;
            Ok((Some(ConversationSwap { before, after }), true))
        })
    }
}

/// The generation of a slot's next fresh start and the count it is
/// numbered from. The `wt` and `dotfiles` slots are one checkout for every
/// repository whose configuration names it, each repository with its own
/// state, and a generation names a conversation id. Folding the repository
/// into the number keeps one repository's fresh start off another's
/// conversation. 0 is never returned: it is the id wt always used.
fn fresh_generation(repository: &str, count: u32, taken: &[u32]) -> (u32, u32) {
    let mut count = count;
    loop {
        count = count.wrapping_add(1);
        // FNV-1a: stable across builds, unlike the standard library's hasher.
        let mut hash: u32 = 0x811c_9dc5;
        for byte in repository.bytes().chain([0]).chain(count.to_le_bytes()) {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        if hash != 0 && !taken.contains(&hash) {
            return (hash, count);
        }
    }
}

/// Forget a slug's choices; a worktree created again under it starts on
/// the primary harness and its slots' first conversations.
pub(crate) fn clear(state: &mut Value, slug: &str) -> bool {
    state
        .get_mut(SESSIONS)
        .and_then(Value::as_object_mut)
        .is_some_and(|sessions| sessions.remove(slug).is_some())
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
                .back_conversation("one", "claude", None, false)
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
        let first = fresh.after.generation;
        assert_ne!(first, 0);
        let back = store
            .back_conversation("one", "claude", None, false)
            .unwrap()
            .unwrap();
        assert_eq!(back.after.generation, 0);
        assert_eq!(back.after.previous, Some(first));
        let again = store
            .back_conversation("one", "claude", None, false)
            .unwrap()
            .unwrap();
        assert_eq!(again.after.generation, first);
        store
            .back_conversation("one", "claude", None, false)
            .unwrap();
        let next = store
            .start_fresh_conversation("one", "claude", None)
            .unwrap();
        assert!(![0, first].contains(&next.after.generation));
        assert_eq!(next.after.previous, Some(0));
        // Another slot of the same target is untouched.
        assert!(
            !store.read_target_sessions().unwrap()["one"]
                .conversations
                .contains_key(&conversation_key("claude", Some("review")))
        );
    }

    /// Two repositories sharing the `wt` checkout each keep their own
    /// state; their fresh starts must not name the same conversation.
    #[test]
    fn repositories_sharing_a_slot_never_share_a_fresh_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let mut a = Store::open(&path, crate::RepositoryIdentity::new("a", "/a")).unwrap();
        let mut b = Store::open(&path, crate::RepositoryIdentity::new("b", "/b")).unwrap();
        let mut seen = BTreeSet::new();
        for _ in 0..3 {
            for store in [&mut a, &mut b] {
                let fresh = store
                    .start_fresh_conversation("wt", "claude", None)
                    .unwrap();
                assert!(seen.insert(fresh.after.generation), "{seen:?}");
            }
        }
        assert!(!seen.contains(&0));
    }

    /// A harness whose ids wt does not derive has nothing to go back to
    /// after a fresh start that recorded no id; nothing is written.
    #[test]
    fn back_by_id_needs_the_recorded_id() {
        let (_dir, mut store) = store();
        store
            .start_fresh_conversation("one", "codex", None)
            .unwrap();
        let before = store.read_target_sessions().unwrap();
        assert!(
            store
                .back_conversation("one", "codex", None, true)
                .unwrap()
                .is_none()
        );
        assert_eq!(store.read_target_sessions().unwrap(), before);
        assert!(
            store
                .back_conversation("one", "codex", None, false)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_recreated_worktree_starts_with_no_session_choices() {
        let (_dir, mut store) = store();
        store.set_target_harness("one", "codex").unwrap();
        store
            .start_fresh_conversation("one", "claude", None)
            .unwrap();
        store.clear_slug_state("one").unwrap();
        assert!(!store.read_target_sessions().unwrap().contains_key("one"));
    }

    #[test]
    fn back_swaps_the_recorded_conversation_ids() {
        let (_dir, mut store) = store();
        store
            .start_fresh_conversation("one", "codex", Some("old"))
            .unwrap();
        let back = store
            .back_conversation("one", "codex", Some("new"), true)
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
        assert_ne!(all["one"].conversations["claude"].generation, 0);
        store
            .reap_wt_state(&BTreeSet::from(["one".to_owned()]))
            .unwrap();
        let all = store.read_target_sessions().unwrap();
        assert!(all.contains_key("one") && all.contains_key("wt"));
        assert!(!all.contains_key("gone"));
    }

    /// Full permissions sits beside the harness choice: it survives other
    /// writes to the entry, is left out of the stored JSON when off, and
    /// goes with the worktree's record.
    /// Against a default of on, turning it off is what is kept, and turning
    /// it back on leaves nothing recorded, so the default rules again.
    #[test]
    fn full_permissions_records_only_a_departure_from_the_default() {
        let (_dir, mut store) = store();
        let choice = |store: &mut Store| {
            read_all(&store.read_wt_state().unwrap())
                .get("dotfiles")
                .and_then(|entry| entry.full_permissions_choice)
        };
        assert!(
            !store
                .set_target_full_permissions("dotfiles", true, true)
                .unwrap()
        );
        assert!(
            store
                .set_target_full_permissions("dotfiles", false, true)
                .unwrap()
        );
        assert_eq!(choice(&mut store), Some(false));
        assert!(
            store
                .set_target_full_permissions("dotfiles", true, true)
                .unwrap()
        );
        assert_eq!(choice(&mut store), None);
    }

    #[test]
    fn full_permissions_is_kept_until_turned_off_or_the_worktree_goes() {
        let (_dir, mut store) = store();
        assert!(
            !store
                .set_target_full_permissions("one", false, false)
                .unwrap()
        );
        assert!(
            store
                .set_target_full_permissions("one", true, false)
                .unwrap()
        );
        assert!(
            !store
                .set_target_full_permissions("one", true, false)
                .unwrap()
        );
        store.set_target_harness("one", "codex").unwrap();
        store
            .start_fresh_conversation("one", "claude", None)
            .unwrap();
        store
            .set_target_full_permissions("gone", true, false)
            .unwrap();
        store
            .set_target_full_permissions("wt", true, false)
            .unwrap();
        let all = store.read_target_sessions().unwrap();
        assert!(all["one"].full_permissions());
        assert_eq!(all["one"].harness.as_deref(), Some("codex"));
        store
            .reap_wt_state(&BTreeSet::from(["one".to_owned()]))
            .unwrap();
        let all = store.read_target_sessions().unwrap();
        assert!(all["one"].full_permissions() && all["wt"].full_permissions());
        assert!(!all.contains_key("gone"));
        assert!(
            store
                .set_target_full_permissions("one", false, false)
                .unwrap()
        );
        let off = serde_json::to_value(&store.read_target_sessions().unwrap()["one"]).unwrap();
        assert!(off.get("fullPermissions").is_none(), "{off}");
        store
            .set_target_full_permissions("one", true, false)
            .unwrap();
        store.clear_slug_state("one").unwrap();
        assert!(!store.read_target_sessions().unwrap().contains_key("one"));
    }
}
