//! Restarting idle Claude Code sessions onto a Claude Code update installed
//! since they started, when `[harness] restart_idle_on_update` is on: what a
//! person does with Ctrl+D then F12 after "Update installed".
//!
//! A session is tried once it has been seen idle by the rule `C` closes on
//! (`SessionState::close_kept`: no terminal attached, its turn finished,
//! nothing pending, queued or running) without a break for `SETTLE_MS`, on a
//! row no automation, action, restack or removal is about and that is not in
//! the Landed block: those are left to `close_idle_landed_after` or the
//! person. The manager, `wt` and `dotfiles` sessions are covered too. A
//! session Claude Code may still compact while idle is kept until it can no
//! longer (`wt_core::compact_close::awaits_idle_compaction`, checked by the
//! host): a restart would take that compaction away. Kept, it is tried
//! again after another settle time. One
//! session is tried at a time, at most one a minute, and the host checks
//! everything again under the session's locks before it ends the process. A
//! session whose restart did not come back verified is not tried again until
//! a later build is installed.

use std::collections::{BTreeSet, HashMap};

use wt_board::{Board, SessionMenuEntry, SessionMode, SessionSelection, SessionTarget};
use wt_core::{
    HarnessId,
    feed::{FeedEvent, NoticeLevel},
};
use wt_harness::UpdateRestart;

/// How long a session must stay idle before it is restarted, so a person
/// who just left it, or a turn about to start, is not cut off.
const SETTLE_MS: i64 = 5 * 60_000;
/// The least time between two tries.
const SPACING_MS: i64 = 60_000;

/// A session slot: the same across its restarts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Slot {
    menu: String,
    managed_name: Option<String>,
}

/// One process in a slot.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Process {
    slot: Slot,
    live: (String, i64),
}

/// The session to restart now and the build to restart it onto.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Due {
    pub key: Process,
    /// The row's slug, `manager` or `wt`: the feed line's source.
    pub source: String,
    pub selection: SessionSelection,
    pub installed: String,
}

pub(crate) struct UpdateRestarts {
    /// When each session now idle was first seen idle without a break.
    idle_since: HashMap<Process, i64>,
    /// Processes found already on a build, or kept for a reason that holds
    /// while they run (`UpdateRestart::Settled`), by that build.
    current: HashMap<Process, String>,
    /// Slots whose restart onto a build did not come back verified.
    failed: HashMap<Slot, String>,
    tried_at_ms: Option<i64>,
    /// The error last logged for a session, so a lasting one is told once.
    failing: HashMap<Process, String>,
    /// Why each session was last kept, so a lasting reason is told once.
    kept: HashMap<Process, String>,
    install_unknown_told: bool,
}

impl UpdateRestarts {
    /// `None` when the setting is off.
    pub(crate) fn new(on: bool) -> Option<Self> {
        on.then(|| Self {
            idle_since: HashMap::new(),
            current: HashMap::new(),
            failed: HashMap::new(),
            tried_at_ms: None,
            failing: HashMap::new(),
            kept: HashMap::new(),
            install_unknown_told: false,
        })
    }

    /// Note which sessions are idle on `board` now, and return the one to
    /// restart, if any: idle the whole settle time, not known to be on the
    /// installed build, not failed onto it. `installed` is read only when a
    /// session is ready. Nothing is tried while `paused`, or within a
    /// minute of the last try.
    pub(crate) fn pass(
        &mut self,
        board: &Board,
        occupied: &BTreeSet<String>,
        paused: bool,
        installed: impl FnOnce() -> Option<String>,
        now_ms: i64,
    ) -> Option<Due> {
        let idle = idle_sessions(board, occupied, now_ms);
        let previous = std::mem::take(&mut self.idle_since);
        for (key, ..) in &idle {
            let since = previous.get(key).copied().unwrap_or(now_ms);
            self.idle_since.insert(key.clone(), since);
        }
        self.current
            .retain(|key, _| self.idle_since.contains_key(key));
        self.failing
            .retain(|key, _| self.idle_since.contains_key(key));
        self.kept.retain(|key, _| self.idle_since.contains_key(key));
        if paused || self.tried_at_ms.is_some_and(|at| now_ms - at < SPACING_MS) {
            return None;
        }
        let ready = idle
            .into_iter()
            .filter(|(key, ..)| now_ms - self.idle_since[key] >= SETTLE_MS)
            .collect::<Vec<_>>();
        if ready.is_empty() {
            return None;
        }
        let Some(installed) = installed() else {
            if !std::mem::replace(&mut self.install_unknown_told, true) {
                tracing::warn!(
                    "harness.restart_idle_on_update: the claude on the launch PATH is not a native install's versions/<version> link, so no update is known and no session restarts"
                );
            }
            return None;
        };
        let (key, source, entry) = ready
            .into_iter()
            .filter(|(key, ..)| {
                self.current.get(key) != Some(&installed)
                    && self.failed.get(&key.slot) != Some(&installed)
            })
            .min_by_key(|(key, ..)| self.idle_since[key])?;
        self.tried_at_ms = Some(now_ms);
        Some(Due {
            key,
            source,
            selection: entry.selection.clone(),
            installed,
        })
    }

