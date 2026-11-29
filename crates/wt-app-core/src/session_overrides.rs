//! The overrides every view of a discovered session applies to the
//! harness's typed state, from what the caller knows that the discovery
//! did not: whether its inputs are current, whether the conversation is
//! proven, and whether tmux has the slot now. The board and the session
//! pickers (which `C`, `S` and `;` are built from) share them, so a menu
//! never offers what the board shows otherwise.

use wt_core::SessionState;
use wt_core::session_state::{Activity, Pending, PendingUnknown, StateSource, UnknownWhy};

/// The tmux sessions that still run a process. A session whose every pane
/// is dead (kept by `remain-on-exit` after its command exited, a killed
/// agent) runs nothing: it is not live for any reader. A session with no
/// pane listed is kept, since nothing proves it dead.
pub fn running_sessions(
    sessions: Vec<wt_tmux::SessionInfo>,
    panes: &[wt_tmux::PaneInfo],
) -> Vec<wt_tmux::SessionInfo> {
    sessions
        .into_iter()
        .filter(|session| {
            let mut own = panes
                .iter()
                .filter(|pane| pane.session_name == session.name)
                .peekable();
            own.peek().is_none() || own.any(|pane| !pane.dead)
        })
        .collect()
}

/// [`running_sessions`] of a tmux server, read now.
pub async fn list_running_sessions(
    tmux: &wt_tmux::TmuxClient,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<wt_tmux::SessionInfo>, wt_tmux::TmuxError> {
    let sessions = tmux.list_sessions(cancel).await?;
    let panes = tmux.list_all_panes(cancel).await?;
    Ok(running_sessions(sessions, &panes))
}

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

    /// A slot whose pane is dead (a killed agent kept by remain-on-exit) is
    /// not live for `wt fleet`, `wt agent ls` or the board.
    #[test]
    fn a_dead_pane_is_not_a_running_session() {
        let session = |name: &str| wt_tmux::SessionInfo {
            name: name.into(),
            id: format!("${name}"),
            created_at: 1,
            attached_clients: 0,
            window_count: 1,
            harness_session_id: None,
        };
        let pane = |name: &str, dead: bool| wt_tmux::PaneInfo {
            title: String::new(),
            id: format!("%{name}"),
            session_name: name.into(),
            window_id: "@1".into(),
            window_index: 0,
            index: 0,
            active: true,
            pid: Some(1),
            current_path: "/".into(),
            width: 80,
            height: 24,
            dead,
        };
        let running = running_sessions(
            vec![session("echo"), session("alpha"), session("unlisted")],
            &[
                pane("echo", true),
                pane("alpha", false),
                pane("alpha", true),
            ],
        );
        assert_eq!(
            running.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["alpha", "unlisted"]
        );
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
