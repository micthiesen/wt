use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::status::DerivedState;
use wt_core::SessionState;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessExtras {
    pub managed_name: Option<String>,
    pub derived_state: Option<DerivedState>,
    #[serde(default)]
    pub queued: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_since: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_percent: Option<u8>,
    /// The tokens `context_percent` is a share of: the auto-compact window,
    /// or the model's window when none is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// `derived_state` was read just now from the live process's own status:
    /// Claude Code's registry entry for this very conversation. A state read from a
    /// transcript alone, or one restored from a saved snapshot, leaves this
    /// false. Only this evidence may call a running session idle.
    #[serde(default, skip_serializing)]
    pub live_status: bool,
    /// The state the harness's adapter classified from its own evidence.
    /// When set, `session_state_of` returns it instead of mapping the
    /// legacy fields. Never serialized, like `live_status`: a copy restored
    /// from a snapshot is not the live process's status.
    #[serde(default, skip_serializing)]
    pub session_state: Option<SessionState>,
}

/// The live tmux session a person was shown, which a close must still find.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveWitness {
    pub tmux_id: String,
    pub created_at: i64,
}

/// What a restack's check found in a slot with no turn at work: its turn
/// is over, or it is asking a question or waiting for an approval (an open
/// turn the caller decides about), and whether a terminal is attached.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleCheck {
    pub asking: bool,
    pub attached: bool,
}

/// What moving a slot to another conversation did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplaceOutcome {
    /// The old process ended and the new conversation's slot was started.
    Replaced,
    /// The slot is not the one the request saw; nothing was changed.
    Stale(String),
}

/// What restarting one idle Claude Code session onto the build installed
/// since it started did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdateRestart {
    /// Ended and started again on the same conversation, and seen
    /// registered and idle on `to`.
    Restarted { from: String, to: String },
    /// It already runs the installed build or a later one.
    Current,
    /// It had ended before it was reached.
    Gone,
    /// Left running, and why; asked again later.
    Kept(String),
    /// Left running for a reason that holds as long as this process and
    /// the installed build do, so it is not asked again until one changes.
    Settled(String),
    /// Ended, but what came back was not seen idle on the installed build.
    Failed(String),
}

/// What closing one session shown as idle did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IdleCloseOutcome {
    /// Closed; `asking` when it was waiting on a question or approval
    /// rather than having finished its turn.
    Closed { asking: bool },
    /// It had ended before it was reached.
    Gone,
    /// Left running, and why.
    Kept(String),
    /// Asked to compact first (`wt_core::compact_close`): it is closed
    /// once the compaction finishes. `requested_ms` names this close, as
    /// the session's `wt_tmux::CLOSE_AFTER_COMPACT_OPTION` records it.
    Compacting {
        requested_ms: i64,
        /// The conversation asked to compact.
        conversation: String,
        /// The message its mod took, which it may still refuse.
        command: String,
    },
}

/// What asking one idle session to compact did
/// (`ClaudeSessionManager::compact_if_idle`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IdleCompactOutcome {
    /// Its mod took `/compact`.
    Asked {
        context_tokens: u64,
        cache_age_ms: i64,
    },
    /// Worth compacting, but its last request is too recent yet.
    Early,
    /// Not worth compacting until it runs again, and why.
    Settled(String),
    /// Not idle just now, and why; asked again later.
    Kept(String),
    /// It had ended before it was reached.
    Gone,
}

/// How an idle close goes beyond the ordinary checks.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IdleCloseRequest {
    /// The `/compact` arguments to ask a session worth compacting with
    /// before it closes; `None` closes without asking.
    pub compact: Option<String>,
    /// Who waits on the close if it compacts first: the
    /// `crate::close_marker::CloseOwner` the caller holds until it is done.
    /// Without one nothing compacts, since no one would finish the close.
    pub owner: Option<String>,
    /// The close this call finishes: the one requested at this time, whose
    /// compaction finished. A session marked for a pending close is closed
    /// only by its own.
    pub after_compaction: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessSession {
    pub display_name: String,
    pub session_id: String,
    pub tmux_session_name: String,
    pub last_active_ms: Option<i64>,
    pub is_live: bool,
    #[serde(default)]
    pub extras: HarnessExtras,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HarnessSpawnRequest {
    pub worktree_path: PathBuf,
    pub slug: String,
    pub managed_name: Option<String>,
    pub resume_session_id: Option<String>,
    pub display_label: Option<String>,
    /// A Claude slot's stored conversation generation; other harnesses
    /// ignore it.
    pub generation: u32,
    /// Start without permission prompts (Claude Code; OpenCode has no such
    /// switch and ignores it).
    pub full_permissions: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpawnCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveryRequest {
    pub slug: String,
    pub worktree_path: PathBuf,
    pub live_session_id: Option<String>,
    /// The stored conversation generation of each Claude slot that has one,
    /// keyed by managed name (`""` for the unnamed slot). A slot not listed
    /// is on generation 0.
    pub claude_generations: std::collections::BTreeMap<String, u32>,
}

impl DiscoveryRequest {
    pub fn claude_generation(&self, managed_name: Option<&str>) -> u32 {
        self.claude_generations
            .get(managed_name.unwrap_or_default())
            .copied()
            .unwrap_or(0)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SessionSummarySource {
    #[serde(rename = "ai-title")]
    AiTitle,
    #[serde(rename = "away_summary")]
    AwaySummary,
    #[serde(rename = "last-prompt")]
    LastPrompt,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub text: String,
    pub source: SessionSummarySource,
}
