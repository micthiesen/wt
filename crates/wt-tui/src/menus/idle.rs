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
use super::sessions::harness_label;
use crate::{
    Board, BoardRow, ConfirmAction, IdleKind, IdleScope, IdleSession, LocalMenu, PickerAction,
    PickerOption, Seen, SessionMenuEntry, SessionTarget, UiModal,
};
use wt_core::session_state::KeptReason;

/// The managed name of the manager slot's Claude session. A worktree whose
/// slug matches that slot's would list the manager in its own picker.
pub const MANAGER_NAME: &str = "manager";

/// Why a session is kept, as its own line says it: `KeptReason::text`,
/// with the hookless doubt read as one clause.
pub(super) fn kept_text(kept: KeptReason) -> &'static str {
    match kept {
        KeptReason::PendingUnknown(why) => crate::session_state::pending_unknown_words(why),
        kept => kept.text(),
    }
}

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
pub(super) fn eligible(entry: &SessionMenuEntry) -> bool {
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
        });
    }
    LocalMenu::modal(UiModal::Picker {
        action: PickerAction::IdleSessions,
        title: "Close idle agent sessions".into(),
        options,
        selected: 0,
    })
}

/// The confirmation for one scope: every session it closes, by kind, and
/// every live agent session it keeps, with why.
pub(super) fn confirm_menu(board: &Board, scope: &IdleScope) -> LocalMenu {
    let Some((place, rows)) = scope_rows(board, scope) else {
        return LocalMenu::Notice("that section is no longer on the board".into());
    };
    let survey = Survey::of(board, rows);
    if survey.close.is_empty() {
        if survey.kept.is_empty()
            && let Some(row) = survey.unread.first()
        {
            return host_unknown(board, row, "session list", Some(wt_core::Domain::Sessions));
        }
        let mut text = format!("No idle agent sessions {place}");
        if !survey.kept.is_empty() {
            text.push_str(&format!("; keeping {}", survey.kept_counts()));
        }
        return LocalMenu::Notice(text);
    }
    let row_name = |row: &BoardRow| match &row.host {
        Some(host) => {
            let label = board
                .hosts
                .iter()
                .find(|choice| choice.id.as_deref() == Some(host.as_str()))
                .map_or(host.as_str(), |choice| choice.label.as_str());
            format!("{} on {label}", row.slug)
        }
        None => row.slug.clone(),
    };
    let session_name = |row: &BoardRow, entry: &SessionMenuEntry| {
        format!(
            "{} · {} / {}",
            row_name(row),
            harness_label(entry.selection.harness),
            entry.display_name
        )
    };
    let finished = survey.close.len();
    let mut lines = vec![
        format!(
            "{finished} finished {} turn",
            if finished == 1 { "its" } else { "their" }
        ),
        "Each closes as ; d does; its conversation stays and ; resumes it.".to_owned(),
    ];
    for (row, entry, _) in &survey.close {
        lines.push(format!("Close {} · finished", session_name(row, entry)));
    }
    if !survey.kept.is_empty() {
        lines.push(format!("Keeping {}", survey.kept_counts()));
        for (row, entry, kept) in &survey.kept {
            // A live session wt cannot read says so, and why.
            let why = match kept {
                KeptReason::Unknown => {
                    crate::session_state::words_live(&entry.session(), true, None)
                }
                kept => kept_text(*kept).to_owned(),
            };
            lines.push(format!("Keep {}: {why}", session_name(row, entry)));
        }
    }
    if !survey.unread.is_empty() {
        let names = survey
            .unread
            .iter()
            .map(|row| row_name(row))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Sessions not loaded yet, left out: {names}"));
    }
    lines.push("Shells, diff viewers, dev servers, the manager and slot sessions stay.".into());
    let count = survey.close.len();
    LocalMenu::modal(UiModal::Confirm {
        title: format!(
            "Close {count} idle agent session{} {place}?",
            if count == 1 { "" } else { "s" }
        ),
        lines,
        action: ConfirmAction::CloseIdleSessions {
            sessions: survey
                .close
                .iter()
                .map(|(_, entry, kind)| IdleSession {
                    selection: entry.selection.clone(),
                    seen: Seen(*kind),
                })
                .collect(),
        },
        cancel_key: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoardSection, LiveSessionIdentity, Menu, SessionMode, SessionSelection, UiAction};
    use wt_core::HarnessId;

    fn entry(key: &str, harness: HarnessId, name: &str, state: Option<&str>) -> SessionMenuEntry {
        SessionMenuEntry {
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
                        entry("landed", HarnessId::Codex, "primary", Some("Asking")),
                    ],
                ),
                (
                    "shipped".to_owned(),
                    vec![
                        entry("shipped", HarnessId::Claude, "wait", Some("Polling")),
                        SessionMenuEntry {
                            attached: true,
                            ..entry("shipped", HarnessId::Pi, "primary", Some("Waiting"))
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

    fn confirm(menu: LocalMenu) -> (String, Vec<String>, Vec<IdleSession>) {
        let LocalMenu::Modal { modal, .. } = menu else {
            panic!("expected a confirmation, got {menu:?}")
        };
        let UiModal::Confirm {
            title,
            lines,
            action: ConfirmAction::CloseIdleSessions { sessions },
            ..
        } = *modal
        else {
            panic!("expected an idle-close confirmation")
        };
        (title, lines, sessions)
    }

    #[test]
    fn idle_is_no_turn_in_progress_and_nothing_else() {
        let state = |state: Option<&str>| idleness(&entry("one", HarnessId::Codex, "p", state));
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
            ..entry("one", HarnessId::Codex, "p", Some("Waiting"))
        };
        assert_eq!(
            idleness(&attached),
            Some(Idleness::Kept(KeptReason::Attached))
        );
        // Not a running worktree agent session: never listed.
        let dead = SessionMenuEntry {
            is_live: false,
            ..entry("one", HarnessId::Codex, "p", Some("Waiting"))
        };
        assert_eq!(idleness(&dead), None);
        let mut unwitnessed = entry("one", HarnessId::Codex, "p", Some("Waiting"));
        unwitnessed.selection.live_slot = None;
        assert_eq!(idleness(&unwitnessed), None);
        let mut slot = entry("one", HarnessId::Claude, "p", Some("Waiting"));
        slot.selection.target = SessionTarget::Manager;
        assert_eq!(idleness(&slot), None);
        let manager = entry("manager", HarnessId::Claude, MANAGER_NAME, Some("Waiting"));
        assert_eq!(idleness(&manager), None);
    }

    #[test]
    fn a_sections_confirmation_counts_each_kind_and_names_what_it_keeps() {
        let (title, lines, sessions) = confirm(confirm_menu(&board(), &landed()));
        assert_eq!(title, "Close 1 idle agent session in Landed?");
        assert_eq!(
            lines,
            [
                "1 finished its turn",
                "Each closes as ; d does; its conversation stays and ; resumes it.",
                "Close landed · Claude Code / review · finished",
                "Keeping 1 attached, 1 waiting on a prompt, 1 running background work",
                "Keep landed · Codex / primary: waiting on a prompt",
                "Keep shipped · Claude Code / wait: running background work",
                "Keep shipped · Pi / primary: a terminal is attached",
                "Shells, diff viewers, dev servers, the manager and slot sessions stay.",
            ]
        );
        // Each commit names the session as the board listed it.
        assert_eq!(
            sessions,
            vec![IdleSession {
                selection: board().session_menus["landed"][0].selection.clone(),
                seen: Seen(IdleKind::Finished),
            },]
        );
    }

    #[test]
    fn the_whole_board_covers_every_rows_sessions() {
        let (title, _, sessions) = confirm(confirm_menu(&board(), &IdleScope::Board));
        assert_eq!(title, "Close 2 idle agent sessions on the board?");
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.selection.session_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["landed-review", "busy-done"]
        );
    }

    #[test]
    fn rows_not_read_yet_are_left_out_and_said() {
        let mut board = board();
        board.session_menus.remove("shipped");
        let (_, lines, sessions) = confirm(confirm_menu(&board, &landed()));
        assert_eq!(sessions.len(), 1);
        assert!(lines.contains(&"Sessions not loaded yet, left out: shipped".to_owned()));
        // Nothing read: the board cannot answer yet.
        board.session_menus.clear();
        assert_eq!(
            confirm_menu(&board, &landed()),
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
            confirm_menu(&board, &landed()),
            LocalMenu::Notice(
                "No idle agent sessions in Landed; keeping 1 attached, 1 running background work"
                    .into()
            )
        );
        assert_eq!(
            confirm_menu(&board, &IdleScope::Section { key: "gone".into() }),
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
            confirm_menu(&board, &IdleScope::Board),
            LocalMenu::Notice(
                "No idle agent sessions on the board; keeping 1 with a scheduled wake, 1 that may have a scheduled wake (launched without wt's hooks)"
                    .into()
            )
        );
    }
}
