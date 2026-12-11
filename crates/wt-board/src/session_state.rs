//! Words and legacy readings for `wt_core::SessionState`, so every
//! surface (list colour, details pane, pickers, `C` and `S`) reads one
//! typed state and says the same thing about it.

use wt_core::SessionState;
use wt_core::session_state::{
    Activity, AskKind, Attention, ErrorKind, Pending, PendingUnknown, PendingWork, StateSource,
    UnknownWhy, WorkKind,
};

/// A state from the legacy words an older host sends, read by
/// `SessionState::from_legacy_word` as the harness reads its own.
/// `live_status` is whether the word came from the live process's own
/// status; `live` whether the process runs at all, which only a view
/// knows: without it there is nothing to read but that it is gone.
pub fn legacy(state: Option<&str>, live_status: bool, live: bool, queued: u32) -> SessionState {
    let word = state.map(str::to_ascii_lowercase);
    let known = matches!(
        word.as_deref(),
        Some("working" | "asking" | "polling" | "waiting" | "idle" | "abandoned")
    );
    let mut state = match word.as_deref() {
        Some(word) if known => SessionState::from_legacy_word(word, live_status),
        // The view says the process is gone; no word says how it ended.
        _ if !live => SessionState::from_legacy_word("idle", live_status),
        Some(word) => SessionState::from_legacy_word(word, live_status),
        None => SessionState {
            activity: Activity::Unknown {
                why: UnknownWhy::NotRead,
            },
            pending: Pending::Unknown {
                why: PendingUnknown::NotRead,
            },
            attention: Attention::default(),
            source: StateSource::Restored,
            as_of: None,
        },
    };
    state.attention.queued = queued;
    state
}

/// One state per list colour, with what it means, for the help legend.
pub fn legend() -> Vec<(SessionState, &'static str)> {
    let live = |activity, pending| SessionState {
        activity,
        pending,
        attention: Attention::default(),
        source: StateSource::Live,
        as_of: None,
    };
    vec![
        (
            live(
                Activity::Working {
                    work: WorkKind::Turn,
                },
                Pending::NONE,
            ),
            "working",
        ),
        (
            live(
                Activity::Working {
                    work: WorkKind::Compacting,
                },
                Pending::NONE,
            ),
            "compacting its conversation",
        ),
        (
            live(
                Activity::AwaitingUser {
                    ask: AskKind::Dialog,
                },
                Pending::NONE,
            ),
            "needs you: a question or approval",
        ),
        (
            live(
                Activity::Finished,
                Pending::Known(PendingWork {
                    shells: 1,
                    ..PendingWork::NONE
                }),
            ),
            "will wake by itself: background, scheduled",
        ),
        (
            live(Activity::Finished, Pending::NONE),
            "finished: your turn",
        ),
        (
            live(
                Activity::Errored {
                    error: ErrorKind::Other,
                },
                Pending::NONE,
            ),
            "stopped: an error or rate limit",
        ),
        (
            live(
                Activity::Unknown {
                    why: UnknownWhy::Unproven,
                },
                Pending::NONE,
            ),
            "not known yet: starting, unknown, or may have work pending",
        ),
        (
            live(Activity::Exited { mid_turn: true }, Pending::NONE),
            "exited mid-turn",
        ),
        (
            live(Activity::Exited { mid_turn: false }, Pending::NONE),
            "not running",
        ),
    ]
}

/// [`words`], for a session whose process is running: a state wt cannot
/// read says the session is live and why the rest is not known, as
/// `live · conversation not identified`.
pub fn words_live(state: &SessionState, live: bool, now_ms: Option<i64>) -> String {
    let Activity::Unknown { why } = &state.activity else {
        return words(state, now_ms);
    };
    if !live {
        return words(state, now_ms);
    }
    let reason = match (why, &state.pending) {
        (
            _,
            Pending::Unknown {
                why: PendingUnknown::NoHooks,
            },
        ) => "launched without wt's hooks",
        (UnknownWhy::NotRead, _) => "state not known yet",
        (UnknownWhy::Unproven, _) => "conversation not identified",
        (UnknownWhy::Unrecognized, _) => "status not recognized",
        (UnknownWhy::Unsupported, _) => "state not reported",
        (UnknownWhy::Ambiguous, _) => "the evidence disagrees",
    };
    format!("live · {reason}")
}

