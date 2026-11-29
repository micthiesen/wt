use serde::{Deserialize, Serialize};

use wt_core::session_state::{
    Activity, AskKind, Attention, Pending, PendingUnknown, PendingWork, SessionState, StateSource,
    UnknownWhy, WorkKind,
};

use crate::{HarnessExtras, LastEntryKind, RegistryStatus, SessionTail};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DerivedState {
    Working,
    Asking,
    Polling,
    Unknown,
    Waiting,
    Abandoned,
    Idle,
}

pub fn registry_status_to_state(status: RegistryStatus) -> DerivedState {
    match status {
        RegistryStatus::Busy => DerivedState::Working,
        RegistryStatus::Shell => DerivedState::Polling,
        RegistryStatus::Waiting => DerivedState::Asking,
        RegistryStatus::Unknown => DerivedState::Unknown,
        RegistryStatus::Idle => DerivedState::Waiting,
    }
}

pub fn derive_session_state(
    tail: &SessionTail,
    tmux_live: bool,
    registry_status: Option<RegistryStatus>,
) -> DerivedState {
    if let Some(status) = registry_status {
        return registry_status_to_state(status);
    }
    let mid_turn = matches!(
        tail.last_entry_kind,
        Some(LastEntryKind::ToolUse | LastEntryKind::ToolResult | LastEntryKind::Paused)
    );
    match (tmux_live, mid_turn) {
        (true, true) => DerivedState::Working,
        (true, false) => DerivedState::Waiting,
        (false, true) => DerivedState::Abandoned,
        (false, false) => DerivedState::Idle,
    }
}

// Migration shim between the legacy `DerivedState` and `SessionState`.
// It reproduces today's decisions exactly, including the known limit that a
// live finished session is taken to have nothing pending: no legacy source
// can see a scheduled wake. Adapters that classify into `SessionState`
// directly replace it.

impl DerivedState {
    /// This legacy state as a `SessionState`. `live_status` is
    /// `HarnessExtras::live_status`: the state came from the live process's
    /// own status. Attention is left empty.
    pub fn to_session_state(self, live_status: bool) -> SessionState {
        let source = if live_status {
            StateSource::Live
        } else {
            StateSource::Transcript
        };
        let unread = Pending::Unknown {
            why: PendingUnknown::NotRead,
        };
        let (activity, pending, source) = match self {
            Self::Working => (
                Activity::Working {
                    work: WorkKind::Turn,
                },
                unread,
                source,
            ),
            Self::Asking => (
                Activity::AwaitingUser {
                    ask: AskKind::Dialog,
                },
                unread,
                source,
            ),
            // Claude Code's `shell`: the turn is over and a background
            // shell task still runs.
            Self::Polling => (
                Activity::Finished,
                Pending::Known(PendingWork {
                    shells: 1,
                    ..PendingWork::NONE
                }),
                source,
            ),
            Self::Waiting if live_status => (Activity::Finished, Pending::NONE, source),
            Self::Waiting => (Activity::Finished, unread, source),
            Self::Unknown => (
                Activity::Unknown {
                    why: UnknownWhy::Unproven,
                },
                unread,
                source,
            ),
            Self::Abandoned => (
                Activity::Exited { mid_turn: true },
                Pending::NONE,
                StateSource::Process,
            ),
            Self::Idle => (
                Activity::Exited { mid_turn: false },
                Pending::NONE,
                StateSource::Process,
            ),
        };
        SessionState {
            activity,
            pending,
            attention: Attention::default(),
            source,
            as_of: None,
        }
    }

    /// The legacy state code not yet migrated shows for `state`. Its
    /// `live_status` is `state.source == StateSource::Live`.
    pub fn of(state: &SessionState) -> Self {
        match &state.activity {
            Activity::Working { .. } => Self::Working,
            Activity::AwaitingUser { .. } => Self::Asking,
            Activity::Finished if state.pending.is_known_empty() => Self::Waiting,
            Activity::Finished => match &state.pending {
                Pending::Known(_) => Self::Polling,
                Pending::Unknown { .. } => Self::Waiting,
            },
            // An error ended the turn; legacy code shows it as finished.
            Activity::Errored { .. } => Self::Waiting,
            Activity::Starting | Activity::Unknown { .. } => Self::Unknown,
            Activity::Exited { mid_turn: true } => Self::Abandoned,
            Activity::Exited { mid_turn: false } => Self::Idle,
        }
    }
}

