//! One board over several repositories. Each repository's engine prepares
//! its own board; a terminal that shows more than one draws them as one by
//! merging those boards here. A row of another repository carries that
//! repository's name as its host and a key qualified by it, so every request
//! about it can be routed back to the engine that owns it. Pure: the same
//! boards always merge to the same board.

use std::collections::BTreeSet;

use wt_core::remote_worktree_ledger_key as qualified;

use crate::{Board, BoardSection, HostChoice, RecentSection};

/// Why a repository that has connected has no rows yet. It passes within
/// a moment, so the header does not announce it.
pub const STARTING: &str = "its wt service is still starting";

/// Another repository's latest board, as the terminal holds it.
pub struct RepoBoard<'a> {
    /// The repository's name in the configuration: the host of its rows.
    pub name: &'a str,
    /// Absent until its engine has sent one.
    pub board: Option<&'a Board>,
    /// The provenance its board arrived with.
    pub domains: Option<&'a wt_runtime::DomainMap>,
    /// Why its rows are last known state, when its engine is not answering.
    pub error: Option<&'a str>,
}

/// `primary` with every other repository's rows, sections and feeds added.
/// Sections of the same name are one section: the primary's rows first,
/// then each repository's in the order given.
pub fn merge(primary: &Board, primary_name: &str, others: &[RepoBoard<'_>]) -> Board {
    let mut board = primary.clone();
    board.hosts = vec![HostChoice {
        id: None,
        label: primary_name.to_owned(),
        sign_in_needed: Vec::new(),
    }];
    for other in others {
        let host = other.name;
        board.hosts.push(HostChoice {
            id: Some(host.to_owned()),
            label: host.to_owned(),
            sign_in_needed: Vec::new(),
        });
        if let Some(domains) = other.domains {
            board.host_domains.insert(host.to_owned(), domains.clone());
        }
        match (other.error, other.board) {
            (Some(error), _) => {
                board.host_errors.insert(host.to_owned(), error.to_owned());
            }
            (None, None) => {
                board.host_errors.insert(host.to_owned(), STARTING.into());
            }
            (None, Some(_)) => {}
        }
        if let Some(theirs) = other.board {
            add(&mut board, host, theirs, other.error);
        }
    }
    if !others.is_empty() {
        board.attention.sort_by_key(|line| line.at_ms);
        board.removed_history.rows.sort_by(|a, b| {
            b.removed_at
                .cmp(&a.removed_at)
                .then_with(|| a.key.cmp(&b.key))
        });
    }
    board
}

fn add(board: &mut Board, host: &str, theirs: &Board, error: Option<&str>) {
    let offset = board.rows.len();
    let keys: BTreeSet<&str> = theirs.rows.iter().map(|row| row.key.as_str()).collect();
    for mut row in theirs.rows.iter().cloned() {
        // A parent that repository does not list is no row of this board:
        // left as it is, it could name a row of another repository.
        row.stack_parent = row
            .stack_parent
            .take()
            .filter(|parent| keys.contains(parent.as_str()))
            .map(|parent| qualified(host, &parent));
        if let Some(after) = row
            .creation_placement
            .as_mut()
            .and_then(|placement| placement.after.as_mut())
        {
            *after = qualified(host, after);
        }
        row.key = qualified(host, &row.key);
        row.host = Some(host.to_owned());
        row.other_repository = true;
        // IDs are issued per repository: on a board of several, another
        // repository's ID is written with its repository.
        row.hosted_id = row
            .id
            .take()
            .map(|id| wt_core::HostedWorktreeId::new(id, host));
        for other in &mut row.pair_conflicts {
            other.id = None;
        }
        row.details.insert(0, format!("Repository: {host}"));
        if let Some(error) = error {
            row.details.insert(1, format!("Unavailable: {error}"));
            // What runs there is not known while its engine is away.
            row.live_sessions.clear();
            for session in &mut row.sessions {
                session.live = false;
                session.state = "unknown".into();
            }
        }
        board.rows.push(row);
    }
    merge_sections(&mut board.sections, &theirs.sections, offset, true);
    merge_sections(&mut board.later, &theirs.later, offset, false);
    for name in &theirs.section_order {
        if !board.section_order.contains(name) {
            board.section_order.push(name.clone());
        }
    }
    for recent in &theirs.recent_sections {
        let shown = board
            .sections
            .iter()
            .any(|section| section.key == recent.name)
            || board
                .recent_sections
                .iter()
                .any(|known| known.name == recent.name);
        if !shown {
            board.recent_sections.push(RecentSection {
                name: recent.name.clone(),
                used: recent.used.clone(),
            });
        }
    }
    board
        .host_display
        .insert(host.to_owned(), theirs.display.clone());
    board
        .host_actions
        .insert(host.to_owned(), theirs.actions.clone());
    for mut line in theirs.attention.iter().cloned() {
        line.source = format!("{host}: {}", line.source);
        line.id = None;
        board.attention.push(line);
    }
    for mut row in theirs.removed_history.rows.iter().cloned() {
        row.key = qualified(host, &row.key);
        row.host = Some(host.to_owned());
        row.hosted_id = row
            .id
            .take()
            .map(|id| wt_core::HostedWorktreeId::new(id, host));
        board.removed_history.rows.push(row);
    }
    for (key, events) in &theirs.row_history {
        board
            .row_history
            .insert(qualified(host, key), events.clone());
    }
    board.history_times.extend(
        theirs
            .history_times
            .iter()
            .map(|(at, stamp)| (*at, stamp.clone())),
    );
    board.local_times.extend(
        theirs
            .local_times
            .iter()
            .map(|(at, label)| (*at, label.clone())),
    );
    for mut pending in theirs.pending_views.iter().cloned() {
        pending.target.host = Some(host.to_owned());
        if let Some(key) = &mut pending.target.key {
            *key = qualified(host, key);
        }
        board.pending_views.push(pending);
    }
    // Keyed by a row, or by a slot (a key no row has). A slot of another
    // repository is listed under its name qualified the same way.
    let rekey = |key: &str| qualified(host, key);
    for (key, entries) in &theirs.session_menus {
        // Each entry is what a session key commits: it names its row too.
        let mut entries = entries.clone();
        for entry in &mut entries {
            if let Some(key) = &mut entry.selection.key {
                *key = rekey(key);
            }
        }
        board.session_menus.insert(rekey(key), entries);
    }
    // A host not heard from says nothing of what is open now.
    if error.is_none() {
        for (key, prompts) in &theirs.prompts {
            board.prompts.insert(rekey(key), prompts.clone());
        }
    }
    for (key, harness) in &theirs.session_harness {
        board.session_harness.insert(rekey(key), *harness);
    }
    for key in &theirs.session_full_permissions {
        board.session_full_permissions.insert(rekey(key));
    }
    for (key, terminals) in &theirs.terminals {
        board.terminals.insert(rekey(key), terminals.clone());
    }
    if error.is_none() {
        for (slot, live) in &theirs.live_slots {
            board.live_slots.insert(rekey(slot), live.clone());
        }
    }
    for (slot, sessions) in &theirs.slot_sessions {
        let mut sessions = sessions.clone();
        if error.is_some() {
            for session in &mut sessions {
                session.live = false;
                session.state = "unknown".into();
            }
        }
        board.slot_sessions.insert(rekey(slot), sessions);
    }
}

/// Add `theirs` to `ours`, their row indices moved by `offset`. A section
/// only they have goes after the last named section, before the blocks the
/// board derives (Landed and the like), which every board ends with.
fn merge_sections(
    ours: &mut Vec<BoardSection>,
    theirs: &[BoardSection],
    offset: usize,
    derived_last: bool,
) {
    for section in theirs {
        let rows = section.rows.iter().map(|row| row + offset);
        if let Some(known) = ours.iter_mut().find(|known| known.key == section.key) {
            known.rows.extend(rows);
            continue;
        }
        let added = BoardSection {
            key: section.key.clone(),
            title: section.title.clone(),
            folded: section.folded,
            rows: rows.collect(),
        };
        let named = |section: &BoardSection| !section.key.starts_with('\0');
        let at = match ours.iter().rposition(named) {
            Some(last) if derived_last => last + 1,
            None if derived_last && named(&added) => ours
                .iter()
                .position(|section| section.key == crate::board::INBOX_SECTION)
                .map_or(0, |inbox| inbox + 1),
            _ => ours.len(),
        };
        ours.insert(at.min(ours.len()), added);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoardRow, LANDED_SECTION};

    fn row(key: &str, id: &str) -> BoardRow {
        BoardRow {
            key: key.into(),
            slug: key.into(),
            id: wt_core::WorktreeId::parse(id),
            ..Default::default()
        }
    }

    fn section(key: &str, rows: &[usize]) -> BoardSection {
        BoardSection {
            key: key.into(),
            title: key.into(),
            folded: false,
            rows: rows.to_vec(),
        }
    }

    fn boards() -> (Board, Board) {
        let ours = Board {
            rows: vec![row("one", "B4"), row("two", "C7"), row("done", "D2")],
            sections: vec![
                section(crate::board::INBOX_SECTION, &[0]),
                section("Wave", &[1]),
                section(LANDED_SECTION, &[2]),
            ],
            ..Default::default()
        };
        let mut child = row("child", "C7");
        child.stack_parent = Some("one".into());
        child.pair_conflicts = vec![crate::PairConflictView {
            slug: "shipped".into(),
            id: wt_core::WorktreeId::parse("F3"),
            ..Default::default()
        }];
        let theirs = Board {
            rows: vec![row("one", "B4"), child, row("shipped", "F3")],
            sections: vec![
                section(crate::board::INBOX_SECTION, &[0]),
                section("Relay work", &[1]),
                section(LANDED_SECTION, &[2]),
            ],
            row_history: [("one".to_owned(), Vec::new())].into(),
            session_menus: [(
                "one".to_owned(),
                vec![crate::SessionMenuEntry {
                    selection: crate::SessionSelection {
                        key: Some("one".into()),
                        target: crate::SessionTarget::Harness,
                        harness: wt_core::HarnessId::Claude,
                        session_id: None,
                        live_slot: None,
                        managed_name: None,
                        mode: crate::SessionMode::Resume,
                        live: true,
                        seen_live: None,
                    },
                    display_name: "one".into(),
                    state: None,
                    is_live: true,
                    last_active_ms: None,
                    attached: false,
                    live_status: false,
                    session_state: None,
                    slot: true,
                }],
            )]
            .into(),
            ..Default::default()
        };
        (ours, theirs)
    }

    #[test]
    fn another_repositorys_rows_join_the_sections_they_are_filed_in() {
        let (ours, theirs) = boards();
        let merged = merge(
            &ours,
            "app",
            &[RepoBoard {
                name: "relay",
                board: Some(&theirs),
                domains: None,
                error: None,
            }],
        );
        let drawn: Vec<(&str, Vec<&str>)> = merged
            .sections
            .iter()
            .map(|section| {
                (
                    section.key.as_str(),
                    section
                        .rows
                        .iter()
                        .map(|row| merged.rows[*row].key.as_str())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            drawn,
            [
                (
                    crate::board::INBOX_SECTION,
                    vec!["one", "@remote/relay/one"]
                ),
                ("Wave", vec!["two"]),
                ("Relay work", vec!["@remote/relay/child"]),
                (LANDED_SECTION, vec!["done", "@remote/relay/shipped"]),
            ]
        );
        let child = &merged.rows[4];
        assert_eq!(child.host.as_deref(), Some("relay"));
        assert_eq!(child.id, None);
        assert_eq!(child.pair_conflicts[0].slug, "shipped");
        assert_eq!(child.pair_conflicts[0].id, None);
        assert_eq!(child.hosted_id.as_ref().unwrap().to_string(), "C7@relay");
        assert_eq!(child.stack_parent.as_deref(), Some("@remote/relay/one"));
        assert!(merged.row_history.contains_key("@remote/relay/one"));
        // Closing a session commits its entry, which must name the row as
        // this board does, or the primary is asked to close it.
        assert_eq!(
            merged.session_menus["@remote/relay/one"][0]
                .selection
                .key
                .as_deref(),
            Some("@remote/relay/one")
        );
        assert_eq!(
            merged
                .hosts
                .iter()
                .map(|host| (host.id.as_deref(), host.label.as_str()))
                .collect::<Vec<_>>(),
            [(None, "app"), (Some("relay"), "relay")]
        );
        // The primary's own rows are untouched.
        assert_eq!(merged.rows[..3], ours.rows[..]);
        assert!(merged.host_errors.is_empty());
    }

    #[test]
    fn a_repository_whose_engine_is_away_says_so_and_keeps_its_last_rows() {
        let (ours, theirs) = boards();
        let starting = merge(
            &ours,
            "app",
            &[RepoBoard {
                name: "relay",
                board: None,
                domains: None,
                error: None,
            }],
        );
        assert_eq!(starting.rows, ours.rows);
        assert!(starting.host_errors.contains_key("relay"));
        let lost = merge(
            &ours,
            "app",
            &[RepoBoard {
                name: "relay",
                board: Some(&theirs),
                domains: None,
                error: Some("not connected"),
            }],
        );
        assert_eq!(lost.rows.len(), 6);
        assert_eq!(lost.host_errors["relay"], "not connected");
        assert_eq!(lost.rows[3].details[1], "Unavailable: not connected");
    }

    #[test]
    fn one_repository_merges_to_its_own_board_with_its_name() {
        let (ours, _) = boards();
        let merged = merge(&ours, "app", &[]);
        assert_eq!(merged.rows, ours.rows);
        assert_eq!(merged.sections, ours.sections);
        assert_eq!(merged.hosts.len(), 1);
    }

    /// A parent the other repository does not list names no row here; kept,
    /// it would read as the primary's row of the same slug.
    #[test]
    fn a_parent_the_repository_does_not_list_is_dropped() {
        let (ours, mut theirs) = boards();
        theirs.rows[2].stack_parent = Some("two".into());
        let merged = merge(
            &ours,
            "app",
            &[RepoBoard {
                name: "relay",
                board: Some(&theirs),
                domains: None,
                error: None,
            }],
        );
        let shipped = merged
            .rows
            .iter()
            .find(|row| row.key == qualified("relay", "shipped"))
            .expect("the other repository's row");
        assert_eq!(shipped.stack_parent, None);
        let child = merged
            .rows
            .iter()
            .find(|row| row.key == qualified("relay", "child"))
            .expect("its stacked row");
        assert_eq!(child.stack_parent, Some(qualified("relay", "one")));
    }
}