/// An OpenCode session's typed state with what the board read of its
/// input prompt (`asking`: a prompt waits on you; `unknown`: the prompt
/// was not read), so the typed state says what the slot word says.
pub fn with_input_word(mut state: SessionState, word: &str) -> SessionState {
    match word {
        "asking" => {
            state.activity = Activity::AwaitingUser {
                ask: AskKind::Dialog,
            };
        }
        "unknown" => {
            state.activity = Activity::Unknown {
                why: UnknownWhy::NotRead,
            };
            state.pending = Pending::Unknown {
                why: PendingUnknown::NotRead,
            };
        }
        _ => {}
    }
    state
}

/// Why a finished turn may still have work that starts another.
pub fn pending_unknown_words(why: PendingUnknown) -> &'static str {
    why.words()
}

fn plural(count: u32, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// `in 12m`, `in 2h5m`, or `now` within a minute.
fn from_now(at_ms: i64, now_ms: i64) -> String {
    if at_ms - now_ms < 60_000 {
        "now".into()
    } else {
        format!("in {}", wt_core::countdown(at_ms - now_ms))
    }
}

/// `12m ago`.
fn ago(at_ms: i64, now_ms: i64) -> String {
    format!("{} ago", wt_core::age(now_ms - at_ms))
}

/// What runs or is scheduled: `1 background command · next wake in 12m`.
pub fn pending_words(work: &PendingWork, now_ms: Option<i64>) -> String {
    let mut parts = Vec::new();
    if work.shells > 0 {
        parts.push(plural(
            work.shells,
            "background command",
            "background commands",
        ));
    }
    if work.agents > 0 {
        parts.push(plural(
            work.agents,
            "background subagent",
            "background subagents",
        ));
    }
    if work.monitors > 0 {
        parts.push(plural(work.monitors, "background task", "background tasks"));
    }
    if !work.wakes.is_empty() {
        let loops = work.wakes.iter().filter(|wake| wake.recurring).count();
        let what = match (loops, work.wakes.len()) {
            (0, 1) => "scheduled wake".to_owned(),
            (0, many) => format!("{many} scheduled wakes"),
            (_, 1) => "scheduled loop".to_owned(),
            (_, many) => format!("{many} scheduled wakes and loops"),
        };
        parts.push(
            match (
                work.wakes.iter().filter_map(|wake| wake.next_at).min(),
                now_ms,
            ) {
                (Some(next), Some(now)) => format!("{what}, next {}", from_now(next, now)),
                _ => what,
            },
        );
    }
    if let Some(at) = work.resume_at {
        parts.push(match now_ms {
            Some(now) => format!("resumes {}", from_now(at, now)),
            None => "resumes by itself".to_owned(),
        });
    }
    parts.join(" · ")
}

fn error_words(error: ErrorKind) -> &'static str {
    match error {
        ErrorKind::RateLimit => "rate limit",
        ErrorKind::Authentication => "authentication failed",
        ErrorKind::Billing => "billing",
        ErrorKind::Server => "server error",
        ErrorKind::ModelNotFound => "model not found",
        ErrorKind::Other => "error",
    }
}

