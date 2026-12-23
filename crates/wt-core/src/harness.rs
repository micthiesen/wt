use serde::{Deserialize, Serialize};

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum HarnessId {
    #[default]
    Claude,
    Opencode,
}

impl HarnessId {
    pub const ALL: [Self; 2] = [Self::Claude, Self::Opencode];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Opencode => "opencode",
        }
    }
}

/// A model family name as Claude Code's `--model` takes it, such as `opus`.
/// Only a bare family is accepted, so a session gets that family's latest
/// version and never a pinned one.
pub fn model_family(name: &str) -> Option<String> {
    let name = name.trim().to_ascii_lowercase();
    (!name.is_empty() && name.len() <= 24 && name.bytes().all(|byte| byte.is_ascii_lowercase()))
        .then_some(name)
}
