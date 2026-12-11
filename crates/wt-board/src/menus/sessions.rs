//! The session palette (`;` on a row, and the session ops of the slot
//! palettes and `M`), the `Shift+F12` harness picker, and
//! `Shift+F10`/`F11` terminal stop, built from the prepared board.
//!
//! Each host prepares [`Board::session_menus`] and [`Board::terminals`] from
//! its discovery snapshot and one tmux inventory, and the fleet board lists
//! a remote host's under its rows' keys. Builders only arrange those
//! entries. A row without an entry is one whose host has not read its
//! sessions yet, which the menu says instead of guessing that none run.

use super::{LocalMenu, host_unknown, row_display};
use crate::{
    ActionSurface, Board, ConfirmAction, PickerAction, PickerOption, SessionMenuEntry, SessionMode,
    SessionSelection, SessionTarget, UiAction, UiModal, actions::SessionOps, session_menu_key,
};
use wt_core::HarnessId;

const ROW_GONE: &str = "worktree is no longer on the board";

/// Option values of the session ops. Values identify choices, so a rebuild
/// keeps the cursor on the same op.
pub const OP_ATTACH: &str = "op:attach";
pub const OP_FRESH: &str = "op:fresh";
pub const OP_BACK: &str = "op:back";
pub const OP_CLOSE: &str = "op:close";
pub const OP_KILL: &str = "op:kill";
pub const OP_HARNESS: &str = "op:harness";
pub const OP_PERMISSIONS: &str = "op:permissions";
/// The session row of a palette whose ops cannot be offered yet.
pub const OP_UNAVAILABLE: &str = "op:unavailable";
/// Prefix of an other live session's value, before its [`session_value`].
pub const OTHER_SESSION: &str = "session:";

/// `;`: a worktree row's session palette. A slot's sessions are its own
/// palette's (`<` `>` and `M`), so a slot target opens that.
pub fn sessions_menu(board: &Board, key: Option<&str>, target: SessionTarget) -> LocalMenu {
    let key = match (target, key) {
        (SessionTarget::Harness, Some(key)) => key,
        (SessionTarget::Manager, _) => {
            return super::palette::local(board, &ActionSurface::Manager { key: None });
        }
        (SessionTarget::WtSource | SessionTarget::Dotfiles, _) => {
            return super::palette::local(board, &ActionSurface::Slot { target });
        }
        _ => return LocalMenu::Notice("no session palette for this target".into()),
    };
    let Some(row) = board.rows.iter().find(|row| row.key == key) else {
        return LocalMenu::Notice(ROW_GONE.into());
    };
    if row.is_main {
        return LocalMenu::Notice("the main checkout has its own session: press .".into());
    }
    if !board
        .session_menus
        .contains_key(&session_menu_key(Some(key), target))
    {
        return host_unknown(board, row, "session list", Some(wt_core::Domain::Sessions));
    }
    if row_display(board, row).harnesses.is_empty() {
        return LocalMenu::Notice("all agent harnesses are hidden in configuration".into());
    }
    let surface = ActionSurface::Row {
        key: key.to_owned(),
    };
    palette(
        board,
        &surface,
        format!(
            "Sessions · {}",
            board
                .rows
                .iter()
                .find(|row| row.key == key)
                .map_or_else(|| wt_core::worktree_ledger_label(key), |row| row.name())
        ),
        super::palette::session_row_actions(board, key),
    )
}

/// The one session palette: the surface's session ops, its other live
/// sessions, then `actions` (the surface's catalog rows, prepared by the
/// caller). `;` passes a row surface, the slot palettes a slot and `M` the
/// manager's. Total over any board: ops it cannot offer yet are one
/// unavailable row that says why, and the warm read brings them.
pub(super) fn palette(
    board: &Board,
    surface: &ActionSurface,
    title: String,
    actions: Vec<PickerOption>,
) -> LocalMenu {
    let (key, target) = session_target(surface);
    let menu_key = session_menu_key(key.as_deref(), target);
    let harnesses = visible_harnesses(board, surface);
    let built = match board.session_menus.get(&menu_key) {
        None => Err("session list not loaded yet"),
        Some(_) if harnesses.0.is_empty() => Err("all agent harnesses are hidden in configuration"),
        Some(entries) => Ok((
            ops(board, key.clone(), target, entries, &harnesses),
            entries,
        )),
    };
    let mut options = Vec::new();
    let title = match &built {
        Ok(((ops, state), entries)) => {
            options.extend(op_options(ops, entries, surface));
            format!("{title} · {} · {state}", harness_label(ops.harness))
        }
        Err(reason) => {
            options.push(option(
                OP_UNAVAILABLE,
                "session: Sessions".into(),
                None,
                Some(format!("({reason})")),
            ));
            title
        }
    };
    options.extend(actions);
    LocalMenu::Modal {
        modal: Box::new(UiModal::Picker {
            action: PickerAction::Actions {
                surface: surface.clone(),
                sessions: built.ok().map(|((ops, _), _)| Box::new(ops)),
            },
            title,
            options,
            selected: 0,
        }),
        // Discovery finishes after the palette opens; a background read
        // lets sessions that started meanwhile join it.
        warm: Some(Box::new(UiAction::DiscoverSessions { key, target })),
        host: None,
    }
}

