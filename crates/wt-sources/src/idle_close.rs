//! Closing the idle agent sessions of Landed rows on their own, when
//! `[harness] close_idle_landed_after` is set. `wt wake` and `wt wait`
//! start a closed session again when they fire, so a landed row's idle
//! session only holds resources and keeps its harness from updating.
//!
//! The rule is `C`'s (`wt_board::idle_sessions`), over exactly the rows the
//! board draws in the Landed block, and each close is the host's own idle
//! close, which reads the session again under its locks and keeps one that
//! changed since the board showed it. A session closes only once it has been
//! seen idle without a break for the configured time, and never while an
//! automation for its row is queued or running or a wake on the row comes
//! due within that time: closing it then would only start it again.

use std::collections::{BTreeSet, HashMap};

use wt_app_core::{context::AppContext, harness::IdleClose};
use wt_board::{Board, BoardRow, IdleSession};
use wt_core::{HarnessId, watch::Delay};

/// How often closes are tried. Idleness is observed on every pass, so a turn
/// between two tries still restarts the clock.
const SWEEP_EVERY_MS: i64 = 60_000;

/// One running session as the board showed it. A new process in the slot,
/// or another conversation in it, is another session and starts the clock
/// again.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SessionKey {
    row: String,
    harness: HarnessId,
    slot: Option<(String, i64)>,
    conversation: Option<String>,
}

impl SessionKey {
    fn of(session: &IdleSession) -> Self {
        let selection = &session.selection;
        Self {
            row: selection.key.clone().unwrap_or_default(),
            harness: selection.harness,
            slot: selection
                .live_slot
                .as_ref()
                .map(|slot| (slot.id.clone(), slot.created_at)),
            conversation: selection.session_id.clone(),
        }
    }
}

/// A session to close now, and the row it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Due {
    pub slug: String,
    pub session: IdleSession,
    /// How long it has been idle, for the line its close writes.
    pub after: Delay,
}

/// What became of one close.
pub(crate) struct Closed {
    key: SessionKey,
    slug: String,
    harness: HarnessId,
    outcome: Result<IdleClose, String>,
}

pub(crate) struct LandedIdleClose {
    after: Delay,
    /// When each session now idle was first seen idle without a break.
    idle_since: HashMap<SessionKey, i64>,
    tried_at_ms: Option<i64>,
    /// The error last logged for a session, so a lasting one is told once.
    failing: HashMap<SessionKey, String>,
}

impl LandedIdleClose {
    /// `None` when the setting is off.
    pub(crate) fn new(after: Option<Delay>) -> Option<Self> {
        Some(Self {
            after: after?,
            idle_since: HashMap::new(),
            tried_at_ms: None,
            failing: HashMap::new(),
        })
    }

    /// Note which Landed sessions are idle on `board` now, and return the
    /// ones to close: idle for the whole configured time, on a row no
    /// automation is about (`occupied`), that is not paused and has no wake
    /// coming due within that time. Nothing closes while automations are
    /// paused everywhere, or within a minute of the last try.
    pub(crate) fn pass(
        &mut self,
        board: &Board,
        occupied: &BTreeSet<String>,
        paused: bool,
        now_ms: i64,
    ) -> Vec<Due> {
        let landed = board
            .rows
            .iter()
            .filter(|row| crate::board_layout::in_landed_block(row) && row.removal.is_none());
        let idle = wt_board::idle_sessions(board, landed);
        let previous = std::mem::take(&mut self.idle_since);
        let mut ready = Vec::new();
        for (row, session) in idle {
            let key = SessionKey::of(&session);
            let since = previous.get(&key).copied().unwrap_or(now_ms);
            self.idle_since.insert(key, since);
            if now_ms.saturating_sub(since) >= self.after.as_ms() {
                ready.push((row, session));
            }
        }
        self.failing
            .retain(|key, _| self.idle_since.contains_key(key));
        if paused
            || self
                .tried_at_ms
                .is_some_and(|at| now_ms - at < SWEEP_EVERY_MS)
        {
            return Vec::new();
        }
        self.tried_at_ms = Some(now_ms);
        let horizon = now_ms.saturating_add(self.after.as_ms());
        ready
            .into_iter()
            .filter(|(row, _)| {
                !row.automations_paused
                    && !board.automations_pause.holds(&row.slug, now_ms)
                    && !occupied.contains(&row.slug)
                    && !wakes_before(row, horizon)
            })
            .map(|(row, session)| Due {
                slug: row.slug.clone(),
                session,
                after: self.after,
            })
            .collect()
    }