/// A discovered session's legacy extras as a `SessionState`: the derived
/// state, whether it was live status, the queue, the prompt kind and the
/// status time. A missing state is unknown, not read. An adapter's own
/// classification (`HarnessExtras::session_state`) wins over all of them.
/// Attachment is the caller's to fill in.
pub fn session_state_of(extras: &HarnessExtras) -> SessionState {
    if let Some(state) = &extras.session_state {
        return state.clone();
    }
    let Some(derived) = extras.derived_state else {
        return SessionState {
            activity: Activity::Unknown {
                why: UnknownWhy::NotRead,
            },
            pending: Pending::Unknown {
                why: PendingUnknown::NotRead,
            },
            attention: Attention::default(),
            source: StateSource::Restored,
            as_of: None,
        };
    };
    let mut state = derived.to_session_state(extras.live_status);
    if let Activity::AwaitingUser { ask } = &mut state.activity {
        *ask = ask_kind(extras.waiting_for.as_deref());
    }
    state.attention.queued = extras.queued;
    state.as_of = extras.status_since;
    state
}

/// The prompt kind a legacy `waiting_for` names: Claude Code's
/// `waitingFor` ("permission prompt", "input needed") and Codex's
/// rollout prompts. A plan approval reads "permission prompt" too, so it
/// shows as a permission until a source names the tool.
fn ask_kind(waiting_for: Option<&str>) -> AskKind {
    let Some(text) = waiting_for.map(str::to_ascii_lowercase) else {
        return AskKind::Dialog;
    };
    if text.contains("approval or question") {
        AskKind::Dialog
    } else if text.contains("permission") || text.contains("approval") {
        AskKind::Permission { tool: None }
    } else if text.contains("input needed") || text.contains("question") {
        AskKind::Question
    } else {
        AskKind::Dialog
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [DerivedState; 7] = [
        DerivedState::Working,
        DerivedState::Asking,
        DerivedState::Polling,
        DerivedState::Unknown,
        DerivedState::Waiting,
        DerivedState::Abandoned,
        DerivedState::Idle,
    ];

    #[test]
    fn the_shim_round_trips_every_legacy_state() {
        for derived in ALL {
            for live in [false, true] {
                let state = derived.to_session_state(live);
                assert_eq!(DerivedState::of(&state), derived, "{derived:?} {live}");
            }
        }
    }

    /// The board's `C` and `S` today: a live worktree session whose
    /// status is `waiting` (finished) on live status, and nothing else.
    #[test]
    fn the_shim_keeps_todays_close_and_restack_decisions() {
        for derived in ALL {
            for live in [false, true] {
                let state = derived.to_session_state(live);
                let finished_live = live && derived == DerivedState::Waiting;
                assert_eq!(state.closable(), finished_live, "{derived:?} {live}");
                let gone = matches!(derived, DerivedState::Abandoned | DerivedState::Idle);
                assert_eq!(
                    state.restackable(),
                    finished_live || gone,
                    "{derived:?} {live}"
                );
            }
        }
    }

    /// Automations today count Waiting, Idle and Abandoned as not busy
    /// whatever the evidence. On live status the shim agrees; a finished
    /// turn read from a transcript alone is now busy.
    #[test]
    fn the_shim_keeps_todays_quiescence_on_live_status() {
        for derived in ALL {
            let today = !matches!(
                derived,
                DerivedState::Waiting | DerivedState::Idle | DerivedState::Abandoned
            );
            assert_eq!(derived.to_session_state(true).busy(), today, "{derived:?}");
        }
        assert!(DerivedState::Waiting.to_session_state(false).busy());
    }

    #[test]
    fn extras_carry_the_prompt_kind_queue_and_time() {
        let extras = |state, waiting_for: Option<&str>| HarnessExtras {
            derived_state: Some(state),
            waiting_for: waiting_for.map(str::to_owned),
            queued: 2,
            status_since: Some(9),
            live_status: true,
            ..HarnessExtras::default()
        };
        let asked = |text| session_state_of(&extras(DerivedState::Asking, text)).activity;
        assert_eq!(
            asked(Some("permission prompt")),
            Activity::AwaitingUser {
                ask: AskKind::Permission { tool: None }
            }
        );
        assert_eq!(
            asked(Some("input needed")),
            Activity::AwaitingUser {
                ask: AskKind::Question
            }
        );
        assert_eq!(
            asked(Some("approval or question prompt")),
            Activity::AwaitingUser {
                ask: AskKind::Dialog
            }
        );
        assert_eq!(
            asked(None),
            Activity::AwaitingUser {
                ask: AskKind::Dialog
            }
        );
        let finished = session_state_of(&extras(DerivedState::Waiting, None));
        assert_eq!(finished.attention.queued, 2);
        assert_eq!(finished.as_of, Some(9));
        // A queued message will start a turn.
        assert!(!finished.closable());
        assert!(finished.busy());
        let unread = session_state_of(&HarnessExtras::default());
        assert!(unread.busy() && !unread.closable() && !unread.deliverable());
    }
}