/// The session a palette surface's ops act on.
fn session_target(surface: &ActionSurface) -> (Option<String>, SessionTarget) {
    match surface {
        ActionSurface::Row { key } => (Some(key.clone()), SessionTarget::Harness),
        ActionSurface::Manager { .. } => (None, SessionTarget::Manager),
        ActionSurface::Slot { target } => (None, *target),
    }
}

/// The harnesses visible where the surface's session runs, and that host's
/// primary.
fn visible_harnesses(
    board: &Board,
    surface: &ActionSurface,
) -> (Vec<HarnessId>, Option<HarnessId>) {
    let display = match surface {
        ActionSurface::Row { key } => board
            .rows
            .iter()
            .find(|row| row.key == *key)
            .map_or(&board.display, |row| row_display(board, row)),
        _ => &board.display,
    };
    (display.harnesses.clone(), display.primary)
}

/// The harness a target's palette acts on: the one its host says `F12`
/// uses there, else the primary, else the first visible one.
pub fn target_harness(
    board: &Board,
    menu_key: &str,
    (visible, primary): &(Vec<HarnessId>, Option<HarnessId>),
) -> Option<HarnessId> {
    board
        .session_harness
        .get(menu_key)
        .copied()
        .into_iter()
        .chain(*primary)
        .find(|harness| visible.contains(harness))
        .or_else(|| visible.first().copied())
}

/// The ops and their witnesses for the target's harness, and the words the
/// title gives its slot's state.
fn ops(
    board: &Board,
    key: Option<String>,
    target: SessionTarget,
    entries: &[SessionMenuEntry],
    harnesses: &(Vec<HarnessId>, Option<HarnessId>),
) -> (SessionOps, String) {
    let menu_key = session_menu_key(key.as_deref(), target);
    let visible = &harnesses.0;
    let harness = target_harness(board, &menu_key, harnesses).unwrap_or(HarnessId::Claude);
    let next = visible
        .iter()
        .position(|id| *id == harness)
        .map(|index| visible[(index + 1) % visible.len()])
        .filter(|next| *next != harness);
    let own = entries
        .iter()
        .filter(|entry| entry.slot && entry.selection.harness == harness)
        .max_by_key(|entry| entry.is_live);
    let state = match own.filter(|entry| entry.is_live) {
        Some(entry) => crate::session_state::words_live(&entry.session(), true, None),
        None => "not running".to_owned(),
    };
    // Starting commits the live slots it was offered beside, so the host
    // can refuse one that started after this board was prepared.
    let shown_live: Vec<String> = entries
        .iter()
        .filter(|entry| entry.is_live && entry.selection.harness == harness)
        .filter_map(|entry| entry.selection.live_slot.as_ref())
        .map(|slot| slot.id.clone())
        .collect();
    let full_permissions = board.session_full_permissions.contains(&menu_key);
    // Before the state, whose words can be long enough to be cut.
    let state = if full_permissions && offers_full_permissions(harness) {
        format!("full permissions · {state}")
    } else {
        state
    };
    let ops = SessionOps {
        full_permissions,
        start: SessionSelection {
            key: key.clone(),
            target,
            harness,
            session_id: None,
            live_slot: None,
            managed_name: None,
            mode: SessionMode::New,
            live: false,
            seen_live: Some(crate::Seen(shown_live)),
        },
        key,
        target,
        harness,
        next,
        own: own
            .filter(|entry| entry.is_live)
            .map(|entry| entry.selection.clone()),
        others: entries
            .iter()
            .filter(|entry| !entry.slot && entry.is_live)
            .map(|entry| entry.selection.clone())
            .collect(),
    };
    (ops, state)
}

/// The keys of the fresh, back, close, kill and permissions ops on a
/// surface. `M` keeps its lowercase letters for its fleet plays (`d`
/// digest, `r` ask about the row), so its ops take the capitals. Kill is
/// `x`, never `k`: a palette letter beats movement, so `k` would turn a
/// mistyped move up into a forced kill.
pub fn op_keys(surface: &ActionSurface) -> [char; 5] {
    match surface {
        ActionSurface::Manager { .. } => ['N', 'R', 'D', 'X', 'P'],
        _ => ['n', 'r', 'd', 'x', 'p'],
    }
}

/// Whether wt can start `harness` without permission prompts. Pi asks
/// none, and OpenCode's permissions come from its own configuration.
pub fn offers_full_permissions(harness: HarnessId) -> bool {
    matches!(harness, HarnessId::Claude | HarnessId::Codex)
}

fn option(value: &str, label: String, chord: Option<char>, detail: Option<String>) -> PickerOption {
    PickerOption {
        value: Some(value.into()),
        label,
        chord,
        note: None,
        verify_after_merge: None,
        verify_in: None,
        detail,
        group: None,
    }
}