/// The state in words for the details pane and the session picker:
/// `running Bash`, `compacting`, `waiting on an approval: Write`,
/// `finished · 1 background command · next wake in 12m`,
/// `stopped: rate limit · resumes in 40m`,
/// `state unknown: launched without wt's hooks`. Evidence that is not the
/// live process's own status says how old it is. Without `now_ms` (a
/// menu, built from the board alone) times are left out.
pub fn words(state: &SessionState, now_ms: Option<i64>) -> String {
    let mut text = match &state.activity {
        Activity::Working {
            work: WorkKind::Compacting,
        } if state.attention.closing => "compacting, then closing".to_owned(),
        Activity::Working { .. } | Activity::Finished if state.attention.closing => {
            "closing after compaction".to_owned()
        }
        Activity::Starting => "starting".to_owned(),
        Activity::Working { work } => match work {
            WorkKind::Turn => "working".to_owned(),
            WorkKind::Command { tool: Some(tool) } => format!("running {tool}"),
            WorkKind::Command { tool: None } => "running a command".to_owned(),
            WorkKind::Subagent => "running a subagent".to_owned(),
            WorkKind::Compacting => "compacting".to_owned(),
        },
        Activity::AwaitingUser { ask } => match ask {
            AskKind::Permission { tool: Some(tool) } => format!("waiting on an approval: {tool}"),
            AskKind::Permission { tool: None } => "waiting on an approval".to_owned(),
            AskKind::Question => "waiting on a question".to_owned(),
            AskKind::Plan => "waiting on a plan approval".to_owned(),
            AskKind::Dialog => "waiting on you".to_owned(),
        },
        Activity::Finished => match &state.pending {
            Pending::Known(work) if !work.is_empty() => {
                format!("finished · {}", pending_words(work, now_ms))
            }
            Pending::Known(_) => "finished".to_owned(),
            Pending::Unknown { why } => format!("finished · {}", pending_unknown_words(*why)),
        },
        Activity::Errored { error } => {
            let mut text = format!("stopped: {}", error_words(*error));
            if let Pending::Known(PendingWork {
                resume_at: Some(at),
                ..
            }) = &state.pending
            {
                text.push_str(&match now_ms {
                    Some(now) => format!(" · resumes {}", from_now(*at, now)),
                    None => " · resumes by itself".to_owned(),
                });
            }
            text
        }
        Activity::Unknown { why } => match (why, &state.pending) {
            (
                _,
                Pending::Unknown {
                    why: PendingUnknown::NoHooks,
                },
            ) => "state unknown: launched without wt's hooks".to_owned(),
            (UnknownWhy::NotRead, _) => "state not read yet".to_owned(),
            (UnknownWhy::Unrecognized, _) => "state unknown: status not recognized".to_owned(),
            (UnknownWhy::Unsupported, _) => "state unknown: not reported".to_owned(),
            (UnknownWhy::Ambiguous, _) => "state unknown: the evidence disagrees".to_owned(),
            (UnknownWhy::Unproven, _) => "state unknown".to_owned(),
        },
        Activity::Exited { mid_turn: true } => "exited mid-turn".to_owned(),
        Activity::Exited { mid_turn: false } => "not running".to_owned(),
    };
    if matches!(
        state.source,
        StateSource::Transcript | StateSource::Restored
    ) && !matches!(state.activity, Activity::Unknown { .. })
        && let Some(at) = state.as_of
        && let Some(now) = now_ms
    {
        text.push_str(&format!(" · as of {}", ago(at, now)));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_core::session_state::Wake;

    const NOW: i64 = 1_800_000_000_000;

    fn state(activity: Activity, pending: Pending) -> SessionState {
        SessionState {
            activity,
            pending,
            attention: Attention::default(),
            source: StateSource::Live,
            as_of: None,
        }
    }

    #[test]
    fn every_state_has_words() {
        let work = |work| Activity::Working { work };
        let closing = |activity| {
            let mut state = state(activity, Pending::NONE);
            state.attention.closing = true;
            state
        };
        let ask = |ask| Activity::AwaitingUser { ask };
        let cases = [
            (state(Activity::Starting, Pending::NONE), "starting"),
            (state(work(WorkKind::Turn), Pending::NONE), "working"),
            (
                state(
                    work(WorkKind::Command {
                        tool: Some("Bash".into()),
                    }),
                    Pending::NONE,
                ),
                "running Bash",
            ),
            (
                state(work(WorkKind::Subagent), Pending::NONE),
                "running a subagent",
            ),
            (
                state(work(WorkKind::Compacting), Pending::NONE),
                "compacting",
            ),
            (
                closing(work(WorkKind::Compacting)),
                "compacting, then closing",
            ),
            (closing(Activity::Finished), "closing after compaction"),
            (
                state(
                    ask(AskKind::Permission {
                        tool: Some("Write".into()),
                    }),
                    Pending::NONE,
                ),
                "waiting on an approval: Write",
            ),
            (
                state(ask(AskKind::Question), Pending::NONE),
                "waiting on a question",
            ),
            (
                state(ask(AskKind::Plan), Pending::NONE),
                "waiting on a plan approval",
            ),
            (state(Activity::Finished, Pending::NONE), "finished"),
            (
                state(
                    Activity::Finished,
                    Pending::Known(PendingWork {
                        shells: 1,
                        wakes: vec![Wake {
                            next_at: Some(NOW + 12 * 60_000),
                            recurring: false,
                        }],
                        ..PendingWork::NONE
                    }),
                ),
                "finished · 1 background command · scheduled wake, next in 12m",
            ),
            (
                state(
                    Activity::Finished,
                    Pending::Unknown {
                        why: PendingUnknown::NoHooks,
                    },
                ),
                "finished · may have a scheduled wake (launched without wt's hooks)",
            ),
            (
                state(
                    Activity::Errored {
                        error: ErrorKind::RateLimit,
                    },
                    Pending::Known(PendingWork {
                        resume_at: Some(NOW + 40 * 60_000),
                        ..PendingWork::NONE
                    }),
                ),
                "stopped: rate limit · resumes in 40m",
            ),
            (
                state(
                    Activity::Unknown {
                        why: UnknownWhy::Unproven,
                    },
                    Pending::Unknown {
                        why: PendingUnknown::NoHooks,
                    },
                ),
                "state unknown: launched without wt's hooks",
            ),
            (
                state(Activity::Exited { mid_turn: true }, Pending::NONE),
                "exited mid-turn",
            ),
            (
                state(Activity::Exited { mid_turn: false }, Pending::NONE),
                "not running",
            ),
        ];
        for (state, expected) in cases {
            assert_eq!(words(&state, Some(NOW)), expected, "{state:?}");
        }
        // A transcript reading says how old it is.
        let mut read = state(Activity::Finished, Pending::NONE);
        read.source = StateSource::Transcript;
        read.as_of = Some(NOW - 5 * 60_000);
        assert_eq!(words(&read, Some(NOW)), "finished · as of 5m ago");
        assert_eq!(words(&read, None), "finished");
    }

    #[test]
    fn a_running_session_wt_cannot_read_says_it_is_live() {
        let unknown = |why| SessionState {
            activity: Activity::Unknown { why },
            ..legacy(Some("working"), true, true, 0)
        };
        assert_eq!(
            words_live(&unknown(UnknownWhy::Unproven), true, None),
            "live · conversation not identified"
        );
        assert_eq!(
            words_live(&unknown(UnknownWhy::NotRead), true, None),
            "live · state not known yet"
        );
        assert_eq!(
            words_live(&unknown(UnknownWhy::NotRead), false, None),
            "state not read yet"
        );
        let working = legacy(Some("working"), true, true, 0);
        assert_eq!(words_live(&working, true, None), "working");
    }

    #[test]
    fn an_opencode_prompt_read_by_the_board_is_awaiting_the_user() {
        let working = legacy(Some("working"), true, true, 0);
        assert_eq!(
            with_input_word(working.clone(), "asking").list_state(),
            wt_core::session_state::ListState::AwaitingUser
        );
        assert_eq!(
            with_input_word(working.clone(), "unknown").list_state(),
            wt_core::session_state::ListState::Unknown
        );
        assert_eq!(with_input_word(working.clone(), "working"), working);
    }

    #[test]
    fn legacy_words_read_as_the_harness_shim_does() {
        // Polling is the background shell after a turn, not a foreground
        // command.
        let polling = legacy(Some("Polling"), true, true, 0);
        assert_eq!(
            polling.list_state(),
            wt_core::session_state::ListState::Pending
        );
        assert!(!polling.closable());
        assert!(legacy(Some("waiting"), true, true, 0).closable());
        assert!(!legacy(Some("waiting"), false, true, 0).closable());
        assert!(!legacy(Some("asking"), true, true, 0).closable());
        assert_eq!(
            legacy(None, false, false, 0).activity,
            Activity::Exited { mid_turn: false }
        );
        assert_eq!(legacy(Some("working"), true, true, 2).attention.queued, 2);
    }
}
