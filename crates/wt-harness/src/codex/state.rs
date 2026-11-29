//! Codex's session state, classified from its own evidence: the shared
//! app-server's thread status and queue, and the thread's rollout.
//!
//! Codex has no scheduler of its own (no loops, crons or wakes), so pending
//! work is known to be empty; a command the TUI leaves running in its pane
//! is the host's process-tree check at the decision.

use wt_core::session_state::{
    Activity, AskKind, Attention, ErrorKind, Pending, SessionState, StateSource, UnknownWhy,
    WorkKind,
};

use super::CodexThreadStatus;
use crate::{DerivedState, HarnessExtras};

/// What the rollout alone says of the turn, `None` when it cannot tell, as
/// `discover_sync` records it in the legacy fields from the rollout's tail.
/// An interrupted turn (`turn_aborted`) is over as much as a completed one.
pub(super) fn recorded_rollout(extras: &HarnessExtras) -> Option<Activity> {
    match extras.derived_state? {
        DerivedState::Working => Some(Activity::Working {
            work: WorkKind::Turn,
        }),
        DerivedState::Asking => Some(Activity::AwaitingUser {
            ask: match extras.waiting_for.as_deref() {
                Some("question prompt") => AskKind::Question,
                Some("approval prompt") => AskKind::Permission { tool: None },
                _ => AskKind::Dialog,
            },
        }),
        DerivedState::Waiting | DerivedState::Idle => Some(Activity::Finished),
        DerivedState::Polling | DerivedState::Unknown | DerivedState::Abandoned => None,
    }
}

/// One Codex conversation's state.
///
/// - `rollout`: `recorded_rollout`, `None` when the rollout cannot tell
///   or could not be read.
/// - `native`: the shared app-server's thread status and queued count,
///   when it answered.
/// - `in_slot`: wt's tmux slot holds this very conversation.
/// - `as_of`: when the rollout's last task event was written.
pub(super) fn classify(
    rollout: Option<&Activity>,
    native: Option<(&CodexThreadStatus, u32)>,
    in_slot: bool,
    as_of: Option<i64>,
) -> SessionState {
    let unknown = |why| Activity::Unknown { why };
    let (activity, source) = match native.map(|(status, _)| status) {
        // A turn the shared daemon runs is under way wherever its client is.
        Some(CodexThreadStatus::Active(flags)) => (active(flags), StateSource::Live),
        // Nothing else says a process still holds a conversation the slot
        // does not.
        _ if !in_slot => (
            Activity::Exited {
                mid_turn: matches!(
                    rollout,
                    Some(Activity::Working { .. } | Activity::AwaitingUser { .. })
                ),
            },
            StateSource::Process,
        ),
        // A TUI on its own embedded app-server can be mid-turn while the
        // shared daemon holds the same thread Idle, so Idle is evidence only
        // when the rollout agrees: the turn ended, or a prompt is open.
        Some(CodexThreadStatus::Idle) => (
            match rollout {
                Some(agreed @ (Activity::Finished | Activity::AwaitingUser { .. })) => {
                    agreed.clone()
                }
                Some(_) => unknown(UnknownWhy::Ambiguous),
                None => unknown(UnknownWhy::Unproven),
            },
            StateSource::Live,
        ),
        // The same rule: an error ended the turn only when the rollout
        // shows it over.
        Some(CodexThreadStatus::SystemError) => (
            match rollout {
                Some(Activity::Finished) => Activity::Errored {
                    error: ErrorKind::Other,
                },
                Some(_) => unknown(UnknownWhy::Ambiguous),
                None => unknown(UnknownWhy::Unproven),
            },
            StateSource::Live,
        ),
        Some(CodexThreadStatus::Unknown(_)) => {
            (unknown(UnknownWhy::Unrecognized), StateSource::Live)
        }
        // The daemon has not loaded the thread, or did not answer: the TUI
        // runs it on an embedded app-server, and only the rollout tells.
        Some(CodexThreadStatus::NotLoaded) | None => (
            rollout
                .cloned()
                .unwrap_or_else(|| unknown(UnknownWhy::NotRead)),
            StateSource::Transcript,
        ),
    };
    SessionState {
        activity,
        pending: Pending::NONE,
        attention: Attention {
            queued: native.map_or(0, |(_, queued)| queued),
            ..Attention::default()
        },
        source,
        as_of,
    }
}

