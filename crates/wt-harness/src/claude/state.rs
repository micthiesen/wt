//! The one classifier of a Claude Code session's state (`classify`), from
//! the evidence wt reads, in rank order:
//!
//! 1. wt's hook snapshot of the live process and conversation
//!    (`super::hooks`): what is in the foreground, a compaction, the prompt
//!    a permission request is for, an API error, and what the last stopped
//!    turn left pending;
//! 2. Claude Code's registry entry (`~/.claude/sessions/<pid>.json`): the
//!    live, coarse status (`busy`, `shell`, `idle`, `waiting`);
//! 3. the transcript: display, the queue, and for a session launched
//!    without wt's hooks one thing only, proof that it never scheduled a
//!    wake (`SessionTail::scheduling`);
//! 4. otherwise unknown.
//!
//! The board's discovery and the hosts' rechecks for `C` and `S` all call
//! it, so one process never reads two ways.

use wt_core::session_state::{
    Activity, AskKind, Attention, ErrorKind, Pending, PendingUnknown, PendingWork, SessionState,
    StateSource, UnknownWhy, Wake, WorkKind,
};

pub use super::transcript::{SchedulingScan, read_session_tail, scan_scheduling, scheduling_in};
use super::{LastEntryKind, RegistrySession, RegistryStatus, SessionTail, hooks::HookSnapshot};

/// The registry's `statusUpdatedAt`, else `updatedAt`.
fn status_time(entry: &RegistrySession) -> Option<i64> {
    entry
        .extra
        .get("statusUpdatedAt")
        .and_then(serde_json::Value::as_i64)
        .or(Some(entry.updated_at))
        .filter(|at| *at > 0)
}

fn error_kind(error: &str) -> ErrorKind {
    match error {
        "rate_limit" | "rate_limit_error" => ErrorKind::RateLimit,
        "authentication_failed" | "authentication_error" => ErrorKind::Authentication,
        "billing_error" => ErrorKind::Billing,
        "server_error" | "api_error" | "overloaded_error" => ErrorKind::Server,
        "model_not_found" | "not_found_error" => ErrorKind::ModelNotFound,
        _ => ErrorKind::Other,
    }
}

/// The prompt a waiting session shows: the tool its permission request
/// names, else the registry's `waitingFor`.
fn ask_kind(awaiting: Option<&str>, waiting_for: Option<&str>) -> AskKind {
    match awaiting {
        Some("AskUserQuestion") => AskKind::Question,
        Some("ExitPlanMode") => AskKind::Plan,
        Some(tool) => AskKind::Permission {
            tool: Some(tool.to_owned()),
        },
        None => match waiting_for {
            Some("permission prompt") => AskKind::Permission { tool: None },
            Some("input needed") => AskKind::Question,
            _ => AskKind::Dialog,
        },
    }
}

/// What the hooks say is pending, or why it is not known. A turn the
/// registry shows over while the snapshot still has it open ended without
/// a `Stop` (Esc): it leaves the last stop's pending work changed by what
/// the turn's hooks showed, read here without rewriting the file. Running
/// work then comes from the registry, which says `shell` or `busy` while
/// any runs: an idle one has none.
fn hook_pending(
    hooks: Option<&HookSnapshot>,
    status: RegistryStatus,
    tail: &SessionTail,
) -> Pending {
    match hooks {
        Some(hooks) => match &hooks.pending {
            Some(pending) => {
                let interrupted = hooks.turn_open
                    && matches!(status, RegistryStatus::Idle | RegistryStatus::Shell);
                let mut pending = if interrupted {
                    pending.after(&hooks.turn_changes)
                } else {
                    pending.clone()
                };
                if interrupted && status == RegistryStatus::Idle {
                    pending.shells = 0;
                    pending.agents = 0;
                }
                known(&pending)
            }
            None => Pending::Unknown {
                why: PendingUnknown::NotObserved,
            },
        },
        // Without hooks, background commands and subagents show in the
        // registry (`shell`, `busy`); a scheduled wake shows nowhere live.
        // Only a whole read of the live conversation finding no scheduling
        // tool use proves there is none.
        None => match tail.scheduling {
            Some(SchedulingScan::Absent) => Pending::NONE,
            _ => Pending::Unknown {
                why: PendingUnknown::NoHooks,
            },
        },
    }
}

fn known(pending: &super::hooks::HookPending) -> Pending {
    {
        {
            Pending::Known(PendingWork {
                shells: pending.shells,
                agents: pending.agents,
                monitors: pending.monitors,
                wakes: pending
                    .wakes
                    .iter()
                    .map(|wake| Wake {
                        next_at: wake.next_at,
                        recurring: wake.recurring,
                    })
                    .collect(),
                resume_at: None,
            })
        }
    }
}

