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

/// Whether a `busy` registry entry is Claude Code switching conversations
/// (`/clear`, `/resume`) rather than working: it stamps `busy` as the
/// switch begins, ends the old conversation, renames the entry and stamps
/// `idle`, all with no prompt. The ended conversation's snapshot
/// (`current` while the entry still names it, else `ended`, the one the
/// process's pid link names) shows that end at or after the `busy` stamp.
pub fn switching_conversation(
    entry: &RegistrySession,
    current: Option<&HookSnapshot>,
    ended: Option<&HookSnapshot>,
) -> bool {
    let Some(busy_at) = status_time(entry) else {
        return false;
    };
    let ended_since = |snapshot: &HookSnapshot| {
        snapshot.pid == entry.pid && snapshot.ended.is_some() && snapshot.at >= busy_at
    };
    let current = current.filter(|snapshot| snapshot.pid == entry.pid);
    // No prompt in the new conversation since the stamp.
    let unprompted =
        current.is_none_or(|current| current.turn_since.is_none_or(|since| since < busy_at));
    entry.status == RegistryStatus::Busy
        && (current.is_some_and(ended_since)
            || (unprompted
                && ended.is_some_and(|ended| {
                    ended.session_id != entry.session_id && ended_since(ended)
                })))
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
    status_at: Option<i64>,
    tail: &SessionTail,
) -> Pending {
    match hooks {
        // The registry changed well after the last recorded event, with no
        // turn open: an event the recorder missed (it stopped running, or
        // timed out) may have changed what is pending.
        Some(hooks)
            if !hooks.turn_open
                && status_at.is_some_and(|at| at > hooks.at.saturating_add(STALE_SNAPSHOT_MS)) =>
        {
            Pending::Unknown {
                why: PendingUnknown::NotObserved,
            }
        }
        Some(hooks) => match &hooks.pending {
            Some(pending) => {
                let interrupted = interrupted(hooks, status, status_at);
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

/// How long after the last recorded event a registry change may come and
/// still follow from it: every turn-ending change in the lab followed its
/// `Stop`, `StopFailure` or `SessionStart` within about 200 ms.
const STALE_SNAPSHOT_MS: i64 = 3_000;

/// A turn the snapshot holds open ended without a `Stop` (Esc): the
/// registry went idle after the turn started. Before the registry first
/// turns busy (about 50 to 100 ms after the prompt) it is a turn that just
/// started, not an interrupted one.
fn interrupted(hooks: &HookSnapshot, status: RegistryStatus, status_at: Option<i64>) -> bool {
    hooks.turn_open
        && matches!(status, RegistryStatus::Idle | RegistryStatus::Shell)
        && matches!((status_at, hooks.turn_since), (Some(at), Some(since)) if at > since)
}

/// Errors that end a turn for good: anything else (a rate limit that
/// auto-continues when it resets, a server error, one not known) may be
/// retried by itself.
fn terminal(error: ErrorKind) -> bool {
    matches!(
        error,
        ErrorKind::Authentication | ErrorKind::Billing | ErrorKind::ModelNotFound
    )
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
    // A file left by a killed process whose pid another process took: what
    // it says is not that process's.
    if super::registry::proc_start_mismatch(entry) {
        return SessionState {
            activity: Activity::Unknown {
                why: UnknownWhy::Unproven,
            },
            pending: Pending::Unknown {
                why: PendingUnknown::NotRead,
            },
            attention,
            source: StateSource::Live,
            as_of: status_time(entry),
        };
    }
    let hooks = hooks.filter(|hooks| hooks.belongs_to(&entry.session_id, entry.pid, proc_start));
    let status_at = status_time(entry);
    let pending = hook_pending(hooks, entry.status, status_at, tail);
    let error = hooks
        .and_then(|hooks| hooks.last_error.as_deref())
        .or(tail.api_error.as_deref())
        .map(error_kind);
    let just_started = hooks.is_some_and(|hooks| {
        hooks.turn_open
            && matches!(entry.status, RegistryStatus::Idle | RegistryStatus::Shell)
            && !interrupted(hooks, entry.status, status_at)
    });
    let activity = match entry.status {
        // The prompt was submitted and the registry has not caught up.
        RegistryStatus::Idle | RegistryStatus::Shell if just_started => Activity::Working {
            work: WorkKind::Turn,
        },
        RegistryStatus::Busy => Activity::Working {
            work: match hooks {
                Some(hooks)
                    if hooks.compacting_now(tail.last_assistant_ms, tail.precomputed_ms) =>
                {
                    WorkKind::Compacting
                }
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
    // A turn that stopped on an error that may be retried by itself will
    // start again without anyone typing.
    let pending = match &activity {
        Activity::Errored { error } if !terminal(*error) => Pending::Unknown {
            why: PendingUnknown::AutoResume,
        },
        _ => pending,
    };
    SessionState {
        activity,
        pending,
        attention,
        source: StateSource::Live,
        as_of: status_time(entry),
    }
}

/// How long after its start a hookless session with no transcript is taken
/// to be one nobody prompted yet: the registry restamps its status on every
/// change, so it cannot show that the status never changed, and only a very
/// young session is safely unprompted.
const UNPROMPTED_WINDOW_MS: i64 = 60 * 1000;

/// What a session launched without wt's hooks may have scheduled, from its
/// live conversation's transcript.
/// - Without hooks nothing links the conversations a process held before a
///   `/clear` or `/resume`, and their crons may survive: a process whose
///   live conversation is not the one wt launched it on (`launched`) may
///   have pending work nothing shows.
/// - No transcript proves nothing, unless the lookup read every project
///   directory, the session is less than a minute old, its registry says
///   idle, and the checkout keeps no durable scheduled tasks a start could
///   restore: Claude Code writes no transcript before the first prompt.
pub fn hookless_scheduling(
    entry: &RegistrySession,
    launched: &str,
    transcript: &super::identity::TranscriptLookup,
    now: i64,
) -> SchedulingScan {
    use super::identity::TranscriptLookup;
    if entry.session_id != launched {
        return SchedulingScan::Unreadable;
    }
    match transcript {
        TranscriptLookup::Found(path) => scan_scheduling(path),
        TranscriptLookup::Missing if never_prompted(entry, now) => SchedulingScan::Absent,
        TranscriptLookup::Missing | TranscriptLookup::Incomplete => SchedulingScan::Unreadable,
    }
}

fn never_prompted(entry: &RegistrySession, now: i64) -> bool {
    entry.status == RegistryStatus::Idle
        && entry.started_at > 0
        && now >= entry.started_at
        && now - entry.started_at <= UNPROMPTED_WINDOW_MS
        && super::hooks::scheduled_tasks_empty(std::path::Path::new(&entry.cwd))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A hookless session with no transcript is closable only on positive
    /// evidence that nobody prompted it: every project directory read, a
    /// session under a minute old, idle, no durable scheduled tasks, and on
    /// the conversation wt launched it on.
    #[test]
    fn a_never_prompted_hookless_session_has_nothing_scheduled() {
        use super::super::identity::TranscriptLookup::{Incomplete, Missing};
        let dir = tempfile::tempdir().unwrap();
        let entry = RegistrySession {
            pid: 1,
            session_id: "s".into(),
            cwd: dir.path().to_string_lossy().into_owned(),
            name: None,
            status: RegistryStatus::Idle,
            waiting_for: None,
            kind: "interactive".into(),
            entrypoint: "cli".into(),
            started_at: 1_000,
            updated_at: 1_000,
            extra: Default::default(),
        };
        assert_eq!(
            hookless_scheduling(&entry, "s", &Missing, 5_000),
            SchedulingScan::Absent
        );
        // A capped search proves no absence.
        assert_eq!(
            hookless_scheduling(&entry, "s", &Incomplete, 5_000),
            SchedulingScan::Unreadable
        );
        // Older than a minute: it may have been prompted and the lookup
        // missed its transcript.
        assert_eq!(
            hookless_scheduling(&entry, "s", &Missing, 120_000),
            SchedulingScan::Unreadable
        );
        // After a /clear the crons of the conversation before may survive.
        assert_eq!(
            hookless_scheduling(&entry, "other", &Missing, 5_000),
            SchedulingScan::Unreadable
        );
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(
            dir.path().join(".claude/scheduled_tasks.json"),
            r#"[{"cron": "0 9 * * *"}]"#,
        )
        .unwrap();
        assert_eq!(
            hookless_scheduling(&entry, "s", &Missing, 5_000),
            SchedulingScan::Unreadable
        );
    }

    /// A registry entry whose recorded start disagrees with the live
    /// process at its pid is not that process's: unknown, kept by `C` and
    /// `S`, though finding and messaging the slot still list it.
    #[test]
    fn a_reused_pid_reads_unknown() {
        let entry = RegistrySession {
            pid: std::process::id(),
            session_id: "s".into(),
            cwd: "/tmp".into(),
            name: None,
            status: RegistryStatus::Idle,
            waiting_for: None,
            kind: "interactive".into(),
            entrypoint: "cli".into(),
            started_at: 1,
            updated_at: 1,
            extra: [("procStart".to_owned(), "Mon Jan  1 00:00:00 2001".into())].into(),
        };
        let mut tail = SessionTail::empty(None);
        tail.scheduling = Some(SchedulingScan::Absent);
        let state = classify(Some(&entry), None, true, &tail);
        assert_eq!(
            state.activity,
            Activity::Unknown {
                why: UnknownWhy::Unproven
            }
        );
        assert!(!state.closable() && !state.restackable());
    }
}
