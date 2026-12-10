//! `S`: restack every stack of a section or of the whole board whose agents
//! are not at work, built from the board.
//!
//! A stack is the unit: a standalone row is a stack of one, and a stack is
//! restacked from its first row, in one restack, only when no row of it has
//! an agent at work. It reads the evidence `C` reads, for a restack: only a
//! session whose turn is over (or no session) lets its stack run. One that
//! works, runs a command, asks a question, waits for an approval or whose
//! state is not known blocks it (`IdleKind::is_idle`). A terminal
//! attached to a finished session does not block, and is named. Landed
//! rows are never restacked, though their agents are checked like the
//! rest's, since the restack locks them too.
//! A stack is offered only when the board shows it needs a restack
//! (`needs_restack`); one it shows up to date is counted and left alone.
//! The engine still decides for real, after a fetch: a stack the board
//! thought behind that is current is a cheap no-op. The owning host checks
//! every stack again under its locks before it starts.

use std::collections::BTreeMap;

use super::host_unknown;
use super::idle::{eligible, scope_rows};
use crate::{
    Board, BoardRow, ConfirmAction, IdleScope, LocalMenu, PickerAction, PickerOption,
    RestackMember, RestackUnit, UiModal,
};
use wt_core::session_state::{KeptReason, PendingUnknown};

/// What `R` on `key` would find when the board shows every live member
/// of its stack on its base: the toast that says so instead of starting a
/// run. `None` when anything is unread or behind, or the row is landed: the
/// host decides those.
pub(crate) fn restack_nothing_to_do(board: &Board, key: &str) -> Option<String> {
    let row = board.rows.iter().find(|row| row.key == key)?;
    if row.is_main || landed(row) {
        return None;
    }
    let (units, _) = units(board, &[row]);
    let unit = units.into_iter().next()?;
    (unit.verdict == Verdict::UpToDate).then(|| match unit.rows.len() {
        1 => "Restack: nothing to do, 1 worktree already on its base".to_owned(),
        count => format!("Restack: nothing to do, {count} worktrees already on their base"),
    })
}

/// How a whole stack is judged.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Restack,
    /// Nothing for a restack to do, as the board shows it.
    UpToDate,
    Skip(String),
}

struct Unit<'a> {
    /// Root first, in board order.
    rows: Vec<&'a BoardRow>,
    /// Landed members, left out of the restack.
    landed: usize,
    /// Finished agent sessions a terminal is attached to.
    attached: Vec<String>,
    verdict: Verdict,
}

fn landed(row: &BoardRow) -> bool {
    row.owed_phase.is_some() || row.git.landed_on.is_some()
}

/// The root of the stack \`row\` is drawn in.
fn root_of<'a>(board: &'a Board, row: &'a BoardRow) -> &'a BoardRow {
    let mut at = row;
    for _ in 0..board.rows.len() {
        match at
            .stack_parent
            .as_deref()
            .and_then(|parent| board.rows.iter().find(|row| row.key == parent))
        {
            Some(parent) => at = parent,
            None => break,
        }
    }
    at
}

/// Why one member blocks its stack, if it does, and the attached slots it
/// does not block on. A landed member is not restacked, so only its agents
/// are read.
fn member_blocks(board: &Board, row: &BoardRow, attached: &mut Vec<String>) -> Option<String> {
    let name = &row.slug;
    if !landed(row)
        && let Some(why) = row_blocks(row)
    {
        return Some(why);
    }
    // Its stack would stop at the same place again.
    if let Some(handoff) = crate::RestackHandoff::unanswered(board, row) {
        return Some(format!(
            "{name} was already handed to its agent ({}) and has not answered",
            handoff.reason
        ));
    }
    let Some(entries) = board.session_menus.get(&row.key) else {
        return Some(
            match host_unknown(board, row, "sessions", Some(wt_core::Domain::Sessions)) {
                LocalMenu::Notice(text) => format!("{name}: {text}"),
                _ => format!("{name}: sessions not loaded yet"),
            },
        );
    };
    for entry in entries.iter().filter(|entry| eligible(entry)) {
        match entry.session().restack_blocks() {
            None => {
                if entry.attached {
                    attached.push(format!("{name} · {}", entry.display_name));
                }
            }
            Some(kept) => return Some(format!("{name}: an agent {}", blocking(kept))),
        }
    }
    None
}

