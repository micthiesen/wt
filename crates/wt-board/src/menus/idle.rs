//! `C`: close the idle agent sessions of a section or of the whole board,
//! built from the session lists the board already holds.
//!
//! Idle means the session finished its turn with nothing pending, on the
//! live process's own current status (`SessionState::closable`, the rule
//! the owning host checks again). A session at a question, approval or plan
//! prompt is mid-turn and kept, and so is one that is working, stopped on an
//! error, starting, has background work running or a wake scheduled, may
//! have one (launched without wt's hooks), has a queued message, has a
//! terminal attached, or whose state rests on a transcript alone or is not
//! known (`KeptReason`). Only the agent sessions of worktree rows are
//! listed: the manager and the other slot sessions, shells, diff viewers and
//! dev servers are never closed here.

use super::host_unknown;
use crate::{
    Board, BoardRow, IdleKind, IdleScope, IdleSession, LocalMenu, PickerAction, PickerOption, Seen,
    SessionMenuEntry, SessionTarget, UiModal,
};
use wt_core::session_state::KeptReason;

/// The managed name of the manager slot's Claude session. A worktree whose
/// slug matches that slot's would list the manager in its own picker.
pub const MANAGER_NAME: &str = "manager";

/// How a count of kept sessions reads after its number: `2 attached`,
/// `1 with a scheduled wake`.
fn counted(kept: KeptReason) -> &'static str {
    match kept {
        KeptReason::Attached => "attached",
        KeptReason::Scheduled => "with a scheduled wake",
        KeptReason::Queued => "with a queued message",
        KeptReason::Draft => "with an unsent draft",
        KeptReason::Unknown => "in an unknown state",
        KeptReason::PendingUnknown(wt_core::session_state::PendingUnknown::NoHooks) => {
            "that may have a scheduled wake (launched without wt's hooks)"
        }
        KeptReason::PendingUnknown(_) => "with background work not known yet",
        kept => kept.text(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Idleness {
    Idle(IdleKind),
    Kept(KeptReason),
}

/// Whether an entry is a live worktree agent session `C` and `S` read.
pub fn eligible(entry: &SessionMenuEntry) -> bool {
    let selection = &entry.selection;
    entry.is_live
        && selection.live_slot.is_some()
        && selection.target == SessionTarget::Harness
        && selection.managed_name.as_deref() != Some(MANAGER_NAME)
}

/// How `C` sees one picker entry: `None` for one that is not a live
/// worktree agent session this menu may close.
pub fn idleness(entry: &SessionMenuEntry) -> Option<Idleness> {
    if !eligible(entry) {
        return None;
    }
    Some(match entry.session().close_kept() {
        None => Idleness::Idle(IdleKind::Finished),
        Some(kept) => Idleness::Kept(kept),
    })
}

/// What one scope holds.
#[derive(Default)]
struct Survey<'a> {
    close: Vec<(&'a BoardRow, &'a SessionMenuEntry, IdleKind)>,
    kept: Vec<(&'a BoardRow, &'a SessionMenuEntry, KeptReason)>,
    /// Rows whose host has not listed their sessions here.
    unread: Vec<&'a BoardRow>,
}

impl<'a> Survey<'a> {
    fn of(board: &'a Board, rows: impl IntoIterator<Item = &'a BoardRow>) -> Self {
        let mut survey = Self::default();
        for row in rows {
            if row.is_main || row.pending_creation {
                continue;
            }
            let Some(entries) = board.session_menus.get(&row.key) else {
                survey.unread.push(row);
                continue;
            };
            for entry in entries {
                match idleness(entry) {
                    Some(Idleness::Idle(kind)) => survey.close.push((row, entry, kind)),
                    Some(Idleness::Kept(kept)) => survey.kept.push((row, entry, kept)),
                    None => {}
                }
            }
        }
        survey
    }

    /// `3 idle · 2 kept`, for a picker row.
    fn counts(&self) -> String {
        let mut parts = vec![if self.close.is_empty() {
            "none idle".to_owned()
        } else {
            format!("{} idle", self.close.len())
        }];
        if !self.kept.is_empty() {
            parts.push(format!("{} kept", self.kept.len()));
        }
        if !self.unread.is_empty() {
            parts.push(format!("{} not loaded", self.unread.len()));
        }
        parts.join(" · ")
    }

    /// `2 working, 1 running a command`, most common first.
    fn kept_counts(&self) -> String {
        let mut counts: Vec<(KeptReason, usize)> = Vec::new();
        for (_, _, kept) in &self.kept {
            match counts.iter_mut().find(|(seen, _)| seen == kept) {
                Some((_, count)) => *count += 1,
                None => counts.push((*kept, 1)),
            }
        }
        counts.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
        counts
            .iter()
            .map(|(kept, count)| format!("{count} {}", counted(*kept)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The rows a scope covers in board order, and how the scope reads in a
/// sentence. `None` when the section is no longer on the board.
pub(super) fn scope_rows<'a>(
    board: &'a Board,
    scope: &IdleScope,
) -> Option<(String, Vec<&'a BoardRow>)> {
    match scope {
        IdleScope::Board => Some(("on the board".into(), board.rows.iter().collect())),
        IdleScope::Section { key } => {
            let section = board.sections.iter().find(|section| section.key == *key)?;
            Some((
                format!("in {}", section.title),
                section
                    .rows
                    .iter()
                    .filter_map(|&index| board.rows.get(index))
                    .collect(),
            ))
        }
    }
}

/// `C`: the scopes to close idle sessions in, each with what it holds.
/// The section under the cursor comes first, so `C C` takes it.
pub(super) fn scope_menu(board: &Board, section: Option<&str>) -> LocalMenu {
    let mut options = Vec::new();
    let scopes = section
        .map(|key| IdleScope::Section {
            key: key.to_owned(),
        })
        .into_iter()
        .chain([IdleScope::Board]);
    for scope in scopes {
        let Some((label, rows)) = scope_rows(board, &scope) else {
            continue;
        };
        let chord = match scope {
            IdleScope::Board => 'a',
            IdleScope::Section { .. } => 's',
        };
        options.push(PickerOption {
            value: Some(scope.value()),
            label,
            chord: Some(chord),
            note: None,
            verify_after_merge: None,
            verify_in: None,
            detail: Some(Survey::of(board, rows).counts()),
            group: None,
        });
    }
    LocalMenu::modal(UiModal::Picker {
        action: PickerAction::IdleSessions,
        title: "Close idle agent sessions".into(),
        options,
        selected: 0,
    })
}

/// The idle sessions of `rows`, each with the witness its host checks
/// again under its lock: what `C` closes there, and what the automatic
/// close of Landed rows (`[harness] close_idle_landed_after`) closes.
pub fn idle_sessions<'a>(
    board: &'a Board,
    rows: impl IntoIterator<Item = &'a BoardRow>,
) -> Vec<(&'a BoardRow, IdleSession)> {
    Survey::of(board, rows)
        .close
        .into_iter()
        .map(|(row, entry, kind)| (row, witness(entry, kind)))
        .collect()
}

fn witness(entry: &SessionMenuEntry, kind: IdleKind) -> IdleSession {
    IdleSession {
        selection: entry.selection.clone(),
        seen: Seen(kind),
    }
}

/// The sessions picking a scope closes, each with the witness the owning
/// host checks again, or what to say instead when it closes none. Closing
/// is not confirmed: a closed session's conversation stays and `;` resumes
/// it, and the host closes only one still idle and still the one shown.
pub fn plan(board: &Board, scope: &IdleScope) -> Result<Vec<IdleSession>, LocalMenu> {
    let Some((place, rows)) = scope_rows(board, scope) else {
        return Err(LocalMenu::Notice(
            "that section is no longer on the board".into(),
        ));
    };
    let survey = Survey::of(board, rows);
    if !survey.close.is_empty() {
        return Ok(survey
            .close
            .iter()
            .map(|(_, entry, kind)| witness(entry, *kind))
            .collect());
    }
    if survey.kept.is_empty()
        && let Some(row) = survey.unread.first()
    {
        return Err(host_unknown(
            board,
            row,
            "session list",
            Some(wt_core::Domain::Sessions),
        ));
    }
    let mut text = format!("No idle agent sessions {place}");
    if !survey.kept.is_empty() {
        text.push_str(&format!("; keeping {}", survey.kept_counts()));
    }
    Err(LocalMenu::Notice(text))
}

/// What `C` says about a scope it closes nothing in. A scope that has idle
/// sessions is closed from the picker (`plan`) and never reaches this.
pub(super) fn nothing_menu(board: &Board, scope: &IdleScope) -> LocalMenu {
    match plan(board, scope) {
        Err(menu) => menu,
        Ok(sessions) => LocalMenu::Notice(format!(
            "{} idle agent session{} to close; press C again",
            sessions.len(),
            if sessions.len() == 1 { "" } else { "s" }
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoardSection, LiveSessionIdentity, Menu, SessionMode, SessionSelection, UiAction};
    use wt_core::HarnessId;

    fn entry(key: &str, harness: HarnessId, name: &str, state: Option<&str>) -> SessionMenuEntry {
        SessionMenuEntry {
            slot: false,
            selection: SessionSelection {
                key: Some(key.into()),
                target: SessionTarget::Harness,
                harness,
                session_id: Some(format!("{key}-{name}")),
                live_slot: Some(LiveSessionIdentity {
                    id: format!("${key}{name}"),
                    created_at: 7,
                }),
                managed_name: (harness == HarnessId::Claude).then(|| name.to_owned()),
                mode: SessionMode::Resume,
                live: true,
                seen_live: None,
            },
            display_name: name.into(),
            state: state.map(str::to_owned),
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

    /// Three rows: `landed` and `shipped` drawn in the Landed block,
    /// `busy` in the Inbox.
    fn board() -> Board {
        Board {
            rows: vec![row("landed"), row("shipped"), row("busy")],
            sections: vec![
                BoardSection {
                    key: "\0inbox".into(),
                    title: "Inbox".into(),
                    folded: false,
                    rows: vec![2],
                },
                BoardSection {
                    key: format!("{}landed", crate::OWED_BLOCK_PREFIX),
                    title: "Landed".into(),
                    folded: true,
                    rows: vec![0, 1],
                },
            ],
            session_menus: [
                (
                    "landed".to_owned(),
                    vec![
                        entry("landed", HarnessId::Claude, "review", Some("Waiting")),
                        entry("landed", HarnessId::Opencode, "primary", Some("Asking")),
                    ],
                ),
                (
                    "shipped".to_owned(),
                    vec![
                        entry("shipped", HarnessId::Claude, "wait", Some("Polling")),
                        SessionMenuEntry {
                            attached: true,
                            ..entry("shipped", HarnessId::Opencode, "primary", Some("Waiting"))
                        },
                    ],
                ),
                (
                    "busy".to_owned(),
                    vec![
                        entry("busy", HarnessId::Claude, "work", Some("Working")),
                        entry("busy", HarnessId::Claude, "done", Some("Waiting")),
                    ],
                ),
            ]
            .into(),
            ..Default::default()
        }
    }

    fn landed() -> IdleScope {
        IdleScope::Section {
            key: format!("{}landed", crate::OWED_BLOCK_PREFIX),
        }
    }

    #[test]
    fn idle_is_no_turn_in_progress_and_nothing_else() {
        let state = |state: Option<&str>| idleness(&entry("one", HarnessId::Opencode, "p", state));
        assert_eq!(
            state(Some("Waiting")),
            Some(Idleness::Idle(IdleKind::Finished))
        );
        // A process that has gone is not running, not finished.
        assert_eq!(
            state(Some("Idle")),
            Some(Idleness::Kept(KeptReason::Exited))
        );
        // At a question or approval prompt the turn is still open.
        assert_eq!(
            state(Some("Asking")),
            Some(Idleness::Kept(KeptReason::AwaitingUser(
                wt_core::session_state::Ask::Prompt
            )))
        );
        assert_eq!(
            state(Some("Working")),
            Some(Idleness::Kept(KeptReason::Working))
        );
        // Claude Code's `shell` status: the turn is over and a background
        // shell still runs, which starts another turn when it ends.
        assert_eq!(
            state(Some("Polling")),
            Some(Idleness::Kept(KeptReason::Background))
        );
        for unknown in [None, Some("Unknown")] {
            assert_eq!(state(unknown), Some(Idleness::Kept(KeptReason::Unknown)));
        }
        // A state read from a transcript alone proves nothing of the live
        // process: after `/clear` it may be mid-turn in another conversation.
        for state in ["Waiting", "Asking"] {
            let transcript = SessionMenuEntry {
                live_status: false,
                ..entry("one", HarnessId::Claude, "p", Some(state))
            };
            assert_eq!(
                idleness(&transcript),
                Some(Idleness::Kept(KeptReason::Unknown))
            );
        }
        // Someone may be reading it, whatever its state.
        let attached = SessionMenuEntry {
            attached: true,
            ..entry("one", HarnessId::Opencode, "p", Some("Waiting"))
        };
        assert_eq!(
            idleness(&attached),
            Some(Idleness::Kept(KeptReason::Attached))
        );
        // Not a running worktree agent session: never listed.
        let dead = SessionMenuEntry {
            is_live: false,
            ..entry("one", HarnessId::Opencode, "p", Some("Waiting"))
        };
        assert_eq!(idleness(&dead), None);
        let mut unwitnessed = entry("one", HarnessId::Opencode, "p", Some("Waiting"));
        unwitnessed.selection.live_slot = None;
        assert_eq!(idleness(&unwitnessed), None);
        let mut slot = entry("one", HarnessId::Claude, "p", Some("Waiting"));
        slot.selection.target = SessionTarget::Manager;
        assert_eq!(idleness(&slot), None);
        let manager = entry("manager", HarnessId::Claude, MANAGER_NAME, Some("Waiting"));
        assert_eq!(idleness(&manager), None);
    }

    #[test]
    fn a_section_closes_only_its_idle_sessions_as_the_board_listed_them() {
        // Kept: OpenCode at a prompt, Claude running background work, OpenCode attached.
        assert_eq!(
            plan(&board(), &landed()),
            Ok(vec![IdleSession {
                selection: board().session_menus["landed"][0].selection.clone(),
                seen: Seen(IdleKind::Finished),
            }])
        );
    }

    #[test]
    fn the_whole_board_covers_every_rows_sessions() {
        let sessions = plan(&board(), &IdleScope::Board).unwrap();
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.selection.session_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["landed-review", "busy-done"]
        );
    }

    #[test]
    fn rows_not_read_yet_are_left_out() {
        let mut board = board();
        board.session_menus.remove("shipped");
        assert_eq!(plan(&board, &landed()).unwrap().len(), 1);
        // Nothing read: the board cannot answer yet.
        board.session_menus.clear();
        assert_eq!(
            nothing_menu(&board, &landed()),
            LocalMenu::NotYet(
                "session list not loaded yet".into(),
                Some(wt_core::Domain::Sessions)
            )
        );
    }

    #[test]
    fn nothing_idle_is_a_notice_naming_what_runs() {
        let mut board = board();
        board.session_menus.remove("landed");
        assert_eq!(
            nothing_menu(&board, &landed()),
            LocalMenu::Notice(
                "No idle agent sessions in Landed; keeping 1 attached, 1 running background work"
                    .into()
            )
        );
        assert_eq!(
            nothing_menu(&board, &IdleScope::Section { key: "gone".into() }),
            LocalMenu::Notice("that section is no longer on the board".into())
        );
    }

    #[test]
    fn the_scope_picker_offers_the_cursors_section_first() {
        let board = board();
        let picker = |section: Option<&str>| {
            let LocalMenu::Modal { modal, .. } = scope_menu(&board, section) else {
                panic!("a picker")
            };
            let UiModal::Picker { options, .. } = *modal else {
                panic!("a picker")
            };
            options
                .into_iter()
                .map(|option| (option.value.unwrap(), option.label, option.detail.unwrap()))
                .collect::<Vec<_>>()
        };
        let key = format!("{}landed", crate::OWED_BLOCK_PREFIX);
        assert_eq!(
            picker(Some(&key)),
            [
                (
                    landed().value(),
                    "in Landed".to_owned(),
                    "1 idle · 3 kept".to_owned()
                ),
                (
                    "board".to_owned(),
                    "on the board".to_owned(),
                    "2 idle · 4 kept".to_owned()
                ),
            ]
        );
        assert_eq!(picker(None).len(), 1);
        assert_eq!(IdleScope::from_value(&landed().value()), Some(landed()));
        assert_eq!(IdleScope::from_value("board"), Some(IdleScope::Board));
        // Every board answers, an empty one included.
        for action in [
            UiAction::PrepareIdleSessions { section: None },
            UiAction::PrepareCloseIdleSessions { scope: landed() },
        ] {
            assert!(action.is_board_menu(), "{action:?}");
            assert!(matches!(action.menu(&Board::default()), Menu::Local(_)));
        }
    }

    /// `C` decides from the typed state, `SessionState::close_kept`: only a
    /// finished turn with nothing pending closes, and each kept one says why.
    #[test]
    fn c_reads_the_typed_state_and_its_kept_reason() {
        use wt_core::session_state::{
            Activity, AskKind, ErrorKind, Pending, PendingUnknown, PendingWork, StateSource, Wake,
        };
        let typed = |activity, pending| SessionMenuEntry {
            session_state: Some(wt_core::SessionState {
                activity,
                pending,
                attention: Default::default(),
                source: StateSource::Live,
                as_of: None,
            }),
            ..entry("one", HarnessId::Claude, "p", None)
        };
        let kept = |entry: SessionMenuEntry| match idleness(&entry) {
            Some(Idleness::Kept(kept)) => kept.text(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            idleness(&typed(Activity::Finished, Pending::NONE)),
            Some(Idleness::Idle(IdleKind::Finished))
        );
        let wake = Pending::Known(PendingWork {
            wakes: vec![Wake {
                next_at: None,
                recurring: true,
            }],
            ..PendingWork::NONE
        });
        assert_eq!(
            kept(typed(Activity::Finished, wake)),
            "has a scheduled wake"
        );
        let shell = Pending::Known(PendingWork {
            shells: 1,
            ..PendingWork::NONE
        });
        assert_eq!(
            kept(typed(Activity::Finished, shell)),
            "running background work"
        );
        let hookless = Pending::Unknown {
            why: PendingUnknown::NoHooks,
        };
        assert_eq!(
            kept(typed(Activity::Finished, hookless)),
            "may have a scheduled wake (launched without wt's hooks)"
        );
        assert_eq!(
            kept(typed(
                Activity::Errored {
                    error: ErrorKind::RateLimit
                },
                Pending::NONE
            )),
            "stopped on an error"
        );
        assert_eq!(
            kept(typed(
                Activity::AwaitingUser { ask: AskKind::Plan },
                Pending::NONE
            )),
            "waiting on a plan approval"
        );
        assert_eq!(
            kept(typed(Activity::Starting, Pending::NONE)),
            "still starting"
        );
        // The entry's attached terminal joins the typed state.
        let attached = SessionMenuEntry {
            attached: true,
            ..typed(Activity::Finished, Pending::NONE)
        };
        assert_eq!(kept(attached), "a terminal is attached");
        // A close waiting for its compaction is never offered again, in
        // the gap after the compaction ends too, and the Landed sweep
        // (`idle_sessions`) skips it.
        for activity in [
            Activity::Working {
                work: wt_core::session_state::WorkKind::Compacting,
            },
            Activity::Finished,
        ] {
            let mut closing = typed(activity, Pending::NONE);
            if let Some(state) = closing.session_state.as_mut() {
                state.attention.closing = true;
            }
            assert_eq!(kept(closing.clone()), "closing after compaction");
            let board = Board {
                rows: vec![row("one")],
                session_menus: [("one".to_owned(), vec![closing])].into_iter().collect(),
                ..Board::default()
            };
            assert!(idle_sessions(&board, &board.rows).is_empty());
        }
    }

    /// Kept counts read as phrases after their number.
    #[test]
    fn kept_counts_read_naturally() {
        use wt_core::session_state::{Activity, Pending, PendingUnknown, PendingWork, Wake};
        let typed = |key: &str, pending| SessionMenuEntry {
            session_state: Some(wt_core::SessionState {
                activity: Activity::Finished,
                pending,
                attention: Default::default(),
                source: wt_core::session_state::StateSource::Live,
                as_of: None,
            }),
            ..entry(key, HarnessId::Claude, "p", None)
        };
        let board = Board {
            rows: vec![row("a"), row("b")],
            session_menus: [
                (
                    "a".to_owned(),
                    vec![typed(
                        "a",
                        Pending::Unknown {
                            why: PendingUnknown::NoHooks,
                        },
                    )],
                ),
                (
                    "b".to_owned(),
                    vec![typed(
                        "b",
                        Pending::Known(PendingWork {
                            wakes: vec![Wake {
                                next_at: None,
                                recurring: false,
                            }],
                            ..PendingWork::NONE
                        }),
                    )],
                ),
            ]
            .into(),
            ..Default::default()
        };
        assert_eq!(
            nothing_menu(&board, &IdleScope::Board),
            LocalMenu::Notice(
                "No idle agent sessions on the board; keeping 1 with a scheduled wake, 1 that may have a scheduled wake (launched without wt's hooks)"
                    .into()
            )
        );
    }
}