/// Classify one Claude Code slot. `registry` is its live process's entry
/// (`registry::live_entry_for`, already checked for pid reuse), `hooks` the
/// hook snapshot of that entry's conversation (ignored unless it belongs
/// to the same process), `tmux_live` whether the slot's tmux session
/// runs, and `tail` the live conversation's transcript tail.
pub fn classify(
    registry: Option<&RegistrySession>,
    hooks: Option<&HookSnapshot>,
    tmux_live: bool,
    tail: &SessionTail,
    now: i64,
) -> SessionState {
    let attention = Attention {
        queued: tail.queued,
        ..Attention::default()
    };
    let Some(entry) = registry else {
        let mid_turn = matches!(
            tail.last_entry_kind,
            Some(LastEntryKind::ToolUse | LastEntryKind::ToolResult | LastEntryKind::Paused)
        );
        let (activity, source) = match (tmux_live, tail.has_jsonl) {
            (false, _) => (Activity::Exited { mid_turn }, StateSource::Process),
            // Launched, but its process has not registered: a trust dialog,
            // a login, or a build that keeps no registry.
            (true, false) => (Activity::Starting, StateSource::Process),
            (true, true) if mid_turn => (
                Activity::Working {
                    work: WorkKind::Turn,
                },
                StateSource::Transcript,
            ),
            (true, true) => (Activity::Finished, StateSource::Transcript),
        };
        let pending = match activity {
            Activity::Exited { .. } => Pending::NONE,
            _ => Pending::Unknown {
                why: PendingUnknown::NotRead,
            },
        };
        return SessionState {
            activity,
            pending,
            attention,
            source,
            as_of: tail.last_entry_ms,
        };
    };
    let proc_start = entry
        .extra
        .get("procStart")
        .and_then(serde_json::Value::as_str);
    let hooks = hooks.filter(|hooks| hooks.belongs_to(&entry.session_id, entry.pid, proc_start));
    let pending = hook_pending(hooks, entry.status, tail);
    let error = hooks
        .and_then(|hooks| hooks.last_error.as_deref())
        .or(tail.api_error.as_deref())
        .map(error_kind);
    let _ = now;
    let activity = match entry.status {
        RegistryStatus::Busy => Activity::Working {
            work: match hooks {
                Some(hooks) if hooks.compacting => WorkKind::Compacting,
                Some(hooks) if hooks.tool.is_some() => WorkKind::Command {
                    tool: hooks.tool.clone(),
                },
                // The main turn stopped and the registry still says busy: a
                // background subagent runs.
                Some(hooks)
                    if !hooks.turn_open
                        && hooks
                            .pending
                            .as_ref()
                            .is_some_and(|pending| pending.agents > 0) =>
                {
                    WorkKind::Subagent
                }
                _ => WorkKind::Turn,
            },
        },
        RegistryStatus::Waiting => Activity::AwaitingUser {
            ask: ask_kind(
                hooks.and_then(|hooks| hooks.awaiting.as_deref()),
                entry.waiting_for.as_deref(),
            ),
        },
        RegistryStatus::Idle | RegistryStatus::Shell => match error {
            Some(error) => Activity::Errored { error },
            None => Activity::Finished,
        },
        RegistryStatus::Unknown => Activity::Unknown {
            why: UnknownWhy::Unrecognized,
        },
    };
    // `shell`: the turn is over and a background shell still runs, whatever
    // the hooks last saw.
    let pending = match (entry.status, pending) {
        (RegistryStatus::Shell, Pending::Known(mut work)) => {
            work.shells = work.shells.max(1);
            Pending::Known(work)
        }
        (RegistryStatus::Shell, Pending::Unknown { .. }) => Pending::Known(PendingWork {
            shells: 1,
            ..PendingWork::NONE
        }),
        (_, pending) => pending,
    };
    SessionState {
        activity,
        pending,
        attention,
        source: StateSource::Live,
        as_of: status_time(entry),
    }
}

/// Whether the hook evidence is installed for this process: a snapshot of
/// its live conversation exists. A session wt launched with hooks has one
/// from its first `SessionStart`.
pub fn has_hooks(registry: Option<&RegistrySession>, hooks: Option<&HookSnapshot>) -> bool {
    match (registry, hooks) {
        (Some(entry), Some(hooks)) => hooks.belongs_to(
            &entry.session_id,
            entry.pid,
            entry
                .extra
                .get("procStart")
                .and_then(serde_json::Value::as_str),
        ),
        _ => false,
    }
}