/// `KeptReason` as what an agent is or has, after "an agent".
fn blocking(kept: KeptReason) -> String {
    match kept {
        KeptReason::Working => "is working".into(),
        KeptReason::AwaitingUser(_) => format!("is {}", kept.text()),
        KeptReason::Starting => "is still starting".into(),
        KeptReason::Background => "is running background work".into(),
        KeptReason::Scheduled => "has a scheduled wake".into(),
        KeptReason::PendingUnknown(
            why @ (PendingUnknown::NoHooks | PendingUnknown::AutoResume),
        ) => why.words().into(),
        KeptReason::PendingUnknown(why) => format!("has {}", why.words()),
        KeptReason::Queued => "has a queued message".into(),
        KeptReason::Errored => "stopped on an error".into(),
        KeptReason::Exited => "is not running".into(),
        KeptReason::Unknown | KeptReason::Attached | KeptReason::Draft => {
            "is live, its state not known".into()
        }
    }
}

/// Whether a live member needs a restack, as the board shows it: behind
/// its recorded base, or that is not read yet; recorded on a base other
/// than the one it should now be on (its parent's work landed, or the
/// parent was removed or renamed, so it moves onto the next live ancestor
/// or the trunk, which `base_behind` against the old base cannot show); or
/// holding commits its origin branch lacks, which the restack's push sends.
fn needs_restack(board: &Board, row: &BoardRow) -> bool {
    if row.git.base_behind.is_none_or(|behind| behind > 0) {
        return true;
    }
    // A remote row's trunk is its host's.
    let trunk = row
        .host
        .as_ref()
        .and_then(|host| board.host_display.get(host))
        .unwrap_or(&board.display)
        .trunk
        .as_str();
    let should_be = match row
        .stack_parent
        .as_deref()
        .and_then(|parent| board.rows.iter().find(|candidate| candidate.key == parent))
    {
        Some(parent) => parent.branch.as_str(),
        None => trunk,
    };
    // No record reads as the trunk, as the engine reads it.
    let recorded = row.base_branch.as_deref().unwrap_or(trunk);
    if recorded != should_be {
        return true;
    }
    row.git.upstream.is_some() && row.git.ahead.is_none_or(|ahead| ahead > 0)
}

/// Why the row itself, agents aside, cannot be restacked now.
fn row_blocks(row: &BoardRow) -> Option<String> {
    let name = &row.slug;
    if row.pending_creation {
        return Some(format!("{name} is still being created"));
    }
    if row.removal.is_some() {
        return Some(format!("{name} is being removed"));
    }
    if let Some(busy) = &row.busy {
        let what = if busy.label.is_empty() {
            &busy.op
        } else {
            &busy.label
        };
        return Some(format!("{name} is {what}"));
    }
    if row.action_running {
        return Some(format!("{name} runs an action"));
    }
    // The head is the witness the host compares under the stack's locks.
    if row.git.head_sha.is_none() {
        return Some(format!("{name}: its branch head is not read yet"));
    }
    None
}

/// The stacks with a member in \`rows\`, in board order of their roots. A
/// stack never spans hosts: its rows share their root's.
fn units<'a>(board: &'a Board, rows: &[&'a BoardRow]) -> (Vec<Unit<'a>>, usize) {
    let mut by_root: BTreeMap<String, ()> = BTreeMap::new();
    let mut roots = Vec::new();
    let mut landed_alone = 0;
    for row in rows {
        if row.is_main {
            continue;
        }
        let root = root_of(board, row);
        if by_root.insert(root.key.clone(), ()).is_none() {
            roots.push(root);
        }
    }
    let mut out = Vec::new();
    for root in roots {
        let members = board
            .rows
            .iter()
            .filter(|row| !row.is_main && std::ptr::eq(root_of(board, row), root))
            .collect::<Vec<_>>();
        // The root first, then the rest in board order.
        let mut ordered = vec![root];
        ordered.extend(members.iter().copied().filter(|row| row.key != root.key));
        let landed_count = ordered.iter().filter(|row| landed(row)).count();
        if landed_count == ordered.len() {
            landed_alone += landed_count;
            continue;
        }
        let mut attached = Vec::new();
        let rows = ordered
            .iter()
            .copied()
            .filter(|row| !landed(row))
            .collect::<Vec<_>>();
        // An up-to-date stack is left alone whatever its agents do.
        let verdict = if !rows.iter().any(|row| needs_restack(board, row)) {
            Verdict::UpToDate
        } else {
            match ordered
                .iter()
                .find_map(|row| member_blocks(board, row, &mut attached))
            {
                Some(why) => Verdict::Skip(why),
                None => Verdict::Restack,
            }
        };
        out.push(Unit {
            rows,
            landed: landed_count,
            attached,
            verdict,
        });
    }
    (out, landed_alone)
}