fn op_options(
    ops: &SessionOps,
    entries: &[SessionMenuEntry],
    surface: &ActionSurface,
) -> Vec<PickerOption> {
    let [fresh, back, close, kill, permissions] = op_keys(surface);
    let live = ops.own.is_some();
    let stop_detail = |word: &str| {
        Some(if live {
            word.to_owned()
        } else if ops.others.is_empty() {
            "(not running)".to_owned()
        } else {
            "the highlighted session".to_owned()
        })
    };
    let mut options = vec![
        option(
            OP_ATTACH,
            if live {
                "session: Attach"
            } else {
                "session: Start"
            }
            .into(),
            None,
            Some("enter".into()),
        ),
        option(
            OP_FRESH,
            "session: Fresh conversation".into(),
            Some(fresh),
            Some("new conversation in this slot".into()),
        ),
        option(
            OP_BACK,
            "session: Back to the previous conversation".into(),
            Some(back),
            Some("before the last fresh start".into()),
        ),
        option(
            OP_CLOSE,
            "session: Close".into(),
            Some(close),
            stop_detail("graceful"),
        ),
        option(
            OP_KILL,
            "session: Kill".into(),
            Some(kill),
            stop_detail("force"),
        ),
    ];
    if offers_full_permissions(ops.harness) {
        options.push(if ops.full_permissions {
            option(
                OP_PERMISSIONS,
                "session: Normal permissions".into(),
                Some(permissions),
                Some("permission prompts again · restarts the session".into()),
            )
        } else {
            option(
                OP_PERMISSIONS,
                "session: Full permissions".into(),
                Some(permissions),
                Some("no permission prompts · restarts the session".into()),
            )
        });
    }
    if let Some(next) = ops.next {
        options.push(option(
            OP_HARNESS,
            format!("session: Switch to {}", harness_label(next)),
            None,
            Some("Tab".into()),
        ));
    }
    options.extend(
        entries
            .iter()
            .filter(|entry| ops.others.contains(&entry.selection))
            .map(|entry| {
                option(
                    &format!("{OTHER_SESSION}{}", session_value(&entry.selection)),
                    format!(
                        "other sessions: {}",
                        session_row_label(
                            entry.selection.harness,
                            &entry.display_name,
                            &entry.session(),
                            entry.is_live,
                        )
                    ),
                    None,
                    None,
                )
            }),
    );
    options
}

/// The stable identity of a session: the conversation, else the live slot,
/// else the harness's next new session.
pub fn session_value(selection: &SessionSelection) -> String {
    let harness = selection.harness.as_str();
    match (&selection.mode, &selection.session_id, &selection.live_slot) {
        (SessionMode::New, _, _) => format!("new:{harness}"),
        (_, Some(id), _) => format!("session:{harness}:{id}"),
        (_, None, Some(slot)) => format!("slot:{}", slot.id),
        (_, None, None) => format!(
            "unnamed:{harness}:{}",
            selection.managed_name.as_deref().unwrap_or_default()
        ),
    }
}

/// The other live session an option value names.
pub fn other_session<'a>(ops: &'a SessionOps, value: &str) -> Option<&'a SessionSelection> {
    let value = value.strip_prefix(OTHER_SESSION)?;
    ops.others
        .iter()
        .find(|selection| session_value(selection) == value)
}

/// `Shift+F12`: the harnesses visible on the row's host, cursor on that
/// host's persisted primary.
pub(super) fn harness_menu(board: &Board, key: &str) -> LocalMenu {
    let Some(row) = board.rows.iter().find(|row| row.key == key) else {
        return LocalMenu::Notice(ROW_GONE.into());
    };
    let display = row_display(board, row);
    if display.harnesses.is_empty() {
        return LocalMenu::Notice("all agent harnesses are hidden in configuration".into());
    }
    LocalMenu::modal(harness_picker(
        key.to_owned(),
        &display.harnesses,
        display.primary,
    ))
}

/// The harness chooser over the visible harnesses, starting on `primary`.
pub fn harness_picker(
    key: String,
    visible: &[wt_core::HarnessId],
    primary: Option<wt_core::HarnessId>,
) -> UiModal {
    UiModal::Picker {
        action: PickerAction::Harness { key },
        title: "Start agent".into(),
        selected: primary
            .and_then(|primary| visible.iter().position(|id| *id == primary))
            .unwrap_or(0),
        options: visible
            .iter()
            .map(|&id| PickerOption {
                value: Some(id.as_str().into()),
                label: harness_label(id).into(),
                chord: Some(harness_letter(id)),
                note: None,
                verify_after_merge: None,
                verify_in: None,
                detail: None,
                group: None,
            })
            .collect(),
    }
}

/// `Shift+F10`/`Shift+F11`: confirm stopping the shell or diff terminal of a
/// worktree, naming the exact tmux identity the stop must match. A terminal
/// whose process exited, kept by tmux for inspection, is listed too.
pub(super) fn stop_terminal_menu(board: &Board, key: &str, target: SessionTarget) -> LocalMenu {
    if !matches!(target, SessionTarget::Shell | SessionTarget::Diff) {
        return LocalMenu::Notice("only shell and diff sessions use terminal stop".into());
    }
    let Some(row) = board.rows.iter().find(|row| row.key == key) else {
        return LocalMenu::Notice(ROW_GONE.into());
    };
    if row.is_main {
        return LocalMenu::Notice("terminal stop requires a worktree".into());
    }
    let Some(terminals) = board.terminals.get(key) else {
        return host_unknown(board, row, "terminal list", Some(wt_core::Domain::Sessions));
    };
    match terminals.iter().find(|terminal| terminal.target == target) {
        Some(terminal) => LocalMenu::modal(stop_terminal_confirm(row, terminal)),
        None => LocalMenu::Notice(format!("No {} session is running", terminal_label(target))),
    }
}