    /// Log what the closes did: a close on the activity feed, a session
    /// kept or gone only in the log, an error once while it lasts.
    pub(crate) fn finish(&mut self, closed: Vec<Closed>) {
        for Closed {
            key,
            slug,
            harness,
            outcome,
        } in closed
        {
            match outcome {
                Ok(IdleClose::Closed(_)) => {
                    self.idle_since.remove(&key);
                    self.failing.remove(&key);
                    tracing::info!(
                        event_channel = "activity",
                        event_source = %slug,
                        event_text = %format!(
                            "closed the {} session after {} idle in Landed",
                            wt_board::harness_label(harness),
                            self.after
                        ),
                        "closed an idle Landed session"
                    );
                }
                Ok(IdleClose::Gone) => {
                    self.idle_since.remove(&key);
                }
                // Its close writes the feed line when the compaction ends;
                // until then the board keeps it out of the next pass.
                Ok(IdleClose::Compacting) => {
                    self.idle_since.remove(&key);
                    self.failing.remove(&key);
                    tracing::debug!(%slug, "compacting an idle Landed session before closing it");
                }
                Ok(IdleClose::Kept(why)) => {
                    tracing::debug!(%slug, %why, "kept an idle Landed session");
                }
                Err(error) => {
                    if self.failing.get(&key) != Some(&error) {
                        tracing::warn!(%slug, %error, "cannot close an idle Landed session; trying again each minute");
                        self.failing.insert(key, error);
                    }
                }
            }
        }
    }
}

/// Whether a wake on the row comes due by `horizon`: a timed `wt wake`, a
/// watch whose conditions hold and wait out a delay, a check put off to a
/// time. Its delivery would start the session again.
fn wakes_before(row: &BoardRow, horizon: i64) -> bool {
    row.owes.iter().any(|item| {
        item.state == wt_core::OwedState::Waiting
            && item
                .next_at_ms
                .is_some_and(|at| i64::try_from(at).unwrap_or(i64::MAX) <= horizon)
    })
}

