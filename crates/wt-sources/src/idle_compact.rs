//! Asking idle Claude Code sessions to compact while they stay open, when
//! `[harness] compact_idle` is on: what Claude Code's own idle compaction
//! does about 54 minutes after a conversation last ran, for the sessions it
//! leaves out (`wt_core::compact_close::IDLE_COMPACT_AFTER_MS`).
//!
//! Every live session is covered: worktree rows in any block, the manager,
//! `wt` and `dotfiles`. A session is tried when the board shows it idle by
//! `C`'s rule (a terminal may be attached) with its last activity old enough,
//! and the host decides under the session's locks, from the conversation
//! itself, whether it is worth it now. One session is tried a minute. A
//! session asked, or found not worth it, is left until it runs again.

use std::collections::{BTreeSet, HashMap};

use wt_board::{Board, SessionSelection};
use wt_core::compact_close::{IDLE_COMPACT_AFTER_MS, IDLE_COMPACT_MS};
use wt_harness::IdleCompactOutcome;

use crate::update_restart::{Process, idle_sessions_by};

/// The least time between two tries.
const SPACING_MS: i64 = 60_000;
/// The board's last activity can be a little later than the conversation's
/// last request, which is what the host measures from.
const ACTIVITY_SLACK_MS: i64 = 5 * 60_000;

/// The session to ask now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Due {
    key: Process,
    /// The row's slug, `manager`, `wt` or `dotfiles`: the feed line's source.
    source: String,
    pub selection: SessionSelection,
    /// Its last activity as the board showed it.
    active_ms: Option<i64>,
}

#[derive(Default)]
pub(crate) struct IdleCompactions {
    /// Sessions asked, or found not worth asking, and the last activity
    /// they showed then: left alone until that changes.
    settled: HashMap<Process, Option<i64>>,
    tried_at_ms: Option<i64>,
    /// When each session was last tried, so one that is kept or early each
    /// time does not hold the others back.
    tried: HashMap<Process, i64>,
    /// The error last logged for a session, so a lasting one is told once.
    failing: HashMap<Process, String>,
}

impl IdleCompactions {
    /// `None` when the setting is off.
    pub(crate) fn new(on: bool) -> Option<Self> {
        on.then(Self::default)
    }

    /// The session to ask now, if any: the one tried longest ago among those
    /// whose last activity is old enough and not yet an hour old. Nothing
    /// is tried while `paused`, or within a minute of the last try.
    pub(crate) fn pass(
        &mut self,
        board: &Board,
        occupied: &BTreeSet<String>,
        paused: bool,
        now_ms: i64,
    ) -> Option<Due> {
        let idle = idle_sessions_by(
            board,
            occupied,
            now_ms,
            true,
            wt_core::SessionState::compact_kept,
        );
        self.failing
            .retain(|key, _| idle.iter().any(|(idle, ..)| idle == key));
        self.tried
            .retain(|key, _| idle.iter().any(|(idle, ..)| idle == key));
        if paused || self.tried_at_ms.is_some_and(|at| now_ms - at < SPACING_MS) {
            return None;
        }
        let (key, source, entry) = idle
            .into_iter()
            .filter(|(key, _, entry)| self.settled.get(key) != Some(&entry.last_active_ms))
            .filter(|(_, _, entry)| {
                entry.last_active_ms.is_none_or(|at| {
                    let age = now_ms.saturating_sub(at);
                    (IDLE_COMPACT_AFTER_MS - ACTIVITY_SLACK_MS..IDLE_COMPACT_MS).contains(&age)
                })
            })
            .min_by_key(|(key, ..)| self.tried.get(key).copied().unwrap_or(i64::MIN))?;
        self.tried_at_ms = Some(now_ms);
        self.tried.insert(key.clone(), now_ms);
        Some(Due {
            key,
            source,
            selection: entry.selection.clone(),
            active_ms: entry.last_active_ms,
        })
    }