/// The stop confirmation for one exact shell or diff terminal.
fn stop_terminal_confirm(row: &crate::BoardRow, terminal: &crate::TerminalSlotView) -> UiModal {
    let target = terminal.target;
    UiModal::Confirm {
        title: format!(
            "Stop the {} session of {}?",
            terminal_label(target),
            row.name()
        ),
        lines: vec![
            terminal.name.clone(),
            if terminal.retained {
                "Its process has exited; closing it discards the output kept for inspection."
            } else if target == SessionTarget::Shell {
                "Processes running in this shell will stop."
            } else {
                "The diff viewer will restart fresh next time."
            }
            .into(),
        ],
        action: ConfirmAction::StopTerminal {
            key: row.key.clone(),
            target,
            session_id: terminal.id.clone(),
            created_at: terminal.created_at,
        },
        cancel_key: None,
    }
}

/// `shell` or `diff`.
pub fn terminal_label(target: SessionTarget) -> &'static str {
    if target == SessionTarget::Diff {
        "diff"
    } else {
        "shell"
    }
}

/// One resumable session row: the harness, the session name, and its state
/// in the details pane's words. A session whose process is gone reads not
/// running whatever its transcript last said.
fn session_row_label(
    harness: wt_core::HarnessId,
    name: &str,
    state: &wt_core::SessionState,
    live: bool,
) -> String {
    let status = if live {
        crate::session_state::words_live(state, true, None)
    } else {
        "not running".to_owned()
    };
    format!("{} / {name} · {status}", harness_label(harness))
}

/// Display name for a harness.
pub fn harness_label(harness: wt_core::HarnessId) -> &'static str {
    match harness {
        wt_core::HarnessId::Claude => "Claude Code",
        wt_core::HarnessId::Codex => "Codex",
        wt_core::HarnessId::Opencode => "OpenCode",
        wt_core::HarnessId::Pi => "Pi",
    }
}

