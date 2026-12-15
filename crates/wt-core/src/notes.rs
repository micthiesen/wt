//! Notes the person leaves on a worktree for its agent: an inbox kept on
//! the worktree's stored entry until the agent has been handed them with a
//! prompt.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The field of a worktree's stored entry holding its notes, oldest first.
pub const WORKTREE_NOTES: &str = "notes";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeNote {
    /// Names the note among its worktree's.
    pub id: String,
    pub text: String,
    /// When it was written, epoch ms.
    #[serde(default)]
    pub at: i64,
}

/// The notes `slug_state` holds, oldest first.
pub fn stored_notes(slug_state: &Value) -> Vec<WorktreeNote> {
    slug_state
        .get(WORKTREE_NOTES)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|note| serde_json::from_value::<WorktreeNote>(note.clone()).ok())
        .filter(|note| !note.id.is_empty() && !note.text.trim().is_empty())
        .collect()
}

/// What the agent reads beside the prompt the notes are handed over with.
pub fn notes_context(notes: &[WorktreeNote], now_ms: i64) -> String {
    let mut text = String::from(
        "Notes the person left on this worktree for its agent, handed over with this prompt. \
         They are background for the work here, not a request to act by themselves.\n",
    );
    for note in notes {
        let mut lines = note.text.trim().lines();
        text.push_str(&format!(
            "\n- ({} ago) {}",
            crate::age(now_ms - note.at),
            lines.next().unwrap_or_default()
        ));
        for line in lines {
            text.push_str("\n  ");
            text.push_str(line);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn notes_read_back_oldest_first_and_skip_what_is_not_a_note() {
        let entry = json!({"notes": [
            {"id": "1", "text": "first", "at": 1_000},
            {"id": "", "text": "no id"},
            "not a note",
            {"id": "2", "text": "second\nline"},
        ]});
        let notes = stored_notes(&entry);
        assert_eq!(
            notes
                .iter()
                .map(|note| note.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "2"]
        );
        assert!(stored_notes(&json!({})).is_empty());
        let context = notes_context(&notes, 121_000);
        assert!(context.starts_with("Notes the person left"), "{context}");
        assert!(
            context.ends_with("\n\n- (2m ago) first\n- (2m ago) second\n  line"),
            "{context}"
        );
    }
}