    /// Record what one restart did: a restart in the log, a
    /// failure once on the attention feed, a kept session only in the log
    /// (its settle time starts again), an error once while it lasts.
    pub(crate) fn finish(&mut self, due: Due, outcome: Result<UpdateRestart, String>, now_ms: i64) {
        let Due {
            key,
            source,
            installed,
            ..
        } = due;
        match outcome {
            Ok(UpdateRestart::Restarted { from, to }) => {
                self.idle_since.remove(&key);
                self.failing.remove(&key);
                tracing::info!(
                    event_channel = "activity",
                    event_source = %source,
                    event_text = %format!("restarted Claude Code on {to} (was {from}), same conversation"),
                    "restarted an idle session onto an update"
                );
            }
            Ok(UpdateRestart::Current) => {
                self.current.insert(key, installed);
            }
            Ok(UpdateRestart::Settled(why)) => {
                tracing::info!(%source, %why, "left a session on its Claude Code build while it runs");
                self.current.insert(key, installed);
            }
            Ok(UpdateRestart::Gone) => {
                self.idle_since.remove(&key);
            }
            Ok(UpdateRestart::Kept(why)) => {
                // Told once while the reason lasts: a session that never
                // restarts must say why somewhere a person can read it.
                if self.kept.get(&key) != Some(&why) {
                    tracing::info!(%source, %why, onto = %installed, "kept a session on its Claude Code build; trying again after it settles");
                    self.kept.insert(key.clone(), why);
                }
                self.idle_since.insert(key, now_ms);
            }
            Ok(UpdateRestart::Failed(why)) => {
                self.idle_since.remove(&key);
                self.failed.insert(key.slot, installed.clone());
                wt_app_core::feeds::record(
                    &source,
                    None,
                    FeedEvent::Notice {
                        level: NoticeLevel::Warning,
                        text: format!(
                            "restarting Claude Code onto {installed} did not come back as it was ({why}); F12 opens it. Not tried again until a later update"
                        ),
                    },
                );
            }
            Err(error) => {
                if self.failing.get(&key) != Some(&error) {
                    tracing::warn!(%source, %error, "cannot restart an idle session onto its update; trying again after it settles");
                    self.failing.insert(key.clone(), error);
                }
                self.idle_since.insert(key, now_ms);
            }
        }
    }
}

/// The live Claude Code sessions on `board` idle by `C`'s rule, each with
/// its feed source: worktree rows' (not in the Landed block, not being
/// created or removed, with no lock-holding operation, action or automation
/// about them, automations not paused there) and the manager's, the `wt`
/// session's and the `dotfiles` session's, which a pause that leaves some
/// worktrees running holds as it holds the fleet.
fn idle_sessions<'a>(
    board: &'a Board,
    occupied: &BTreeSet<String>,
    now_ms: i64,
) -> Vec<(Process, String, &'a SessionMenuEntry)> {
    idle_sessions_by(
        board,
        occupied,
        now_ms,
        false,
        wt_core::SessionState::close_kept,
    )
}