fn active(flags: &[String]) -> Activity {
    let approval = flags.iter().any(|flag| flag == "waitingOnApproval");
    let question = flags.iter().any(|flag| flag == "waitingOnUserInput");
    match (approval, question) {
        (true, true) => Activity::AwaitingUser {
            ask: AskKind::Dialog,
        },
        (true, false) => Activity::AwaitingUser {
            ask: AskKind::Permission { tool: None },
        },
        (false, true) => Activity::AwaitingUser {
            ask: AskKind::Question,
        },
        (false, false) if flags.is_empty() => Activity::Working {
            work: WorkKind::Turn,
        },
        (false, false) => Activity::Unknown {
            why: UnknownWhy::Unrecognized,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_core::session_state::KeptReason;

    const TURN: Activity = Activity::Working {
        work: WorkKind::Turn,
    };

    fn asking(ask: AskKind) -> Activity {
        Activity::AwaitingUser { ask }
    }

    fn live(status: CodexThreadStatus, rollout: Option<Activity>) -> SessionState {
        classify(rollout.as_ref(), Some((&status, 0)), true, Some(5))
    }

    #[test]
    fn an_active_thread_is_working_or_at_its_prompt_on_live_status() {
        let active = |flags: &[&str]| {
            live(
                CodexThreadStatus::Active(flags.iter().map(|f| (*f).to_owned()).collect()),
                Some(Activity::Finished),
            )
        };
        let working = active(&[]);
        assert_eq!(
            (working.activity.clone(), working.source),
            (TURN, StateSource::Live)
        );
        assert_eq!(working.close_kept(), Some(KeptReason::Working));
        assert!(working.busy() && working.deliverable());
        assert_eq!(
            active(&["waitingOnApproval"]).activity,
            asking(AskKind::Permission { tool: None })
        );
        assert_eq!(
            active(&["waitingOnUserInput"]).activity,
            asking(AskKind::Question)
        );
        assert_eq!(
            active(&["waitingOnApproval", "waitingOnUserInput"]).activity,
            asking(AskKind::Dialog)
        );
        // A question or approval keeps the session from C: its turn is open.
        assert_eq!(
            active(&["waitingOnApproval"]).close_kept(),
            Some(KeptReason::AwaitingUser(
                wt_core::session_state::Ask::Approval
            ))
        );
        assert_eq!(
            active(&["somethingNew"]).activity,
            Activity::Unknown {
                why: UnknownWhy::Unrecognized
            }
        );
    }

    #[test]
    fn an_idle_thread_is_finished_only_when_its_rollout_agrees() {
        let ended = live(CodexThreadStatus::Idle, Some(Activity::Finished));
        assert_eq!(ended.activity, Activity::Finished);
        assert_eq!(ended.source, StateSource::Live);
        assert_eq!(ended.pending, Pending::NONE);
        assert_eq!(ended.as_of, Some(5));
        assert!(ended.closable() && ended.restackable() && !ended.busy());
        // A TUI on its own embedded app-server paused on a prompt.
        let paused = live(
            CodexThreadStatus::Idle,
            Some(asking(AskKind::Permission { tool: None })),
        );
        assert_eq!(paused.activity, asking(AskKind::Permission { tool: None }));
        assert!(!paused.closable() && !paused.restackable());
        // The rollout shows a turn under way: the daemon's Idle may be
        // another app-server's view.
        let embedded = live(CodexThreadStatus::Idle, Some(TURN));
        assert_eq!(
            embedded.activity,
            Activity::Unknown {
                why: UnknownWhy::Ambiguous
            }
        );
        assert!(!embedded.closable() && !embedded.restackable() && embedded.busy());
        let unread = live(CodexThreadStatus::Idle, None);
        assert_eq!(
            unread.activity,
            Activity::Unknown {
                why: UnknownWhy::Unproven
            }
        );
        assert!(!unread.closable() && unread.busy());
    }

    #[test]
    fn a_queued_message_is_attention_and_keeps_a_finished_thread() {
        let state = classify(
            Some(&Activity::Finished),
            Some((&CodexThreadStatus::Idle, 2)),
            true,
            None,
        );
        assert_eq!(state.attention.queued, 2);
        assert_eq!(state.close_kept(), Some(KeptReason::Queued));
        assert!(!state.restackable() && state.busy());
    }

    #[test]
    fn a_system_error_is_an_errored_turn_when_the_rollout_shows_it_over() {
        let errored = live(CodexThreadStatus::SystemError, Some(Activity::Finished));
        assert_eq!(
            errored.activity,
            Activity::Errored {
                error: ErrorKind::Other
            }
        );
        assert_eq!(errored.close_kept(), Some(KeptReason::Errored));
        assert!(errored.restackable() && !errored.busy());
        for rollout in [Some(TURN), Some(asking(AskKind::Question)), None] {
            let state = live(CodexThreadStatus::SystemError, rollout.clone());
            assert!(
                matches!(state.activity, Activity::Unknown { .. }),
                "{rollout:?}"
            );
            assert!(!state.restackable(), "{rollout:?}");
        }
        assert_eq!(
            live(
                CodexThreadStatus::Unknown("new".into()),
                Some(Activity::Finished)
            )
            .activity,
            Activity::Unknown {
                why: UnknownWhy::Unrecognized
            }
        );
    }

    #[test]
    fn without_the_daemon_the_rollout_shows_the_turn_but_decides_nothing() {
        for native in [None, Some(CodexThreadStatus::NotLoaded)] {
            for rollout in [
                Some(TURN),
                Some(Activity::Finished),
                Some(asking(AskKind::Question)),
            ] {
                let state = classify(
                    rollout.as_ref(),
                    native.as_ref().map(|status| (status, 0)),
                    true,
                    None,
                );
                assert_eq!(Some(&state.activity), rollout.as_ref());
                assert_eq!(state.source, StateSource::Transcript);
                assert!(!state.closable() && !state.restackable() && state.busy());
                assert_eq!(state.close_kept(), Some(KeptReason::Unknown));
            }
            let state = classify(None, native.as_ref().map(|status| (status, 0)), true, None);
            assert_eq!(
                state.activity,
                Activity::Unknown {
                    why: UnknownWhy::NotRead
                }
            );
        }
    }

    #[test]
    fn a_conversation_the_slot_does_not_hold_has_exited_unless_the_daemon_runs_it() {
        for (rollout, mid_turn) in [
            (Some(TURN), true),
            (Some(asking(AskKind::Question)), true),
            (Some(Activity::Finished), false),
            (None, false),
        ] {
            for native in [
                None,
                Some(CodexThreadStatus::NotLoaded),
                Some(CodexThreadStatus::Idle),
                Some(CodexThreadStatus::SystemError),
            ] {
                let state = classify(
                    rollout.as_ref(),
                    native.as_ref().map(|status| (status, 0)),
                    false,
                    None,
                );
                assert_eq!(state.activity, Activity::Exited { mid_turn }, "{native:?}");
                assert_eq!(state.source, StateSource::Process);
                assert!(state.restackable() && !state.busy());
            }
        }
        let elsewhere = classify(
            Some(&Activity::Finished),
            Some((&CodexThreadStatus::Active(Vec::new()), 0)),
            false,
            None,
        );
        assert_eq!(elsewhere.activity, TURN);
        assert_eq!(elsewhere.source, StateSource::Live);
    }

    #[test]
    fn the_recorded_rollout_reads_back_what_discovery_wrote() {
        let extras = |state, waiting_for: Option<&str>| HarnessExtras {
            derived_state: Some(state),
            waiting_for: waiting_for.map(str::to_owned),
            ..HarnessExtras::default()
        };
        assert_eq!(
            recorded_rollout(&extras(DerivedState::Working, None)),
            Some(TURN)
        );
        assert_eq!(
            recorded_rollout(&extras(DerivedState::Asking, Some("approval prompt"))),
            Some(asking(AskKind::Permission { tool: None }))
        );
        assert_eq!(
            recorded_rollout(&extras(DerivedState::Asking, Some("question prompt"))),
            Some(asking(AskKind::Question))
        );
        assert_eq!(
            recorded_rollout(&extras(DerivedState::Waiting, None)),
            Some(Activity::Finished)
        );
        assert_eq!(recorded_rollout(&extras(DerivedState::Unknown, None)), None);
        assert_eq!(recorded_rollout(&HarnessExtras::default()), None);
    }
}
