//! A worktree's short ID: two characters (`B4`) that people and agents
//! can say and type. An alias of its slug, which stays the stored identity
//! everywhere. Written bare, `B4`, in text for people and in the board.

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

/// How a person reads a worktree's name where there is room: `B4
/// eng-12-fix`, or the slug alone when it has no ID.
pub fn worktree_display_name(id: Option<WorktreeId>, slug: &str) -> String {
    match id {
        Some(id) => format!("{id} {slug}"),
        None => slug.to_owned(),
    }
}

/// A worktree ID another host issued, with the host it belongs to: what
/// a remote row is called on its own host. It is not a [`WorktreeId`] and
/// yields none, so it can never name a worktree on this host; text writes
/// it host-qualified, `B4@cachy`, a form no local name takes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostedWorktreeId {
    id: WorktreeId,
    host: String,
}

impl HostedWorktreeId {
    /// `id` as `host` issued it; `host` is the name people know the
    /// host by (its configured label).
    pub fn new(id: WorktreeId, host: impl Into<String>) -> Self {
        Self {
            id,
            host: host.into(),
        }
    }

    /// `B4@cachy` or `b4@cachy`; anything else is not a hosted ID.
    pub fn parse(input: &str) -> Option<Self> {
        let (id, host) = input.split_once('@')?;
        if host.is_empty() {
            return None;
        }
        Some(Self::new(parse_worktree_id(id)?, host))
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// The two characters alone (`B4`), for a pane that draws the host
    /// beside them. What its host's own commands accept.
    pub fn on_host(&self) -> String {
        self.id.to_string()
    }
}

impl fmt::Display for HostedWorktreeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&format!("{}@{}", self.id, self.host))
    }
}

impl Serialize for HostedWorktreeId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for HostedWorktreeId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("not a hosted worktree ID: {text:?}")))
    }
}

/// [`worktree_display_name`] of another host's worktree: `B4@cachy
/// eng-12-fix`, or the slug alone.
pub fn hosted_display_name(id: Option<&HostedWorktreeId>, slug: &str) -> String {
    match id {
        Some(id) => format!("{id} {slug}"),
        None => slug.to_owned(),
    }
}

/// The ID `input` names when it is written as one: `b4` or `B4`.
/// Anything else is not an ID, whatever worktree it might name.
pub fn parse_worktree_id(input: &str) -> Option<WorktreeId> {
    WorktreeId::parse(&input.to_ascii_uppercase())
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
        for input in ["B4", "b4"] {
            assert_eq!(parse_worktree_id(input), Some(id("B4")), "{input}");
        }
        // Look-alikes are not in the alphabet, and old numbers are no IDs.
        for input in [
            "", "B", "B44", "I4", "L4", "O4", "B1", "B0", "wt-", "WT-204", "204", "12", "wtb4",
            " b4", "b4 ", "eng-12", "wt-b4", "WT-B4",
        ] {
            assert_eq!(parse_worktree_id(input), None, "{input}");
        }
        assert_eq!(worktree_display_name(Some(id("B4")), "fix"), "B4 fix");
        assert_eq!(worktree_display_name(None, "fix"), "fix");
    }

    /// Another host's ID reads host-qualified and is never a local ID.
    #[test]
    fn a_hosted_id_is_written_with_its_host_and_never_parses_as_local() {
        let hosted = HostedWorktreeId::new(id("B4"), "cachy");
        assert_eq!(hosted.to_string(), "B4@cachy");
        assert_eq!(hosted.on_host(), "B4");
        assert_eq!(hosted.host(), "cachy");
        assert_eq!(parse_worktree_id(&hosted.to_string()), None);
        for input in ["B4@cachy", "b4@cachy"] {
            assert_eq!(
                HostedWorktreeId::parse(input),
                Some(hosted.clone()),
                "{input}"
            );
        }
        for input in [
            "B4",
            "B4@",
            "@cachy",
            "I4@cachy",
            "eng-12@cachy",
            "B4 @cachy",
        ] {
            assert_eq!(HostedWorktreeId::parse(input), None, "{input}");
        }
        let json = serde_json::to_string(&hosted).unwrap();
        assert_eq!(json, "\"B4@cachy\"");
        assert_eq!(
            serde_json::from_str::<HostedWorktreeId>(&json).unwrap(),
            hosted
        );
        assert!(serde_json::from_str::<WorktreeId>(&json).is_err());
        assert_eq!(hosted_display_name(Some(&hosted), "fix"), "B4@cachy fix");
        assert_eq!(hosted_display_name(None, "fix"), "fix");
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
