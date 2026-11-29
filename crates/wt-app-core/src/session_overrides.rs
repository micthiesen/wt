//! The overrides every view of a discovered session applies to the
//! harness's typed state, from what the caller knows that the discovery
//! did not: whether its inputs are current, whether the conversation is
//! proven, and whether tmux has the slot now. The board and the session
//! pickers (which `C`, `S` and `;` are built from) share them, so a menu
//! never offers what the board shows otherwise.

use wt_core::SessionState;
use wt_core::session_state::{Activity, Pending, PendingUnknown, StateSource, UnknownWhy};

/// What the caller knows about one discovered session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionEvidence {
    /// The session inventory and the discovery both read live and current.
    pub inputs_ready: bool,
    /// A live slot whose conversation is not proven.
    pub identity_unproven: bool,
    /// The inventory is current and has no live process for it.
    pub tmux_gone: bool,
    /// The inventory is current and has the slot live.
    pub tmux_live: bool,
    pub attached: bool,
}

/// The harness's typed state for `session` with the overrides applied:
/// inputs not ready read as not read, an unproven identity as unproven, a
/// reading taken while the process ran, now that it is gone, as not read,
/// and a reading taken while the slot was gone, now that it runs, as not
/// read too, until the next discovery says what the process does. Nothing
/// of an overridden reading is kept: pending work is not known either.
pub fn observed_state(
    session: &wt_harness::HarnessSession,
    evidence: SessionEvidence,
) -> SessionState {
    let mut state = wt_harness::session_state_of(&session.extras);
    let unknown = |why| {
        (
            Activity::Unknown { why },
            Pending::Unknown {
                why: PendingUnknown::NotRead,
            },
        )
    };
    let exited_or_unknown = matches!(
        state.activity,
        Activity::Exited { .. } | Activity::Unknown { .. }
    );
    let overridden = if !evidence.inputs_ready {
        state.source = StateSource::Restored;
        Some(unknown(UnknownWhy::NotRead))
    } else if evidence.identity_unproven {
        Some(unknown(UnknownWhy::Unproven))
    } else if (evidence.tmux_gone && !exited_or_unknown)
        || (evidence.tmux_live && matches!(state.activity, Activity::Exited { .. }))
    {
        Some(unknown(UnknownWhy::NotRead))
    } else {
        None
    };
    if let Some((activity, pending)) = overridden {
        state.activity = activity;
        state.pending = pending;
    }
    state.attention.attached = evidence.attached;
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exited() -> wt_harness::HarnessSession {
        wt_harness::HarnessSession {
            display_name: "primary".into(),
            session_id: "s".into(),
            tmux_session_name: "one".into(),
            last_active_ms: None,
            is_live: false,
            extras: wt_harness::HarnessExtras {
                session_state: Some(SessionState {
                    activity: Activity::Exited { mid_turn: false },
                    pending: Pending::NONE,
                    attention: Default::default(),
                    source: StateSource::Process,
                    as_of: None,
                }),
                ..Default::default()
            },
        }
    }

    /// A discovery read while the slot was gone says exited; once tmux has
    /// the slot live again that reading is not the process's: not read,
    /// so `S` does not offer a restack under a session that just started.
    #[test]
    fn a_slot_that_came_alive_is_not_read_yet() {
        let ready = SessionEvidence {
            inputs_ready: true,
            ..SessionEvidence::default()
        };
        let gone = observed_state(&exited(), ready);
        assert!(gone.restackable());
        let live = observed_state(
            &exited(),
            SessionEvidence {
                tmux_live: true,
                ..ready
            },
        );
        assert_eq!(
            live.activity,
            Activity::Unknown {
                why: UnknownWhy::NotRead
            }
        );
        assert!(!live.restackable() && !live.closable());
    }
}