/// Quick-pick letter for each harness.
pub fn harness_letter(harness: wt_core::HarnessId) -> char {
    match harness {
        wt_core::HarnessId::Claude => 'c',
        wt_core::HarnessId::Codex => 'x',
        wt_core::HarnessId::Opencode => 'o',
        wt_core::HarnessId::Pi => 'p',
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoardRow, DisplayPolicy, TerminalSlotView};
    use wt_core::HarnessId;

    fn entry(harness: HarnessId, id: &str, live: bool, slot: Option<&str>) -> SessionMenuEntry {
        SessionMenuEntry {
            slot: false,
            selection: SessionSelection {
                key: Some("one".into()),
                target: SessionTarget::Harness,
                harness,
                session_id: Some(id.into()),
                live_slot: slot.map(|id| crate::LiveSessionIdentity {
                    id: id.into(),
                    created_at: 1,
                }),
                managed_name: None,
                mode: SessionMode::Resume,
                live,
                seen_live: None,
            },
            display_name: id.into(),
            state: live.then(|| "Working".into()),
            is_live: live,
            last_active_ms: Some(1),
            attached: false,
            live_status: false,
            session_state: None,
        }
    }

    fn board(entries: Vec<SessionMenuEntry>) -> Board {
        Board {
            rows: vec![BoardRow {
                key: "one".into(),
                slug: "one".into(),
                ..Default::default()
            }],
            display: DisplayPolicy {
                harnesses: vec![HarnessId::Claude, HarnessId::Codex],
                primary: Some(HarnessId::Codex),
                ..Default::default()
            },
            session_menus: [("one".to_owned(), entries)].into_iter().collect(),
            ..Default::default()
        }
    }

    /// A row of the host `builder` as the fleet board lists it, with that
    /// host's own policy.
    fn remote(mut board: Board) -> Board {
        board.rows[0].host = Some("builder".into());
        board.host_display.insert(
            "builder".into(),
            DisplayPolicy {
                harnesses: vec![HarnessId::Pi],
                primary: Some(HarnessId::Pi),
                ..Default::default()
            },
        );
        board
    }

    fn picker(menu: LocalMenu) -> (UiModal, Option<Box<UiAction>>) {
        let LocalMenu::Modal { modal, warm, .. } = menu else {
            panic!("expected a board picker, got {menu:?}")
        };
        (*modal, warm)
    }

    fn values(modal: &UiModal) -> Vec<String> {
        let UiModal::Picker { options, .. } = modal else {
            panic!()
        };
        options
            .iter()
            .map(|option| option.value.clone().unwrap())
            .collect()
    }

    fn shell(retained: bool) -> TerminalSlotView {
        TerminalSlotView {
            target: SessionTarget::Shell,
            name: "one-shell".into(),
            id: "$7".into(),
            created_at: 42,
            retained,
        }
    }

    #[test]
    fn every_board_is_answered_without_a_host() {
        let sessions = UiAction::PrepareSessions {
            key: Some("one".into()),
            target: SessionTarget::Harness,
        };
        let slot = UiAction::PrepareSessions {
            key: None,
            target: SessionTarget::Manager,
        };
        let harnesses = UiAction::PrepareHarnesses { key: "one".into() };
        let stop = UiAction::PrepareStopTerminal {
            key: "one".into(),
            target: SessionTarget::Shell,
        };
        let empty = Board::default();
        // A row with nothing prepared: its host has not read tmux yet.
        let unread = Board {
            session_menus: Default::default(),
            ..board(vec![])
        };
        for action in [&sessions, &slot, &harnesses, &stop] {
            assert!(action.is_board_menu(), "{action:?}");
            for board in [&empty, &unread, &remote(unread.clone())] {
                assert!(
                    matches!(action.menu(board), crate::Menu::Local(_)),
                    "{action:?}"
                );
            }
        }
        assert_eq!(
            sessions_menu(&empty, Some("one"), SessionTarget::Harness),
            LocalMenu::Notice(ROW_GONE.into())
        );
        assert_eq!(
            sessions_menu(&empty, None, SessionTarget::Manager),
            LocalMenu::Notice("actions are still loading".into())
        );
        assert_eq!(
            sessions_menu(&unread, Some("one"), SessionTarget::Harness),
            LocalMenu::NotYet(
                "session list not loaded yet".into(),
                Some(wt_core::Domain::Sessions)
            )
        );
        assert_eq!(
            stop_terminal_menu(&unread, "one", SessionTarget::Shell),
            LocalMenu::NotYet(
                "terminal list not loaded yet".into(),
                Some(wt_core::Domain::Sessions)
            )
        );
        // A host that cannot be reached is named, not waited for.
        let mut lost = remote(unread.clone());
        lost.host_errors
            .insert("builder".into(), "SSH disconnected".into());
        assert_eq!(
            sessions_menu(&lost, Some("one"), SessionTarget::Harness),
            LocalMenu::Notice("session list unknown: SSH disconnected".into())
        );
        assert_eq!(
            stop_terminal_menu(&lost, "one", SessionTarget::Diff),
            LocalMenu::Notice("terminal list unknown: SSH disconnected".into())
        );
        let mut main = unread;
        main.rows[0].is_main = true;
        assert!(matches!(
            sessions_menu(&main, Some("one"), SessionTarget::Harness),
            LocalMenu::Notice(_)
        ));
        assert!(matches!(
            stop_terminal_menu(&main, "one", SessionTarget::Shell),
            LocalMenu::Notice(_)
        ));
    }

    fn ops(modal: &UiModal) -> &SessionOps {
        let UiModal::Picker {
            action:
                PickerAction::Actions {
                    sessions: Some(ops),
                    ..
                },
            ..
        } = modal
        else {
            panic!("expected session ops, got {modal:?}")
        };
        ops
    }

    fn title(modal: &UiModal) -> &str {
        let UiModal::Picker { title, .. } = modal else {
            panic!()
        };
        title
    }

    fn own(harness: HarnessId, live: bool, slot: Option<&str>) -> SessionMenuEntry {
        SessionMenuEntry {
            slot: true,
            ..entry(harness, harness.as_str(), live, slot)
        }
    }

    fn row_menu(board: &Board) -> UiModal {
        picker(sessions_menu(board, Some("one"), SessionTarget::Harness)).0
    }

    #[test]
    fn row_palette_lists_ops_then_other_live_sessions_with_stable_values() {
        let mut board = board(vec![
            own(HarnessId::Claude, true, Some("$1")),
            own(HarnessId::Codex, false, None),
            entry(HarnessId::Claude, "named", true, Some("$2")),
            // An old conversation: no longer offered.
            entry(HarnessId::Claude, "old", false, None),
        ]);
        board
            .session_harness
            .insert("one".into(), HarnessId::Claude);
        let (modal, warm) = picker(sessions_menu(&board, Some("one"), SessionTarget::Harness));
        assert_eq!(
            values(&modal),
            vec![
                OP_ATTACH,
                OP_FRESH,
                OP_BACK,
                OP_CLOSE,
                OP_KILL,
                OP_PERMISSIONS,
                OP_HARNESS,
                "session:session:claude:named",
                crate::OPEN_EDITOR_ACTION_ID,
            ]
        );
        assert!(!values(&modal).iter().any(|value| value.starts_with("new:")));
        assert_eq!(
            title(&modal),
            format!(
                "Sessions · {} · Claude Code · working",
                wt_core::worktree_ledger_label("one")
            )
        );
        let UiModal::Picker { options, .. } = &modal else {
            panic!()
        };
        assert_eq!(options[0].label, "session: Attach");
        assert_eq!(options[5].label, "session: Full permissions");
        assert_eq!(options[6].label, "session: Switch to Codex");
        assert_eq!(
            options[7].label,
            "other sessions: Claude Code / named · working"
        );
        let chords: Vec<_> = options.iter().filter_map(|option| option.chord).collect();
        assert_eq!(chords, ['n', 'r', 'd', 'x', 'p', 'z']);
        let ops = ops(&modal);
        assert_eq!(ops.harness, HarnessId::Claude);
        assert_eq!(ops.next, Some(HarnessId::Codex));
        assert_eq!(
            ops.own
                .as_ref()
                .and_then(|own| own.live_slot.as_ref())
                .map(|slot| slot.id.as_str()),
            Some("$1")
        );
        // Starting is offered beside every live Claude slot shown.
        assert_eq!(
            ops.start.seen_live,
            Some(crate::Seen(vec!["$1".to_owned(), "$2".to_owned()]))
        );
        assert_eq!(ops.others.len(), 1);
        assert_eq!(
            other_session(ops, "session:session:claude:named")
                .and_then(|s| s.session_id.as_deref()),
            Some("named")
        );
        assert_eq!(
            warm.as_deref(),
            Some(&UiAction::DiscoverSessions {
                key: Some("one".into()),
                target: SessionTarget::Harness,
            })
        );
    }

    #[test]
    fn row_palette_targets_the_sticky_harness_then_the_primary_then_the_first() {
        let mut board = board(vec![own(HarnessId::Claude, true, Some("$1"))]);
        // No recorded harness: the row's primary, whose slot is not running.
        let modal = row_menu(&board);
        let ops = ops(&modal).clone();
        assert_eq!(ops.harness, HarnessId::Codex);
        assert_eq!(ops.own, None);
        assert_eq!(ops.next, Some(HarnessId::Claude));
        assert_eq!(ops.start.mode, SessionMode::New);
        assert_eq!(ops.start.seen_live, Some(crate::Seen(Vec::new())));
        assert!(title(&modal).ends_with(" · Codex · not running"));
        let UiModal::Picker { options, .. } = &modal else {
            panic!()
        };
        assert_eq!(options[0].label, "session: Start");
        assert_eq!(options[3].detail.as_deref(), Some("(not running)"));
        // The harness its host says F12 uses there wins.
        board
            .session_harness
            .insert("one".into(), HarnessId::Claude);
        assert_eq!(ops_of(&board).harness, HarnessId::Claude);
        // A recorded harness this host hides is not targeted.
        board.display.harnesses = vec![HarnessId::Codex];
        assert_eq!(ops_of(&board).harness, HarnessId::Codex);
        assert_eq!(ops_of(&board).next, None);
        // No primary: the first visible harness.
        board.session_harness.clear();
        board.display.harnesses = vec![HarnessId::Pi, HarnessId::Claude];
        board.display.primary = None;
        assert_eq!(ops_of(&board).harness, HarnessId::Pi);
        // Every harness hidden: nothing to target.
        board.display.harnesses.clear();
        assert!(matches!(
            sessions_menu(&board, Some("one"), SessionTarget::Harness),
            LocalMenu::Notice(_)
        ));
    }

    /// `p` is offered for the harnesses wt can start without prompts; its
    /// label, detail and the title follow the target's recorded state, and
    /// its value stays the same either way so a rebuild keeps the cursor.
    #[test]
    fn the_permissions_op_follows_the_targets_state_where_the_harness_has_one() {
        let mut board = board(vec![own(HarnessId::Claude, true, Some("$1"))]);
        board
            .session_harness
            .insert("one".into(), HarnessId::Claude);
        let option_of = |modal: &UiModal| {
            let UiModal::Picker { options, .. } = modal else {
                panic!()
            };
            options
                .iter()
                .find(|option| option.value.as_deref() == Some(OP_PERMISSIONS))
                .cloned()
        };
        let off = row_menu(&board);
        let option = option_of(&off).unwrap();
        assert_eq!(option.label, "session: Full permissions");
        assert_eq!(
            option.detail.as_deref(),
            Some("no permission prompts · restarts the session")
        );
        assert_eq!(option.chord, Some('p'));
        assert!(!ops(&off).full_permissions);
        assert!(!title(&off).contains("full permissions"));

        board.session_full_permissions.insert("one".into());
        let on = row_menu(&board);
        let option = option_of(&on).unwrap();
        assert_eq!(option.label, "session: Normal permissions");
        assert_eq!(
            option.detail.as_deref(),
            Some("permission prompts again · restarts the session")
        );
        assert!(ops(&on).full_permissions);
        assert!(
            title(&on).ends_with("· Claude Code · full permissions · working"),
            "{}",
            title(&on)
        );
        assert_eq!(values(&off), values(&on));

        // Codex has prompts to turn off; Pi and OpenCode are not offered it.
        for (harness, offered) in [
            (HarnessId::Codex, true),
            (HarnessId::Pi, false),
            (HarnessId::Opencode, false),
        ] {
            let mut board = board.clone();
            board.display.harnesses = vec![harness];
            board.display.primary = Some(harness);
            board.session_harness.insert("one".into(), harness);
            board
                .session_menus
                .insert("one".into(), vec![own(harness, false, None)]);
            let modal = row_menu(&board);
            assert_eq!(option_of(&modal).is_some(), offered, "{harness:?}");
            assert_eq!(
                title(&modal).contains("full permissions"),
                offered,
                "{harness:?}"
            );
        }
    }

    fn ops_of(board: &Board) -> SessionOps {
        ops(&row_menu(board)).clone()
    }

    #[test]
    fn a_remote_rows_menus_use_its_hosts_entries_and_harnesses() {
        let live = own(HarnessId::Pi, true, Some("$1"));
        let board = remote(board(vec![live]));
        let (modal, warm) = picker(sessions_menu(&board, Some("one"), SessionTarget::Harness));
        // That host hides every harness but Pi; this machine's list is not
        // offered for its rows, and with one harness there is no switch.
        let ops = ops(&modal);
        assert_eq!(ops.harness, HarnessId::Pi);
        assert_eq!(ops.next, None);
        assert!(!values(&modal).contains(&OP_HARNESS.to_owned()));
        assert_eq!(
            ops.start.seen_live,
            Some(crate::Seen(vec!["$1".to_owned()]))
        );
        // The background read is routed to the row's host by its key.
        assert_eq!(
            warm.as_deref(),
            Some(&UiAction::DiscoverSessions {
                key: Some("one".into()),
                target: SessionTarget::Harness,
            })
        );
        let (modal, _) = picker(harness_menu(&board, "one"));
        let UiModal::Picker {
            options, selected, ..
        } = modal
        else {
            panic!()
        };
        assert_eq!(selected, 0);
        assert_eq!(
            options
                .iter()
                .map(|option| option.value.clone().unwrap())
                .collect::<Vec<_>>(),
            ["pi"]
        );
    }

    #[test]
    fn a_rows_palette_offers_its_continue_editor_and_custom_actions() {
        let mut board = board(vec![]);
        board.display.actions = crate::menus::palette::fixtures::catalog();
        let modal = row_menu(&board);
        let UiModal::Picker { options, .. } = &modal else {
            panic!()
        };
        let tail: Vec<_> = options
            .iter()
            .skip_while(|option| {
                option
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("op:"))
            })
            .map(|option| (option.value.clone().unwrap(), option.chord))
            .collect();
        // No compact is configured for rows; teardown and the rest stay on `!`.
        assert_eq!(
            tail,
            [
                ("agent-continue".to_owned(), Some('g')),
                (crate::OPEN_EDITOR_ACTION_ID.to_owned(), Some('z')),
                (crate::CUSTOM_ACTION_ID.to_owned(), Some('c')),
            ]
        );
    }

    #[test]
    fn slot_palettes_and_m_carry_the_same_ops_beside_their_actions() {
        let mut board = crate::menus::palette::fixtures::board();
        board.display.harnesses = vec![HarnessId::Claude, HarnessId::Codex];
        let wt = ActionSurface::Slot {
            target: SessionTarget::WtSource,
        };
        let manager = ActionSurface::Manager {
            key: Some("one".into()),
        };
        // Before the slot's sessions are read: the actions, and one row
        // that says why there are no ops yet.
        for surface in [&wt, &manager] {
            let LocalMenu::Modal { modal, warm, .. } =
                super::super::palette::local(&board, surface)
            else {
                panic!()
            };
            let UiModal::Picker {
                action: PickerAction::Actions { sessions, .. },
                options,
                ..
            } = *modal
            else {
                panic!()
            };
            assert_eq!(sessions, None);
            assert_eq!(options[0].value.as_deref(), Some(OP_UNAVAILABLE));
            assert_eq!(
                options[0].detail.as_deref(),
                Some("(session list not loaded yet)")
            );
            assert!(warm.is_some());
        }
        for target in [SessionTarget::WtSource, SessionTarget::Manager] {
            board.session_menus.insert(
                session_menu_key(None, target),
                vec![SessionMenuEntry {
                    selection: SessionSelection {
                        key: None,
                        target,
                        ..own(HarnessId::Claude, true, Some("$9")).selection
                    },
                    ..own(HarnessId::Claude, true, Some("$9"))
                }],
            );
        }
        let chords = |surface: &ActionSurface| {
            let LocalMenu::Modal { modal, .. } = super::super::palette::local(&board, surface)
            else {
                panic!()
            };
            let UiModal::Picker { options, title, .. } = &*modal else {
                panic!()
            };
            let ops = ops(&modal).clone();
            (
                title.clone(),
                options
                    .iter()
                    .filter_map(|option| Some((option.chord?, option.value.clone()?)))
                    .collect::<Vec<_>>(),
                ops,
            )
        };
        let (title, keys, ops) = chords(&wt);
        assert_eq!(title, "wt commands · Claude Code · working");
        assert_eq!(ops.key, None);
        assert_eq!(ops.target, SessionTarget::WtSource);
        assert!(ops.own.is_some());
        let letters: String = keys.iter().map(|(chord, _)| *chord).collect();
        assert_eq!(letters, "nrdxpgmzc");
        let (title, keys, ops) = chords(&manager);
        assert_eq!(title, "Manager commands · Claude Code · working");
        assert_eq!(ops.target, SessionTarget::Manager);
        // The fleet plays keep their letters; the ops take capitals.
        let find = |id: &str| keys.iter().find(|(_, value)| value == id).map(|(c, _)| *c);
        assert_eq!(find(OP_FRESH), Some('N'));
        assert_eq!(find(OP_BACK), Some('R'));
        assert_eq!(find(OP_CLOSE), Some('D'));
        assert_eq!(find(OP_KILL), Some('X'));
        assert_eq!(find(OP_PERMISSIONS), Some('P'));
        assert_eq!(find("manager-digest"), Some('d'));
        assert_eq!(find("manager-ask-row"), Some('r'));
        assert_eq!(find("manager-compact"), Some('m'));
        assert_eq!(find(crate::CUSTOM_ACTION_ID), Some('c'));
        let mut seen = std::collections::BTreeSet::new();
        assert!(
            keys.iter().all(|(chord, _)| seen.insert(*chord)),
            "{keys:?}"
        );
        // `PrepareSessions` for a slot opens that slot's palette.
        assert_eq!(
            sessions_menu(&board, None, SessionTarget::WtSource),
            super::super::palette::local(&board, &wt)
        );
    }

    #[test]
    fn values_survive_reordering_and_liveness_changes() {
        let named = entry(HarnessId::Codex, "abc", true, Some("$1"));
        let mut before = board(vec![named.clone()]);
        let mut after = board(vec![own(HarnessId::Codex, true, Some("$3")), named]);
        before
            .session_harness
            .insert("one".into(), HarnessId::Codex);
        after.session_harness.insert("one".into(), HarnessId::Codex);
        let (before, after) = (row_menu(&before), row_menu(&after));
        let value = "session:session:codex:abc";
        assert!(values(&before).contains(&value.to_owned()));
        assert!(values(&after).contains(&value.to_owned()));
        assert_eq!(
            other_session(ops(&before), value),
            other_session(ops(&after), value)
        );
        assert!(other_session(ops(&after), "session:session:codex:gone").is_none());
        // The attach row is the same choice whether it starts or attaches.
        assert_eq!(values(&before)[0], values(&after)[0]);
    }

    #[test]
    fn harness_picker_starts_on_the_persisted_primary() {
        let (modal, _) = picker(harness_menu(&board(vec![]), "one"));
        let UiModal::Picker {
            action,
            options,
            selected,
            ..
        } = modal
        else {
            panic!()
        };
        assert_eq!(action, PickerAction::Harness { key: "one".into() });
        assert_eq!(selected, 1);
        assert_eq!(
            options
                .iter()
                .map(|option| (option.value.clone().unwrap(), option.chord))
                .collect::<Vec<_>>(),
            vec![("claude".into(), Some('c')), ("codex".into(), Some('x'))]
        );
        assert_eq!(
            harness_menu(&Board::default(), "one"),
            LocalMenu::Notice(ROW_GONE.into())
        );
        let mut hidden = board(vec![]);
        hidden.display.harnesses.clear();
        assert!(matches!(harness_menu(&hidden, "one"), LocalMenu::Notice(_)));
    }

    #[test]
    fn session_rows_name_the_harness_and_state() {
        let state = |word: Option<&str>, live| crate::session_state::legacy(word, true, live, 0);
        assert_eq!(
            session_row_label(
                HarnessId::Claude,
                "main",
                &state(Some("Working"), true),
                true
            ),
            "Claude Code / main · working"
        );
        assert_eq!(
            session_row_label(HarnessId::Claude, "bg", &state(Some("Polling"), true), true),
            "Claude Code / bg · finished · 1 background command"
        );
        assert_eq!(
            session_row_label(HarnessId::Codex, "abc", &state(None, true), true),
            "Codex / abc · live · state not known yet"
        );
        assert_eq!(
            session_row_label(HarnessId::Opencode, "abc", &state(None, false), false),
            "OpenCode / abc · not running"
        );
        assert_eq!(
            session_row_label(HarnessId::Claude, "old", &state(Some("Idle"), false), false),
            "Claude Code / old · not running"
        );
    }

    #[test]
    fn stop_terminal_confirms_the_exact_slot_or_reports_none() {
        let mut board = board(vec![]);
        board.terminals.insert("one".into(), vec![shell(false)]);
        let confirm = |board: &Board| {
            let LocalMenu::Modal { modal, .. } =
                stop_terminal_menu(board, "one", SessionTarget::Shell)
            else {
                panic!()
            };
            let UiModal::Confirm {
                title,
                lines,
                action,
                ..
            } = *modal
            else {
                panic!()
            };
            (title, lines, action)
        };
        let (title, lines, action) = confirm(&board);
        assert_eq!(title, "Stop the shell session of one?");
        assert_eq!(lines[0], "one-shell");
        assert_eq!(lines[1], "Processes running in this shell will stop.");
        let stop = ConfirmAction::StopTerminal {
            key: "one".into(),
            target: SessionTarget::Shell,
            session_id: "$7".into(),
            created_at: 42,
        };
        assert_eq!(action, stop);
        // A remote row confirms the identity its own host listed.
        assert_eq!(confirm(&remote(board.clone())).2, stop);
        // A pane kept after its process exited stops by the same identity.
        board.terminals.insert("one".into(), vec![shell(true)]);
        let (_, lines, action) = confirm(&board);
        assert!(lines[1].starts_with("Its process has exited"), "{lines:?}");
        assert_eq!(action, stop);
        // The inventory was read and holds no such terminal.
        assert_eq!(
            stop_terminal_menu(&board, "one", SessionTarget::Diff),
            LocalMenu::Notice("No diff session is running".into())
        );
        assert_eq!(
            stop_terminal_menu(&board, "one", SessionTarget::Harness),
            LocalMenu::Notice("only shell and diff sessions use terminal stop".into())
        );
    }
}
