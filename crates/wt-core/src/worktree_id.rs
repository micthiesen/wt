//! A worktree's short ID: two characters (`B4`) that people and agents
//! can say and type. An alias of its slug, which stays the stored identity
//! everywhere. Written `WT-B4` in text for people and drawn as the bare
//! `B4` in the board.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The characters an ID is made of: no look-alikes (`I`/`L`/`1`,
/// `O`/`0`), so an ID read aloud or off a screen is typed back right.
pub const WORKTREE_ID_ALPHABET: &[u8; 31] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

const BASE: u16 = WORKTREE_ID_ALPHABET.len() as u16;

/// How many IDs there are: every pair of [`WORKTREE_ID_ALPHABET`].
pub const WORKTREE_ID_COUNT: u16 = BASE * BASE;

/// IDs never issued: they read as something other than an ID.
const WITHHELD: [&str; 4] = ["WT", "FU", "XX", "SS"];

/// The step between consecutive issues. Coprime to [`WORKTREE_ID_COUNT`]
/// (31²), so stepping visits every ID once before repeating; its two
/// digits in base 31 (11, 7) move both characters on each step, so
/// worktrees made one after another never share a character position.
const STEP: u16 = 11 * BASE + 7;

/// One of the [`WORKTREE_ID_COUNT`] IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorktreeId(u16);

impl WorktreeId {
    /// The ID at `index` in `0..WORKTREE_ID_COUNT`.
    pub fn from_index(index: u16) -> Option<Self> {
        (index < WORKTREE_ID_COUNT).then_some(Self(index))
    }

    pub fn index(self) -> u16 {
        self.0
    }

    /// The ID issued after this one when it is free: a fixed permutation
    /// of every ID, so neighbours look nothing alike.
    pub fn next(self) -> Self {
        Self((self.0 + STEP) % WORKTREE_ID_COUNT)
    }

    /// Whether this ID is ever issued.
    pub fn issuable(self) -> bool {
        !WITHHELD.contains(&self.to_string().as_str())
    }

    fn chars(self) -> [char; 2] {
        [
            char::from(WORKTREE_ID_ALPHABET[usize::from(self.0 / BASE)]),
            char::from(WORKTREE_ID_ALPHABET[usize::from(self.0 % BASE)]),
        ]
    }

    /// The two characters, as stored and drawn: `B4`. Uppercase only.
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        let [first, second] = bytes else {
            return None;
        };
        let at = |byte: &u8| {
            WORKTREE_ID_ALPHABET
                .iter()
                .position(|symbol| symbol == byte)
                .and_then(|index| u16::try_from(index).ok())
        };
        Some(Self(at(first)? * BASE + at(second)?))
    }
}

impl fmt::Display for WorktreeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [first, second] = self.chars();
        // Through `pad`, so a width (`{id:>3}`) lays it out like text.
        f.pad(&format!("{first}{second}"))
    }
}

impl Serialize for WorktreeId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for WorktreeId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("not a worktree ID: {text:?}")))
    }
}

/// How a worktree's ID is written in text for people: `WT-B4`.
pub fn worktree_id_label(id: WorktreeId) -> String {
    format!("WT-{id}")
}

/// How a person reads a worktree's name where there is room: `WT-B4
/// eng-12-fix`, or the slug alone when it has no ID.
pub fn worktree_display_name(id: Option<WorktreeId>, slug: &str) -> String {
    match id {
        Some(id) => format!("{} {slug}", worktree_id_label(id)),
        None => slug.to_owned(),
    }
}

/// The ID `input` names when it is written as one: `b4`, `B4`, `wt-b4`
/// or `WT-B4`. Anything else is not an ID, whatever worktree it might name.
pub fn parse_worktree_id(input: &str) -> Option<WorktreeId> {
    let id = match input.get(..3) {
        Some(prefix) if prefix.eq_ignore_ascii_case("wt-") => &input[3..],
        _ => input,
    };
    WorktreeId::parse(&id.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn id(text: &str) -> WorktreeId {
        WorktreeId::parse(text).unwrap()
    }

    #[test]
    fn the_written_forms_of_an_id_parse_and_nothing_else_does() {
        for input in ["B4", "b4", "wt-b4", "WT-B4", "Wt-b4"] {
            assert_eq!(parse_worktree_id(input), Some(id("B4")), "{input}");
        }
        // Look-alikes are not in the alphabet, and old numbers are no IDs.
        for input in [
            "", "B", "B44", "I4", "L4", "O4", "B1", "B0", "wt-", "WT-204", "204", "12", "wtb4",
            " b4", "b4 ", "eng-12",
        ] {
            assert_eq!(parse_worktree_id(input), None, "{input}");
        }
        assert_eq!(worktree_id_label(id("B4")), "WT-B4");
        assert_eq!(worktree_display_name(Some(id("B4")), "fix"), "WT-B4 fix");
        assert_eq!(worktree_display_name(None, "fix"), "fix");
    }

    #[test]
    fn every_id_round_trips_through_text_and_json() {
        for index in 0..WORKTREE_ID_COUNT {
            let id = WorktreeId::from_index(index).unwrap();
            assert_eq!(id.to_string().len(), 2);
            assert_eq!(WorktreeId::parse(&id.to_string()), Some(id));
            let json = serde_json::to_string(&id).unwrap();
            assert_eq!(serde_json::from_str::<WorktreeId>(&json).unwrap(), id);
        }
        assert_eq!(WorktreeId::from_index(WORKTREE_ID_COUNT), None);
    }

    #[test]
    fn issuing_order_visits_every_id_and_neighbours_share_no_character() {
        let mut seen = BTreeSet::new();
        let mut current = id("AA");
        for _ in 0..WORKTREE_ID_COUNT {
            let next = current.next();
            let [a, b] = current.chars();
            let [c, d] = next.chars();
            assert!(a != c && b != d, "{current} then {next}");
            seen.insert(next);
            current = next;
        }
        assert_eq!(seen.len(), usize::from(WORKTREE_ID_COUNT));
        assert!(!id("WT").issuable());
        assert!(id("B4").issuable());
    }
}