/// Close each session through the host's idle close, one at a time.
pub(crate) async fn close(context: AppContext, due: Vec<Due>) -> Vec<Closed> {
    let mut closed = Vec::with_capacity(due.len());
    for Due {
        slug,
        session,
        after,
    } in due
    {
        if context.cancellation.is_cancelled() {
            break;
        }
        let outcome = wt_app_core::harness::close_idle_session(
            &context,
            &session.selection,
            session.seen.0,
            wt_app_core::harness::CloseCause::Landed(after.to_string()),
        )
        .await
        .map_err(|error| format!("{error:#}"));
        closed.push(Closed {
            key: SessionKey::of(&session),
            slug,
            harness: session.selection.harness,
            outcome,
        });
    }
    closed
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_board::{
        BoardSection, LiveSessionIdentity, OwedView, SessionMenuEntry, SessionMode,
        SessionSelection, SessionTarget,
    };
    use wt_core::{OwedKind, OwedState};

    const MINUTE: i64 = 60_000;

    fn entry(key: &str, slot: &str, state: &str) -> SessionMenuEntry {
        SessionMenuEntry {
            slot: false,
            selection: SessionSelection {
                key: Some(key.into()),
                target: SessionTarget::Harness,
                harness: HarnessId::Claude,
                session_id: Some(format!("{key}-conversation")),
                live_slot: Some(LiveSessionIdentity {
                    id: slot.into(),
                    created_at: 7,
                }),
                managed_name: Some("primary".into()),
                mode: SessionMode::Resume,
                live: true,
                seen_live: None,
            },
            display_name: "primary".into(),
            state: Some(state.into()),
            is_live: true,
            last_active_ms: None,
            attached: false,
            live_status: true,
            session_state: None,
        }
    }

    fn row(key: &str, landed: bool) -> BoardRow {
        BoardRow {
            key: key.into(),
            slug: key.into(),
            owed_block: landed.then_some(wt_core::OwedBlock::Done),
            ..Default::default()
        }
    }

    /// `done` is drawn in the Landed block, `open` in the Inbox; both
    /// have one idle session.
    fn board() -> Board {
        Board {
            rows: vec![row("done", true), row("open", false)],
            sections: vec![BoardSection {
                key: "\0inbox".into(),
                title: "Inbox".into(),
                folded: false,
                rows: vec![1],
            }],
            session_menus: [
                ("done".to_owned(), vec![entry("done", "$1", "Waiting")]),
                ("open".to_owned(), vec![entry("open", "$2", "Waiting")]),
            ]
            .into(),
            ..Default::default()
        }
    }

    fn sweep() -> LandedIdleClose {
        LandedIdleClose::new(Delay::parse("30m")).unwrap()
    }

    fn closes(sweep: &mut LandedIdleClose, board: &Board, at: i64) -> Vec<String> {
        sweep
            .pass(board, &BTreeSet::new(), false, at)
            .into_iter()
            .map(|due| due.slug)
            .collect()
    }

    #[test]
    fn off_unless_configured() {
        assert!(LandedIdleClose::new(None).is_none());
    }

    #[test]
    fn only_landed_rows_close_and_only_after_the_whole_idle_time() {
        let board = board();
        let mut sweep = sweep();
        assert!(closes(&mut sweep, &board, 0).is_empty());
        assert!(closes(&mut sweep, &board, 29 * MINUTE).is_empty());
        let due = sweep.pass(&board, &BTreeSet::new(), false, 30 * MINUTE);
        assert_eq!(
            due,
            [Due {
                slug: "done".into(),
                session: wt_board::idle_sessions(&board, &board.rows[..1])
                    .pop()
                    .unwrap()
                    .1,
                after: Delay::parse("30m").unwrap(),
            }]
        );
        // Tried within the minute: nothing more until it has passed.
        assert!(closes(&mut sweep, &board, 30 * MINUTE + 1).is_empty());
        assert_eq!(closes(&mut sweep, &board, 31 * MINUTE), ["done"]);
    }

    #[test]
    fn any_activity_or_another_session_starts_the_clock_again() {
        let mut board = board();
        let mut sweep = sweep();
        closes(&mut sweep, &board, 0);
        // A turn seen between two tries.
        board.session_menus.get_mut("done").unwrap()[0] = entry("done", "$1", "Working");
        closes(&mut sweep, &board, 20 * MINUTE);
        board.session_menus.get_mut("done").unwrap()[0] = entry("done", "$1", "Waiting");
        assert!(closes(&mut sweep, &board, 21 * MINUTE).is_empty());
        assert!(closes(&mut sweep, &board, 50 * MINUTE).is_empty());
        assert_eq!(closes(&mut sweep, &board, 51 * MINUTE), ["done"]);
        // A new process in the slot is a new session.
        board.session_menus.get_mut("done").unwrap()[0] = entry("done", "$9", "Waiting");
        assert!(closes(&mut sweep, &board, 60 * MINUTE).is_empty());
        assert_eq!(closes(&mut sweep, &board, 90 * MINUTE), ["done"]);
    }

    #[test]
    fn what_c_keeps_is_never_closed() {
        let mut board = board();
        let attached = SessionMenuEntry {
            attached: true,
            ..entry("done", "$1", "Waiting")
        };
        for kept in [
            attached,
            entry("done", "$1", "Polling"),
            entry("done", "$1", "Asking"),
            SessionMenuEntry {
                live_status: false,
                ..entry("done", "$1", "Waiting")
            },
        ] {
            board.session_menus.insert("done".into(), vec![kept]);
            let mut sweep = sweep();
            closes(&mut sweep, &board, 0);
            assert!(closes(&mut sweep, &board, 120 * MINUTE).is_empty());
        }
    }

    #[test]
    fn a_coming_automation_or_wake_or_a_pause_keeps_the_session() {
        let idle_since_zero = |board: &Board| {
            let mut sweep = sweep();
            closes(&mut sweep, board, 0);
            sweep
        };
        let at = 40 * MINUTE;
        let board = board();
        // A fire about the row is queued, settling or running.
        let occupied = BTreeSet::from(["done".to_owned()]);
        assert!(
            idle_since_zero(&board)
                .pass(&board, &occupied, false, at)
                .is_empty()
        );
        // Automations paused everywhere, or on the row.
        assert!(
            idle_since_zero(&board)
                .pass(&board, &BTreeSet::new(), true, at)
                .is_empty()
        );
        let mut paused = board.clone();
        paused.rows[0].automations_paused = true;
        assert!(closes(&mut idle_since_zero(&paused), &paused, at).is_empty());
        // A wake due within the idle time would start it again; one due
        // later, or one waiting on a condition alone, would not.
        let wake = |next_at_ms: Option<i64>| {
            let mut board = board.clone();
            let mut step = OwedView::new(OwedKind::Step, OwedState::Waiting, "check the deploy");
            step.next_at_ms = next_at_ms.map(|at| at as u64);
            board.rows[0].owes = vec![step];
            closes(&mut idle_since_zero(&board), &board, at)
        };
        assert!(wake(Some(at + 29 * MINUTE)).is_empty());
        assert!(wake(Some(at - MINUTE)).is_empty());
        assert_eq!(wake(Some(at + 31 * MINUTE)), ["done"]);
        assert_eq!(wake(None), ["done"]);
        // A due item's wake was already handed to the engine.
        let mut due = board.clone();
        let mut step = OwedView::new(OwedKind::Step, OwedState::Due, "check the deploy");
        step.next_at_ms = Some(at as u64);
        due.rows[0].owes = vec![step];
        assert_eq!(closes(&mut idle_since_zero(&due), &due, at), ["done"]);
    }
}