fn up_to_date(units: &[Unit<'_>]) -> usize {
    units
        .iter()
        .filter(|unit| unit.verdict == Verdict::UpToDate)
        .count()
}

fn landed_total(units: &[Unit<'_>], alone: usize) -> usize {
    alone + units.iter().map(|unit| unit.landed).sum::<usize>()
}

/// `3 to restack · 5 up to date · 2 skipped · 7 landed`, for a picker row.
fn counts(units: &[Unit<'_>], alone: usize) -> String {
    let restack = units
        .iter()
        .filter(|unit| unit.verdict == Verdict::Restack)
        .count();
    let current = up_to_date(units);
    let skipped = units
        .iter()
        .filter(|unit| matches!(unit.verdict, Verdict::Skip(_)))
        .count();
    let mut parts = vec![if restack == 0 {
        "none to restack".to_owned()
    } else {
        format!("{restack} to restack")
    }];
    if current > 0 {
        parts.push(format!("{current} up to date"));
    }
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    let landed = landed_total(units, alone);
    if landed > 0 {
        parts.push(format!("{landed} landed"));
    }
    parts.join(" · ")
}

/// `S`: the scopes to restack idle stacks in, the section under the cursor
/// first, so `S S` takes it.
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
        let (units, alone) = units(board, &rows);
        options.push(PickerOption {
            value: Some(scope.value()),
            label,
            chord: Some(match scope {
                IdleScope::Board => 'a',
                IdleScope::Section { .. } => 's',
            }),
            note: None,
            verify_after_merge: None,
            verify_in: None,
            detail: Some(counts(&units, alone)),
        });
    }
    LocalMenu::modal(UiModal::Picker {
        action: PickerAction::RestackIdle,
        title: "Restack stacks no agent is working in".into(),
        options,
        selected: 0,
    })
}

fn unit_name(unit: &Unit<'_>) -> String {
    let root = &unit.rows[0].slug;
    match unit.rows.len() {
        1 => root.clone(),
        n => format!(
            "{root} (+{} stacked: {})",
            n - 1,
            unit.rows[1..]
                .iter()
                .map(|row| row.slug.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Whether a stack's restack pushes, as the engine decides: a member whose
/// branch is on origin is pushed with a lease on the tip fetched there
/// (its local-only commits included), one never pushed is rebased here
/// only and no remote branch is created.
fn push_note(unit: &Unit<'_>) -> String {
    let pushed = unit
        .rows
        .iter()
        .filter(|row| row.git.upstream.is_some())
        .map(|row| row.slug.as_str())
        .collect::<Vec<_>>();
    match pushed.len() {
        0 => " (never pushed: rebased here only)".into(),
        n if n == unit.rows.len() => " (will push)".into(),
        _ => format!(
            " (will push {}; the rest are rebased here only)",
            pushed.join(", ")
        ),
    }
}

/// The confirmation for one scope: each stack it restacks, each it skips
/// with why, and what it leaves out.
pub(super) fn confirm_menu(board: &Board, scope: &IdleScope) -> LocalMenu {
    let Some((place, rows)) = scope_rows(board, scope) else {
        return LocalMenu::Notice("that section is no longer on the board".into());
    };
    let (units, alone) = units(board, &rows);
    let landed = landed_total(&units, alone);
    let restack = units
        .iter()
        .filter(|unit| unit.verdict == Verdict::Restack)
        .collect::<Vec<_>>();
    let skipped = units
        .iter()
        .filter_map(|unit| match &unit.verdict {
            Verdict::Skip(why) => Some((unit, why)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let current = up_to_date(&units);
    if restack.is_empty() {
        if skipped.is_empty() && current > 0 {
            let all = if current == 1 {
                "Its stack is"
            } else {
                "Every stack is"
            };
            let mut text = format!("Nothing to restack {place}: {all} up to date");
            if landed > 0 {
                text.push_str(&format!("; {landed} landed, skipped"));
            }
            return LocalMenu::Notice(text);
        }
        let mut text = format!("Nothing to restack {place}");
        let mut parts = Vec::new();
        if current > 0 {
            parts.push(format!("{current} up to date"));
        }
        if !skipped.is_empty() {
            parts.push(format!("{} skipped: {}", skipped.len(), skipped[0].1));
        }
        if landed > 0 {
            parts.push(format!("{landed} landed, skipped"));
        }
        if !parts.is_empty() {
            text.push_str("; ");
            text.push_str(&parts.join("; "));
        }
        return LocalMenu::Notice(text);
    }
    let mut lines = vec![
        format!(
            "{} stack{} to restack, each from its first worktree after a fetch; a few run at a time and the rest wait on their rows.",
            restack.len(),
            if restack.len() == 1 { "" } else { "s" }
        ),
        "A stack the engine cannot finish (a conflict, uncommitted changes, a rebase left mid-way, a refused push) goes to its agent with what it found; commits on origin that this checkout never had are only reported.".into(),
    ];
    for unit in &restack {
        lines.push(format!("Restack {}{}", unit_name(unit), push_note(unit)));
    }
    for (unit, why) in &skipped {
        // The root's reason starts with the name the line already begins with.
        let name = unit_name(unit);
        let why = why
            .strip_prefix(&format!("{}: ", unit.rows[0].slug))
            .unwrap_or(why);
        lines.push(format!("Keep {name}: {why}"));
    }
    if current > 0 {
        lines.push(format!(
            "{current} up to date, left as {}.",
            if current == 1 { "it is" } else { "they are" }
        ));
    }
    if landed > 0 {
        lines.push(format!("{landed} landed, skipped."));
    }
    let attached = restack
        .iter()
        .flat_map(|unit| unit.attached.iter().cloned())
        .collect::<Vec<_>>();
    if !attached.is_empty() {
        lines.push(format!(
            "A terminal is attached to {} (its agent's turn is over; it restacks anyway).",
            attached.join(", ")
        ));
    }
    let count = restack.len();
    LocalMenu::modal(UiModal::Confirm {
        title: format!(
            "Restack {count} stack{} {place}?",
            if count == 1 { "" } else { "s" }
        ),
        lines,
        action: ConfirmAction::RestackIdle {
            units: restack
                .iter()
                .map(|unit| RestackUnit {
                    members: unit
                        .rows
                        .iter()
                        .map(|row| RestackMember {
                            key: row.key.clone(),
                            branch: row.branch.clone(),
                            head: row.git.head_sha.clone(),
                        })
                        .collect(),
                })
                .collect(),
        },
        cancel_key: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BoardSection, GitPresentation, LiveSessionIdentity, Menu, SessionMenuEntry, SessionMode,
        SessionSelection, SessionTarget, UiAction,
    };
    use wt_core::HarnessId;

    fn row(key: &str, parent: Option<&str>) -> BoardRow {
        BoardRow {
            key: key.into(),
            slug: key.into(),
            branch: format!("feature/{key}"),
            base_branch: Some(parent.map_or_else(|| "main".to_owned(), |p| format!("feature/{p}"))),
            stack_parent: parent.map(str::to_owned),
            git: GitPresentation {
                head_sha: Some(format!("{key}-head")),
                upstream: Some(format!("origin/feature/{key}")),
                base_behind: Some(2),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// `Waiting` is how the board shows a finished turn, `Asking` an open
    /// one paused on a question or an approval.
    fn session(key: &str, state: &str, live_status: bool) -> SessionMenuEntry {
        SessionMenuEntry {
            slot: false,
            selection: SessionSelection {
                key: Some(key.into()),
                target: SessionTarget::Harness,
                harness: HarnessId::Claude,
                session_id: Some(format!("{key}-id")),
                live_slot: Some(LiveSessionIdentity {
                    id: format!("tmux-{key}"),
                    created_at: 1,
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
            live_status,
            session_state: None,
        }
    }

    /// Stacks: root <- child (child's agent works), solo (idle agent), quiet
    /// (no session), blind (sessions not read), landed (merged), and
    /// leaving (being removed).
    fn board() -> Board {
        let mut landed = row("landed", None);
        landed.owed_phase = Some(wt_core::OwedPhase::Done);
        let mut leaving = row("leaving", None);
        leaving.removal = Some(crate::RemovalView::default());
        Board {
            rows: vec![
                row("root", None),
                row("child", Some("root")),
                row("solo", None),
                row("quiet", None),
                row("blind", None),
                landed,
                leaving,
            ],
            sections: vec![
                BoardSection {
                    key: "Work".into(),
                    title: "Work".into(),
                    folded: false,
                    rows: vec![0, 1, 2],
                },
                BoardSection {
                    key: "Other".into(),
                    title: "Other".into(),
                    folded: false,
                    rows: vec![3, 4, 5, 6],
                },
            ],
            session_menus: [
                ("root".to_owned(), vec![session("root", "Waiting", true)]),
                ("child".to_owned(), vec![session("child", "Working", true)]),
                ("solo".to_owned(), vec![session("solo", "Waiting", true)]),
                ("quiet".to_owned(), Vec::new()),
                ("landed".to_owned(), Vec::new()),
                ("leaving".to_owned(), Vec::new()),
            ]
            .into(),
            display: crate::DisplayPolicy {
                trunk: "main".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Current on its base and on origin, as a just-restacked row reads.
    fn current(row: &mut BoardRow) {
        row.git.base_behind = Some(0);
        row.git.ahead = Some(0);
    }

    /// `R` on a stack the board shows current says so instead of starting
    /// a run; one member behind, or a landed row, leaves it to the host.
    #[test]
    fn r_on_a_current_stack_says_there_is_nothing_to_do() {
        let mut board = board();
        current(&mut board.rows[0]);
        assert_eq!(restack_nothing_to_do(&board, "child"), None);
        current(&mut board.rows[1]);
        let said = Some("Restack: nothing to do, 2 worktrees already on their base".to_owned());
        assert_eq!(restack_nothing_to_do(&board, "child"), said);
        assert_eq!(restack_nothing_to_do(&board, "root"), said);
        current(&mut board.rows[2]);
        assert_eq!(
            restack_nothing_to_do(&board, "solo").as_deref(),
            Some("Restack: nothing to do, 1 worktree already on its base")
        );
        current(&mut board.rows[5]);
        assert_eq!(restack_nothing_to_do(&board, "landed"), None);
    }

    /// A stack the board shows current is counted up to date and not
    /// dispatched, whatever its agents do; the rest are listed as before.
    #[test]
    fn a_just_restacked_stack_is_up_to_date_and_not_dispatched() {
        let mut board = board();
        for index in [0, 1, 2] {
            current(&mut board.rows[index]);
        }
        let (title, lines, units) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert_eq!(title, "Restack 1 stack on the board?");
        assert_eq!(
            units
                .iter()
                .map(|unit| unit.members[0].key.as_str())
                .collect::<Vec<_>>(),
            ["quiet"]
        );
        assert!(
            lines.contains(&"2 up to date, left as they are.".to_owned()),
            "{lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("root") || line.contains("solo")),
            "{lines:?}"
        );
        let LocalMenu::Modal { modal, .. } = scope_menu(&board, None) else {
            panic!("expected the scope picker")
        };
        let UiModal::Picker { options, .. } = *modal else {
            panic!("expected the scope picker")
        };
        assert_eq!(
            options[0].detail.as_deref(),
            Some("1 to restack · 2 up to date · 2 skipped · 1 landed")
        );
    }

    /// With every stack current, nothing is offered, and the notice says so.
    #[test]
    fn nothing_to_restack_when_every_stack_is_up_to_date() {
        let mut board = board();
        board.rows.truncate(3);
        board.sections.truncate(1);
        for index in [0, 1, 2] {
            current(&mut board.rows[index]);
        }
        assert_eq!(
            confirm_menu(&board, &IdleScope::Board),
            LocalMenu::Notice("Nothing to restack on the board: Every stack is up to date".into())
        );
    }

    /// The child of a squash-merged root is drawn with no parent, still
    /// recorded on the root's branch, and current against it: it must move
    /// onto the trunk. A member whose facts are not read yet needs it too,
    /// and so does one holding commits its origin branch lacks.
    #[test]
    fn a_member_off_its_due_base_or_unread_or_unpushed_needs_a_restack() {
        let mut board = board();
        board.rows.truncate(3);
        board.sections.truncate(1);
        board.rows[0].owed_phase = Some(wt_core::OwedPhase::Done);
        board.rows[1].stack_parent = None;
        for index in [1, 2] {
            current(&mut board.rows[index]);
        }
        board
            .session_menus
            .insert("child".into(), vec![session("child", "Waiting", true)]);
        let keys = |board: &Board| {
            confirm(confirm_menu(board, &IdleScope::Board))
                .2
                .iter()
                .map(|unit| unit.members[0].key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&board), ["child"]);
        board.rows[1].base_branch = Some("main".into());
        assert!(matches!(
            confirm_menu(&board, &IdleScope::Board),
            LocalMenu::Notice(_)
        ));
        for unknown in [
            |row: &mut BoardRow| row.git.base_behind = None,
            |row: &mut BoardRow| row.git.ahead = None,
            |row: &mut BoardRow| row.git.ahead = Some(1),
        ] {
            let mut board = board.clone();
            unknown(&mut board.rows[2]);
            assert_eq!(keys(&board), ["solo"]);
        }
    }

    fn confirm(menu: LocalMenu) -> (String, Vec<String>, Vec<RestackUnit>) {
        let LocalMenu::Modal { modal, .. } = menu else {
            panic!("expected a confirmation, got {menu:?}")
        };
        let UiModal::Confirm {
            title,
            lines,
            action: ConfirmAction::RestackIdle { units },
            ..
        } = *modal
        else {
            panic!("expected an idle-restack confirmation")
        };
        (title, lines, units)
    }

    /// A stack its root keeps names the root once, at the start of the line.
    #[test]
    fn a_stack_its_root_keeps_names_the_root_once() {
        let mut board = board();
        board
            .session_menus
            .insert("root".into(), vec![session("root", "Working", true)]);
        let (_, lines, _) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(
            lines.contains(&"Keep root (+1 stacked: child): an agent is working".to_owned()),
            "{lines:?}"
        );
    }

    #[test]
    fn a_stack_restacks_once_from_its_root_only_when_no_member_has_an_agent_at_work() {
        let (title, lines, units) = confirm(confirm_menu(&board(), &IdleScope::Board));
        assert_eq!(title, "Restack 2 stacks on the board?");
        // One unit per stack, root first; the busy child blocks its root.
        assert_eq!(
            units
                .iter()
                .map(|unit| unit
                    .members
                    .iter()
                    .map(|m| m.key.as_str())
                    .collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            [vec!["solo"], vec!["quiet"]]
        );
        assert_eq!(
            units[0].members[0],
            RestackMember {
                key: "solo".into(),
                branch: "feature/solo".into(),
                head: Some("solo-head".into()),
            }
        );
        assert!(
            lines.contains(&"Restack solo (will push)".to_owned()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"Restack quiet (will push)".to_owned()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"Keep root (+1 stacked: child): child: an agent is working".to_owned()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"Keep blind: sessions not loaded yet".to_owned()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"Keep leaving: leaving is being removed".to_owned()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"1 landed, skipped.".to_owned()),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|line| line.contains("Restack landed")));
    }

    #[test]
    fn an_unproven_state_blocks_and_an_attached_idle_session_does_not() {
        let mut board = board();
        // Waiting from a transcript alone is not proof: it blocks.
        board
            .session_menus
            .insert("solo".into(), vec![session("solo", "Waiting", false)]);
        let mut attached = session("quiet", "Waiting", true);
        attached.attached = true;
        board.session_menus.insert("quiet".into(), vec![attached]);
        let (_, lines, units) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].members[0].key, "quiet");
        assert!(
            lines.contains(&"Keep solo: an agent is live, its state not known".to_owned()),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("A terminal is attached to quiet · primary")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_section_covers_the_stacks_with_a_member_in_it() {
        let section = IdleScope::Section { key: "Work".into() };
        let (title, _, units) = confirm(confirm_menu(&board(), &section));
        assert_eq!(title, "Restack 1 stack in Work?");
        assert_eq!(units[0].members[0].key, "solo");
        let other = IdleScope::Section {
            key: "Other".into(),
        };
        let mut board = board();
        board
            .session_menus
            .insert("quiet".into(), vec![session("quiet", "Working", true)]);
        assert_eq!(
            confirm_menu(&board, &other),
            LocalMenu::Notice(
                "Nothing to restack in Other; 3 skipped: quiet: an agent is working; 1 landed, skipped".into()
            )
        );
    }

    /// An agent paused on a question or an approval is mid-turn: its stack
    /// is kept, and `C` keeps the same session.
    #[test]
    fn an_asking_agent_keeps_its_stack() {
        let mut board = board();
        let asking = session("solo", "Asking", true);
        assert_eq!(
            super::super::idle::idleness(&asking),
            Some(super::super::idle::Idleness::Kept(
                KeptReason::AwaitingUser(wt_core::session_state::Ask::Prompt)
            ))
        );
        board.session_menus.insert("solo".into(), vec![asking]);
        let (_, lines, units) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(units.iter().all(|unit| unit.members[0].key != "solo"));
        assert!(
            lines.contains(&"Keep solo: an agent is waiting on a prompt".to_owned()),
            "{lines:?}"
        );
    }

    /// A child still drawn under a landed parent restacks; the landed
    /// member's agent is read like the rest, since the restack locks it too.
    #[test]
    fn a_child_of_a_landed_parent_restacks_and_the_landed_parents_agent_counts() {
        let mut board = board();
        board.rows[0].owed_phase = Some(wt_core::OwedPhase::Done);
        board.rows[1].git.base_behind = Some(0);
        board
            .session_menus
            .insert("child".into(), vec![session("child", "Waiting", true)]);
        let (_, lines, units) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(
            units
                .iter()
                .any(|unit| unit.members.iter().map(|m| m.key.as_str()).eq(["child"])),
            "{units:?}"
        );
        assert!(
            lines.contains(&"2 landed, skipped.".to_owned()),
            "{lines:?}"
        );
        board
            .session_menus
            .insert("root".into(), vec![session("root", "Working", true)]);
        let (_, lines, units) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(units.iter().all(|unit| unit.members[0].key != "child"));
        assert!(
            lines.contains(&"Keep child: root: an agent is working".to_owned()),
            "{lines:?}"
        );
    }

    /// An attached terminal is named only once the state says the turn is
    /// over; a working agent someone watches is kept as working.
    #[test]
    fn an_attached_session_is_judged_by_its_state_first() {
        let mut board = board();
        let mut watched = session("solo", "Working", true);
        watched.attached = true;
        board.session_menus.insert("solo".into(), vec![watched]);
        let (_, lines, _) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(
            lines.contains(&"Keep solo: an agent is working".to_owned()),
            "{lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("A terminal is attached"))
        );
    }

    /// A row whose head was not read has no witness to send: it is kept.
    #[test]
    fn a_member_without_a_read_head_keeps_its_stack() {
        let mut board = board();
        board.rows[2].git.head_sha = None;
        let (_, lines, _) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(
            lines.contains(&"Keep solo: its branch head is not read yet".to_owned()),
            "{lines:?}"
        );
    }

    #[test]
    fn the_scope_picker_counts_each_scope_and_every_board_answers() {
        let LocalMenu::Modal { modal, .. } = scope_menu(&board(), Some("Work")) else {
            panic!("a picker")
        };
        let UiModal::Picker {
            options, action, ..
        } = *modal
        else {
            panic!("a picker")
        };
        assert_eq!(action, PickerAction::RestackIdle);
        assert_eq!(
            options
                .iter()
                .map(|option| (option.label.as_str(), option.detail.as_deref().unwrap()))
                .collect::<Vec<_>>(),
            [
                ("in Work", "1 to restack · 1 skipped"),
                ("on the board", "2 to restack · 3 skipped · 1 landed"),
            ]
        );
        for action in [
            UiAction::PrepareRestackIdle { section: None },
            UiAction::PrepareRestackIdleConfirm {
                scope: IdleScope::Board,
            },
        ] {
            assert!(action.is_board_menu(), "{action:?}");
            assert!(matches!(action.menu(&Board::default()), Menu::Local(_)));
        }
    }

    /// The confirmation says which stacks push: a branch on origin is pushed
    /// with a lease, one never pushed is rebased here only.
    #[test]
    fn the_confirmation_says_where_it_will_push() {
        let mut board = board();
        board.rows[3].git.upstream = None;
        let (_, lines, _) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(
            lines.contains(&"Restack quiet (never pushed: rebased here only)".to_owned()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"Restack solo (will push)".to_owned()),
            "{lines:?}"
        );
    }

    /// A row its agent was handed a stop and has not answered (same head,
    /// no turn since) keeps its stack; a turn since, or a new head, does
    /// not.
    #[test]
    fn an_unanswered_handoff_keeps_its_stack() {
        let mut board = board();
        board.rows[3].restack_handoffs = vec![crate::RestackHandoff {
            slug: "solo".into(),
            head: "solo-head".into(),
            reason: "it has uncommitted or untracked changes".into(),
            at_ms: 100,
        }];
        let (_, lines, units) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(units.iter().all(|unit| unit.members[0].key != "solo"));
        assert!(
            lines.contains(
                &"Keep solo: solo was already handed to its agent (it has uncommitted or untracked changes) and has not answered"
                    .to_owned()
            ),
            "{lines:?}"
        );
        let mut answered = session("solo", "Waiting", true);
        answered.last_active_ms = Some(200);
        board.session_menus.insert("solo".into(), vec![answered]);
        let (_, _, units) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(units.iter().any(|unit| unit.members[0].key == "solo"));
        board
            .session_menus
            .insert("solo".into(), vec![session("solo", "Waiting", true)]);
        board.rows[2].git.head_sha = Some("moved".into());
        let (_, _, units) = confirm(confirm_menu(&board, &IdleScope::Board));
        assert!(units.iter().any(|unit| unit.members[0].key == "solo"));
    }

    /// `S` reads `SessionState::restack_blocks`: an errored turn with
    /// nothing pending lets its stack run, a scheduled wake or work not known
    /// to be absent blocks it.
    #[test]
    fn s_reads_the_typed_state() {
        use wt_core::session_state::{
            Activity, ErrorKind, Pending, PendingUnknown, PendingWork, StateSource, Wake,
        };
        let typed = |activity, pending| SessionMenuEntry {
            session_state: Some(wt_core::SessionState {
                activity,
                pending,
                attention: Default::default(),
                source: StateSource::Live,
                as_of: None,
            }),
            ..session("solo", "Waiting", true)
        };
        let blocks = |entry: SessionMenuEntry| {
            let mut board = board();
            board.session_menus.insert("solo".into(), vec![entry]);
            let row = board
                .rows
                .iter()
                .find(|row| row.key == "solo")
                .unwrap()
                .clone();
            member_blocks(&board, &row, &mut Vec::new())
        };
        let errored = Activity::Errored {
            error: ErrorKind::Server,
        };
        assert_eq!(blocks(typed(errored, Pending::NONE)), None);
        let wake = Pending::Known(PendingWork {
            wakes: vec![Wake {
                next_at: None,
                recurring: false,
            }],
            ..PendingWork::NONE
        });
        assert_eq!(
            blocks(typed(Activity::Finished, wake)).as_deref(),
            Some("solo: an agent has a scheduled wake")
        );
        let hookless = Pending::Unknown {
            why: PendingUnknown::NoHooks,
        };
        assert_eq!(
            blocks(typed(Activity::Finished, hookless)).as_deref(),
            Some("solo: an agent may have a scheduled wake (launched without wt's hooks)")
        );
        let shell = Pending::Known(PendingWork {
            shells: 1,
            ..PendingWork::NONE
        });
        assert_eq!(
            blocks(typed(Activity::Finished, shell)).as_deref(),
            Some("solo: an agent is running background work")
        );
    }
}