/// `idle_sessions` by another rule for idle (`kept`), with the Landed
/// block's rows too when `landed`.
pub(crate) fn idle_sessions_by<'a>(
    board: &'a Board,
    occupied: &BTreeSet<String>,
    now_ms: i64,
    landed: bool,
    kept: fn(&wt_core::SessionState) -> Option<wt_core::session_state::KeptReason>,
) -> Vec<(Process, String, &'a SessionMenuEntry)> {
    let held = |slug: &str| board.automations_pause.holds(slug, now_ms);
    let rows = board
        .rows
        .iter()
        .filter(|row| {
            row.host.is_none()
                && !row.is_main
                && !row.pending_creation
                && row.removal.is_none()
                && row.busy.is_none()
                && !row.action_running
                && !row.automations_paused
                && !held(&row.slug)
                && (landed || !crate::board_layout::in_landed_block(row))
        })
        .map(|row| {
            (
                wt_board::session_menu_key(Some(&row.key), SessionTarget::Harness),
                row.slug.as_str(),
            )
        });
    let slots = [
        (SessionTarget::Manager, "manager"),
        (SessionTarget::WtSource, "wt"),
        (SessionTarget::Dotfiles, "dotfiles"),
    ]
    .map(|(target, slug)| (wt_board::session_menu_key(None, target), slug))
    .into_iter()
    .filter(|_| !held(wt_automations::FLEET_SLUG));
    rows.chain(slots)
        .filter(|(_, slug)| !occupied.contains(*slug))
        .flat_map(|(menu, slug)| {
            board
                .session_menus
                .get(&menu)
                .into_iter()
                .flatten()
                .filter_map(move |entry| {
                    let selection = &entry.selection;
                    let live = selection.live_slot.as_ref()?;
                    let idle = entry.is_live
                        && selection.harness == HarnessId::Claude
                        && selection.mode == SessionMode::Resume
                        && kept(&entry.session()).is_none();
                    idle.then(|| {
                        (
                            Process {
                                slot: Slot {
                                    menu: menu.clone(),
                                    managed_name: selection.managed_name.clone(),
                                },
                                live: (live.id.clone(), live.created_at),
                            },
                            slug.to_owned(),
                            entry,
                        )
                    })
                })
        })
        .collect()
}

/// A restart task that ended without an outcome (it panicked): the
/// session it was about may have been ended, so the person is told.
pub(crate) fn lost(error: &tokio::task::JoinError) {
    tracing::warn!(%error, "restarting an idle session onto its update stopped");
    wt_app_core::feeds::record(
        "wt",
        None,
        FeedEvent::Notice {
            level: NoticeLevel::Warning,
            text: format!(
                "restarting an idle Claude Code session onto an update stopped ({error}); a session may have ended: F12 opens it again"
            ),
        },
    );
}