    /// Record what one try did: a compaction on the activity feed, a
    /// session not worth it in the log, an error once while it lasts.
    pub(crate) fn finish(&mut self, due: Due, outcome: Result<IdleCompactOutcome, String>) {
        let Due {
            key,
            source,
            active_ms,
            ..
        } = due;
        match outcome {
            Ok(IdleCompactOutcome::Asked {
                context_tokens,
                cache_age_ms,
            }) => {
                self.failing.remove(&key);
                self.settled.insert(key, active_ms);
                tracing::info!(
                    event_channel = "activity",
                    event_source = %source,
                    event_text = %format!(
                        "asked Claude Code to compact the idle conversation ({}K tokens, last ran {}m ago)",
                        context_tokens / 1000,
                        cache_age_ms / 60_000
                    ),
                    "asked an idle session to compact"
                );
            }
            Ok(IdleCompactOutcome::Settled(why)) => {
                tracing::info!(%source, %why, "idle session not compacted");
                self.settled.insert(key, active_ms);
            }
            Ok(IdleCompactOutcome::Early) => {}
            Ok(IdleCompactOutcome::Kept(why)) => {
                tracing::debug!(%source, %why, "idle session not compacted yet");
            }
            Ok(IdleCompactOutcome::Gone) => {
                self.settled.remove(&key);
            }
            Err(error) => {
                if self.failing.get(&key) != Some(&error) {
                    tracing::warn!(%source, %error, "cannot compact an idle session; trying again");
                    self.failing.insert(key, error);
                }
            }
        }
    }
}

/// Ask one session through the host, which checks it again under its locks.
pub(crate) async fn compact(
    context: wt_app_core::context::AppContext,
    due: Due,
) -> (Due, Result<IdleCompactOutcome, String>) {
    let outcome = wt_app_core::harness::compact_idle_session(&context, &due.selection)
        .await
        .map_err(|error| format!("{error:#}"));
    (due, outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_restart::tests::board;

    const MINUTE: i64 = 60_000;
    const NOW: i64 = 1_000 * MINUTE;

    /// `board` with every session last active `minutes` ago.
    fn idle_for(minutes: i64) -> Board {
        let mut board = board();
        for entry in board.session_menus.values_mut().flatten() {
            entry.last_active_ms = Some(NOW - minutes * MINUTE);
        }
        board
    }

    #[test]
    fn a_session_is_tried_late_in_its_hour_and_left_once_settled() {
        let none = BTreeSet::new();
        let mut sweep = IdleCompactions::new(true).unwrap();
        assert!(IdleCompactions::new(false).is_none());
        // Too recent, and past the hour: the host is not asked.
        assert_eq!(sweep.pass(&idle_for(20), &none, false, NOW), None);
        assert_eq!(sweep.pass(&idle_for(61), &none, false, NOW), None);
        let board = idle_for(42);
        assert_eq!(sweep.pass(&board, &none, true, NOW), None, "paused");
        let first = sweep.pass(&board, &none, false, NOW).unwrap();
        assert_eq!(
            sweep.pass(&board, &none, false, NOW + MINUTE / 2),
            None,
            "one try a minute"
        );
        sweep.finish(
            first.clone(),
            Ok(IdleCompactOutcome::Asked {
                context_tokens: 200_000,
                cache_age_ms: 42 * MINUTE,
            }),
        );
        // The other session is next; the one asked is left alone.
        let second = sweep.pass(&board, &none, false, NOW + MINUTE).unwrap();
        assert_ne!(second.source, first.source);
        sweep.finish(second, Ok(IdleCompactOutcome::Early));
        let again = sweep.pass(&board, &none, false, NOW + 2 * MINUTE).unwrap();
        assert_ne!(again.source, first.source, "too early is tried again");
        sweep.finish(again, Ok(IdleCompactOutcome::Settled("small".into())));
        assert_eq!(sweep.pass(&board, &none, false, NOW + 3 * MINUTE), None);
        // It ran again since: both are open to a try once more.
        let mut later = idle_for(41);
        for entry in later.session_menus.values_mut().flatten() {
            entry.last_active_ms = Some(NOW + 60 * MINUTE);
        }
        assert!(
            sweep
                .pass(&later, &none, false, NOW + 102 * MINUTE)
                .is_some()
        );
    }

    #[test]
    fn an_attached_session_and_a_landed_row_are_covered() {
        let none = BTreeSet::new();
        let mut board = idle_for(45);
        for entry in board.session_menus.values_mut().flatten() {
            entry.attached = true;
        }
        let mut sweep = IdleCompactions::new(true).unwrap();
        assert!(sweep.pass(&board, &none, false, NOW).is_some());
        // An automation about the row holds it, as it holds a restart.
        let busy = BTreeSet::from(["one".to_owned(), "manager".to_owned()]);
        let mut sweep = IdleCompactions::new(true).unwrap();
        assert_eq!(sweep.pass(&board, &busy, false, NOW), None);
    }
}