/// Restart one session through the host, which checks it again under its
/// locks.
pub(crate) async fn restart(
    context: wt_app_core::context::AppContext,
    due: Due,
) -> (Due, Result<UpdateRestart, String>) {
    let outcome =
        wt_app_core::harness::restart_outdated_session(&context, &due.selection, &due.installed)
            .await
            .map_err(|error| format!("{error:#}"));
    (due, outcome)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use wt_board::{BoardRow, LiveSessionIdentity};

    const MINUTE: i64 = 60_000;

    pub(crate) fn entry(
        key: Option<&str>,
        target: SessionTarget,
        slot: &str,
        state: &str,
    ) -> SessionMenuEntry {
        SessionMenuEntry {
            slot: true,
            selection: SessionSelection {
                key: key.map(str::to_owned),
                target,
                harness: HarnessId::Claude,
                session_id: Some("conversation".into()),
                live_slot: Some(LiveSessionIdentity {
                    id: slot.into(),
                    created_at: 7,
                }),
                managed_name: None,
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

    fn row(key: &str) -> BoardRow {
        BoardRow {
            key: key.into(),
            slug: key.into(),
            ..Default::default()
        }
    }

    /// Worktree `one` and the manager, each with an idle session.
    pub(crate) fn board() -> Board {
        Board {
            rows: vec![row("one")],
            session_menus: [
                (
                    "one".to_owned(),
                    vec![entry(Some("one"), SessionTarget::Harness, "$1", "Waiting")],
                ),
                (
                    wt_board::session_menu_key(None, SessionTarget::Manager),
                    vec![entry(None, SessionTarget::Manager, "$2", "Waiting")],
                ),
            ]
            .into(),
            ..Default::default()
        }
    }

    fn sweep() -> UpdateRestarts {
        UpdateRestarts::new(true).unwrap()
    }

    fn try_at(sweep: &mut UpdateRestarts, board: &Board, at: i64) -> Option<Due> {
        sweep.pass(board, &BTreeSet::new(), false, || Some("2.1.2".into()), at)
    }

    fn tried(sweep: &mut UpdateRestarts, board: &Board, at: i64) -> Option<String> {
        try_at(sweep, board, at).map(|due| due.source)
    }

    #[test]
    fn every_special_slot_is_covered() {
        let board = Board {
            session_menus: [
                (SessionTarget::Manager, "$2"),
                (SessionTarget::WtSource, "$3"),
                (SessionTarget::Dotfiles, "$4"),
            ]
            .map(|(target, slot)| {
                (
                    wt_board::session_menu_key(None, target),
                    vec![entry(None, target, slot, "Waiting")],
                )
            })
            .into(),
            ..Default::default()
        };
        let sources: BTreeSet<_> = idle_sessions(&board, &BTreeSet::new(), 0)
            .into_iter()
            .map(|(_, source, _)| source)
            .collect();
        assert_eq!(
            sources,
            ["dotfiles", "manager", "wt"].map(str::to_owned).into()
        );
    }

    #[test]
    fn off_unless_configured() {
        assert!(UpdateRestarts::new(false).is_none());
    }

    #[test]
    fn one_settled_session_at_a_time_and_a_minute_apart() {
        let board = board();
        let mut sweep = sweep();
        assert_eq!(tried(&mut sweep, &board, 0), None);
        assert_eq!(tried(&mut sweep, &board, 4 * MINUTE), None);
        let first = try_at(&mut sweep, &board, 5 * MINUTE).unwrap();
        assert_eq!(first.installed, "2.1.2");
        assert_eq!(tried(&mut sweep, &board, 5 * MINUTE + 1), None);
        sweep.finish(
            first.clone(),
            Ok(UpdateRestart::Restarted {
                from: "2.1.1".into(),
                to: "2.1.2".into(),
            }),
            5 * MINUTE + 2,
        );
        let second = tried(&mut sweep, &board, 6 * MINUTE).unwrap();
        assert_ne!(second, first.source, "the other session's turn");
        assert_eq!(
            [first.source, second].into_iter().collect::<BTreeSet<_>>(),
            ["manager".to_owned(), "one".to_owned()].into()
        );
    }

    #[test]
    fn a_session_on_the_installed_build_or_failed_onto_it_waits_for_a_later_one() {
        let mut board = board();
        let mut sweep = sweep();
        tried(&mut sweep, &board, 0);
        let first = try_at(&mut sweep, &board, 5 * MINUTE).unwrap();
        assert_eq!(first.source, "one");
        sweep.finish(first, Ok(UpdateRestart::Current), 5 * MINUTE);
        let second = try_at(&mut sweep, &board, 6 * MINUTE).unwrap();
        assert_eq!(second.source, "manager");
        sweep.finish(
            second,
            Ok(UpdateRestart::Failed("it came back on 2.1.1".into())),
            6 * MINUTE,
        );
        // What came back is another process in the manager's slot.
        let manager = wt_board::session_menu_key(None, SessionTarget::Manager);
        board.session_menus.get_mut(&manager).unwrap()[0] =
            entry(None, SessionTarget::Manager, "$3", "Waiting");
        for minute in 7..60 {
            assert_eq!(tried(&mut sweep, &board, minute * MINUTE), None, "{minute}");
        }
        let later = sweep
            .pass(
                &board,
                &BTreeSet::new(),
                false,
                || Some("2.1.3".into()),
                60 * MINUTE,
            )
            .unwrap();
        assert_eq!(
            (later.source.as_str(), later.installed.as_str()),
            ("one", "2.1.3")
        );
        sweep.finish(later, Ok(UpdateRestart::Current), 60 * MINUTE);
        let retried = sweep
            .pass(
                &board,
                &BTreeSet::new(),
                false,
                || Some("2.1.3".into()),
                61 * MINUTE,
            )
            .unwrap();
        assert_eq!(retried.source, "manager");
    }

    /// A reason that holds while the process runs on this install is not
    /// asked again every settle time; a later install asks again.
    #[test]
    fn a_settled_session_is_not_tried_again_on_the_same_build() {
        let mut board = board();
        board
            .session_menus
            .remove(&wt_board::session_menu_key(None, SessionTarget::Manager));
        let mut sweep = sweep();
        tried(&mut sweep, &board, 0);
        let due = try_at(&mut sweep, &board, 5 * MINUTE).unwrap();
        sweep.finish(
            due,
            Ok(UpdateRestart::Settled(
                "it holds a conversation started in it with /clear or /resume".into(),
            )),
            5 * MINUTE,
        );
        for minute in 6..60 {
            assert_eq!(tried(&mut sweep, &board, minute * MINUTE), None, "{minute}");
        }
        let later = sweep.pass(
            &board,
            &BTreeSet::new(),
            false,
            || Some("2.1.3".into()),
            60 * MINUTE,
        );
        assert_eq!(later.map(|due| due.installed).as_deref(), Some("2.1.3"));
    }

    #[test]
    fn a_kept_session_waits_another_settle_time() {
        let mut board = board();
        board
            .session_menus
            .remove(&wt_board::session_menu_key(None, SessionTarget::Manager));
        let mut sweep = sweep();
        tried(&mut sweep, &board, 0);
        let due = try_at(&mut sweep, &board, 5 * MINUTE).unwrap();
        sweep.finish(
            due,
            Ok(UpdateRestart::Kept("a terminal is attached".into())),
            5 * MINUTE,
        );
        assert_eq!(tried(&mut sweep, &board, 9 * MINUTE), None);
        assert_eq!(
            tried(&mut sweep, &board, 10 * MINUTE).as_deref(),
            Some("one")
        );
    }

    #[test]
    fn what_is_busy_attached_landed_occupied_or_paused_is_never_tried() {
        let at = 30 * MINUTE;
        let only_one = |change: &dyn Fn(&mut Board)| {
            let mut board = board();
            board
                .session_menus
                .remove(&wt_board::session_menu_key(None, SessionTarget::Manager));
            change(&mut board);
            let mut sweep = sweep();
            tried(&mut sweep, &board, 0);
            tried(&mut sweep, &board, at)
        };
        assert_eq!(only_one(&|_| {}).as_deref(), Some("one"));
        let set = |state: &'static str| {
            move |board: &mut Board| {
                board.session_menus.get_mut("one").unwrap()[0] =
                    entry(Some("one"), SessionTarget::Harness, "$1", state);
            }
        };
        for state in ["Working", "Asking", "Polling"] {
            assert_eq!(only_one(&set(state)), None, "{state}");
        }
        assert_eq!(
            only_one(&|board| board.session_menus.get_mut("one").unwrap()[0].attached = true),
            None
        );
        assert_eq!(
            only_one(&|board| board.rows[0].owed_block = Some(wt_core::OwedBlock::Done)),
            None,
            "landed"
        );
        assert_eq!(only_one(&|board| board.rows[0].action_running = true), None);
        assert_eq!(
            only_one(&|board| board.rows[0].automations_paused = true),
            None
        );
        assert_eq!(
            only_one(&|board| board.rows[0].busy = Some(wt_board::BusyView::default())),
            None
        );
        assert_eq!(
            only_one(&|board| {
                board.session_menus.get_mut("one").unwrap()[0]
                    .selection
                    .harness = HarnessId::Opencode;
            }),
            None
        );
        let board = board();
        let mut sweep = sweep();
        sweep.pass(&board, &BTreeSet::new(), false, || Some("2.1.2".into()), 0);
        let occupied = BTreeSet::from(["one".to_owned(), "manager".to_owned()]);
        assert!(
            sweep
                .pass(&board, &occupied, false, || Some("2.1.2".into()), at)
                .is_none()
        );
        assert!(
            sweep
                .pass(&board, &BTreeSet::new(), true, || Some("2.1.2".into()), at)
                .is_none()
        );
        assert!(
            sweep
                .pass(&board, &BTreeSet::new(), false, || None, at)
                .is_none()
        );
    }
}
