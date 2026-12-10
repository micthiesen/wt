//! Controller-side section operations; UI code only handles prepared choices.
use anyhow::{Context, Result, bail};
use wt_core::{ChainMember, StackIndex, build_display_stack_index};
use wt_tui::{Seen, UiReply};

use wt_app_core::context::AppContext;
use wt_ops::commands::section;

/// The section a row is stored under (`None` = Inbox). Remote rows keep their
/// placement in the controller's `remoteLayouts`, as the board reads it.
fn stored_section(state: &serde_json::Value, key: &str) -> Option<String> {
    let collection = if wt_core::is_remote_worktree_ledger_key(key) {
        "remoteLayouts"
    } else {
        "slugs"
    };
    state[collection][key]["section"]
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// The menu showed the row's section; a change since then (another client
/// or the agent moved it) must not be overwritten unseen.
fn check_section_witness(
    state: &serde_json::Value,
    key: &str,
    seen: Option<&Seen<Option<String>>>,
) -> Result<()> {
    if let Some(Seen(seen)) = seen {
        let current = stored_section(state, key);
        if current != *seen {
            return Err(wt_app_core::host_errors::stale(format!(
                "section is now {}",
                current.as_deref().unwrap_or("Inbox")
            )));
        }
    }
    Ok(())
}

/// The stacks as the board draws them: a row whose own work has landed is a
/// unit of its own, so it moves and reorders alone and what was stacked on
/// it stays where it is. Fork-base records and stack ids are not involved.
fn shown_stacks(
    board: &wt_tui::Board,
    trunk: &str,
    listed: impl Fn(&wt_tui::BoardRow) -> bool,
) -> StackIndex {
    let members: Vec<_> = board
        .rows
        .iter()
        .filter(|row| listed(row))
        .map(|row| {
            ChainMember::new(
                &row.key,
                wt_sources::board_layout::branch_key(row, &row.branch),
                row.base_branch
                    .as_deref()
                    .filter(|base| *base != trunk)
                    .map(|base| wt_sources::board_layout::branch_key(row, base)),
            )
        })
        .collect();
    let landed: std::collections::BTreeSet<&str> = board
        .rows
        .iter()
        .filter(|row| row.git.landed_on.is_some())
        .map(|row| row.key.as_str())
        .collect();
    build_display_stack_index(&members, trunk, |member| {
        landed.contains(member.slug.as_str())
    })
}

/// The derived block the board draws a row in, if any. Nothing is filed in
/// one, so a row there has no stored placement a move could change.
fn owed_block_of<'a>(board: &'a wt_tui::Board, key: &str) -> Option<&'a wt_tui::BoardSection> {
    board.sections.iter().find(|section| {
        section.owed_block()
            && section
                .rows
                .iter()
                .any(|&index| board.rows.get(index).is_some_and(|row| row.key == key))
    })
}

pub async fn move_row(
    ctx: &AppContext,
    key: String,
    section: Option<String>,
    seen: Option<Seen<Option<String>>>,
    board: Option<&wt_tui::Board>,
) -> Result<UiReply> {
    let board = board.context("worktree metadata is still loading")?;
    let row = board
        .rows
        .iter()
        .find(|row| row.key == key)
        .context("selected worktree is no longer visible")?;
    if let Some(block) = owed_block_of(board, &key) {
        return Err(wt_app_core::host_errors::notice(
            wt_tui::owed_block_refusal(&block.title),
        ));
    }
    if row.removal.is_some() {
        bail!("{} is being removed", row.slug);
    }
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    // Fail before recording the write when the menu is already out of date;
    // the same check repeats inside the write's own transaction.
    check_section_witness(&state, &row.key, seen.as_ref())?;
    let destination = section
        .map(|name| {
            if let Some(error) = section::invalid_name(&name) {
                bail!("{error}");
            }
            Ok(section::resolve_section(&state, &name).unwrap_or_else(|| name.trim().to_owned()))
        })
        .transpose()?;
    let stacks = shown_stacks(board, &ctx.config.branch.base, |row| row.removal.is_none());
    let moving: Vec<_> = stacks
        .by_branch
        .get(&wt_sources::board_layout::branch_key(row, &row.branch))
        .map(|entry| {
            stacks.layouts[entry.layout_index]
                .nodes
                .iter()
                .map(|node| node.slug.clone())
                .collect()
        })
        .unwrap_or_else(|| vec![row.key.clone()]);
    let to = destination.clone();
    ctx.section_writes
        .record(moving.iter().cloned(), destination.as_deref());
    let witness_key = row.key.clone();
    let changed = ctx
        .database
        .call(move |store| {
            store.move_worktrees_to_section_checked(&moving, to.as_deref(), |state| {
                check_section_witness(state, &witness_key, seen.as_ref())
            })?
        })
        .await?;
    tracing::info!(slugs = ?changed, section = ?destination, "moved worktrees to section");
    Ok(UiReply {
        message: format!(
            "Moved {} to {}",
            row.name(),
            destination.as_deref().unwrap_or("Inbox")
        ),
        ..Default::default()
    })
}

/// Switch the repository to explicit sections once: every stored section
/// is kept, remembered while no row is drawn in it.
pub async fn adopt_explicit_sections(ctx: &AppContext) -> Result<bool> {
    ctx.database
        .call(|store| Ok(store.adopt_explicit_sections()?))
        .await
}

/// The stored name of a section rows are filed in (`None` is the Inbox),
/// or the refusal for a group wt derives: nothing in one has an order or a
/// placement a press could change.
fn filed_section(board: &wt_tui::Board, key: &str) -> Result<Option<String>> {
    let title = board
        .sections
        .iter()
        .find(|section| section.key == key)
        .map_or(wt_tui::LANDED_TITLE, |section| section.title.as_str());
    match wt_tui::reorder_refusal(key, title) {
        // A notice, as for the other keys the Landed block answers.
        Some(refusal) if key.starts_with(wt_tui::OWED_BLOCK_PREFIX) => {
            Err(wt_app_core::host_errors::notice(refusal))
        }
        Some(refusal) => bail!(refusal),
        None => Ok((key != wt_sources::board_layout::INBOX).then(|| key.to_owned())),
    }
}

/// A press moves one place: `past` is the entry right behind `moving`
/// going down, right before it going up, in a list that names each once.
fn check_neighbors(shown: &[String], moving: &str, past: &str, down: bool) -> Result<()> {
    let at = |key: &str| shown.iter().position(|entry| entry == key);
    let unique = shown
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        == shown.len();
    let adjacent = match (at(moving), at(past)) {
        (Some(moving), Some(past)) if down => past == moving + 1,
        (Some(moving), Some(past)) => moving == past + 1,
        _ => false,
    };
    if !unique || !adjacent {
        bail!("the move does not match the list it was resolved against");
    }
    Ok(())
}

/// Every unit a press names must be a row this host lists; one that is gone
/// was shown by an older board.
fn check_listed(board: &wt_tui::Board, keys: &[String]) -> Result<()> {
    match keys
        .iter()
        .find(|key| !board.rows.iter().any(|row| row.key == **key))
    {
        Some(gone) => Err(wt_app_core::host_errors::stale(format!(
            "{gone} is no longer listed"
        ))),
        None => Ok(()),
    }
}

fn layout_changed(board: &wt_tui::Board, changed: wt_store::LayoutChanged) -> anyhow::Error {
    let name = |key: &str| {
        if key == wt_sources::board_layout::INBOX {
            return "Inbox".to_owned();
        }
        board
            .rows
            .iter()
            .find(|row| row.key == key)
            .map_or_else(|| key.to_owned(), |row| row.name())
    };
    wt_app_core::host_errors::stale(match changed {
        wt_store::LayoutChanged::Filed(key) => format!("{} is filed elsewhere now", name(&key)),
        wt_store::LayoutChanged::Order(first, second) => {
            format!("{} and {} have changed places", name(&first), name(&second))
        }
        wt_store::LayoutChanged::Section(section) => format!("section {section} is gone"),
    })
}

/// Store one J or K press. `step` is the move as the person saw it: the
/// units it names are the ones written, and the layout it lists is compared
/// with the stored one inside the write. This host's board is not consulted
/// for either, because it may not show a press this host has already
/// stored; a second press resolved from it would undo the first. The board
/// supplies only what no press changes: which rows exist, how they are
/// stacked, and their status.
/// Stack membership is always inferred from branches; only controller-owned
/// order and section fields are persisted.
pub async fn reorder(
    ctx: &AppContext,
    key: Option<String>,
    section: String,
    down: bool,
    step: wt_tui::ReorderStep,
    board: Option<&wt_tui::Board>,
) -> Result<UiReply> {
    let board = board.context("worktree metadata is still loading")?;
    let write = plan_reorder_write(key.as_deref(), &section, down, step, board)?;
    // Recorded before the write, so a read racing its commit already knows
    // the move as this process's own.
    let crossing = match &write {
        ReorderWrite::Cross {
            rows, destination, ..
        } => {
            ctx.section_writes
                .record(rows.iter().cloned(), destination.as_deref());
            Some((rows.clone(), destination.clone()))
        }
        _ => None,
    };
    let written = ctx
        .database
        .call(move |store| Ok(write.write(store)?))
        .await?;
    let written = match written {
        Ok(written) => written,
        Err(changed) => {
            // Nothing was written: a later move of these rows to that
            // section by someone else is news again.
            if let Some((rows, destination)) = crossing {
                for row in &rows {
                    ctx.section_writes.consume(row, destination.as_deref());
                }
            }
            return Err(layout_changed(board, changed));
        }
    };
    match written {
        ReorderWritten::Section(false) => {
            Err(wt_app_core::host_errors::notice("section did not move"))
        }
        ReorderWritten::Section(true) => Ok(UiReply {
            message: format!(
                "Moved section {} {}",
                section_name(Some(board), &section),
                if down { "down" } else { "up" }
            ),
            ..Default::default()
        }),
        // A swap within the section shows itself; no toast, as in TS.
        ReorderWritten::Pass => Ok(UiReply::default()),
        ReorderWritten::Cross { moved, to } => {
            tracing::info!(slugs = ?moved, section = %to, "moved a unit across a section edge");
            let pressed = key
                .as_deref()
                .and_then(|key| board.rows.iter().find(|row| row.key == key));
            Ok(UiReply {
                message: match pressed {
                    Some(row) => {
                        format!("Moved {} to {}", row.name(), section_name(Some(board), &to))
                    }
                    None => format!("Moved to {}", section_name(Some(board), &to)),
                },
                ..Default::default()
            })
        }
    }
}

/// A section as its header names it; the Inbox by its title, not its key.
pub(crate) fn section_name(board: Option<&wt_tui::Board>, key: &str) -> String {
    if key == wt_sources::board_layout::INBOX {
        return "Inbox".to_owned();
    }
    board
        .into_iter()
        .flat_map(|board| &board.sections)
        .find(|section| section.key == key)
        .map_or_else(|| key.to_owned(), |section| section.title.clone())
}

/// One J or K press checked against this host's board, as the store writes
/// it.
#[derive(Clone, Debug)]
pub enum ReorderWrite {
    Section {
        section: String,
        past: String,
        down: bool,
        sections: Vec<String>,
    },
    Pass {
        from: Option<String>,
        drawn: Vec<wt_store::ShownUnit>,
        unit: String,
        past: String,
    },
    Cross {
        from: Option<String>,
        destination: Option<String>,
        rows: Vec<String>,
        unit: String,
        drawn: Vec<wt_store::ShownUnit>,
        to_drawn: Vec<wt_store::ShownUnit>,
        /// Rows of the destination drawn with the moving rows once they
        /// arrive.
        meets: Vec<String>,
        /// The unit of the destination the moving unit is stacked on.
        onto: Option<String>,
        down: bool,
    },
}

/// What a stored press changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReorderWritten {
    /// Whether the section moved.
    Section(bool),
    Pass,
    /// The rows moved, and the name of the section they entered.
    Cross {
        moved: Vec<String>,
        to: String,
    },
}

/// Check a press against this host's board and say what to write.
pub fn plan_reorder_write(
    key: Option<&str>,
    section: &str,
    down: bool,
    step: wt_tui::ReorderStep,
    board: &wt_tui::Board,
) -> Result<ReorderWrite> {
    let from = filed_section(board, section)?;
    match step {
        wt_tui::ReorderStep::Section { past, sections } => {
            if key.is_some() {
                bail!("a section move names no row");
            }
            filed_section(board, &past)?;
            check_neighbors(&sections, section, &past, down)?;
            Ok(ReorderWrite::Section {
                section: section.to_owned(),
                past,
                down,
                sections,
            })
        }
        wt_tui::ReorderStep::Pass { unit, past, units } => {
            check_neighbors(&units, &unit, &past, down)?;
            check_listed(board, &units)?;
            if wt_tui::unit_rank(board, &unit) != wt_tui::unit_rank(board, &past) {
                return Err(wt_app_core::host_errors::notice(wt_tui::STATUS_SORT_PINS));
            }
            Ok(ReorderWrite::Pass {
                from,
                drawn: shown_units(board, &units),
                unit,
                past,
            })
        }
        wt_tui::ReorderStep::Cross {
            unit,
            rows,
            units,
            to,
            to_units,
            meeting,
        } => {
            let wt_tui::StackMeeting { rows: meets, onto } = *meeting;
            let destination = filed_section(board, &to)?;
            if destination == from || !rows.contains(&unit) || !units.contains(&unit) {
                bail!("the move does not match the list it was resolved against");
            }
            check_listed(board, &units)?;
            check_listed(board, &to_units)?;
            check_unit_rows(board, &unit, &rows)?;
            check_meeting(board, &unit, &rows, &meets, onto.as_deref(), &to, &to_units)?;
            Ok(ReorderWrite::Cross {
                from,
                destination,
                rows,
                unit,
                drawn: shown_units(board, &units),
                to_drawn: shown_units(board, &to_units),
                meets,
                onto,
                down,
            })
        }
    }
}

impl ReorderWrite {
    /// Write the press. The layout it lists is compared with the stored one
    /// inside the write; a mismatch writes nothing.
    pub fn write(
        &self,
        store: &mut wt_store::Store,
    ) -> Result<Result<ReorderWritten, wt_store::LayoutChanged>, wt_store::StoreError> {
        Ok(match self {
            Self::Section {
                section,
                past,
                down,
                sections,
            } => store
                .move_group_past(section, past, !down, sections)?
                .map(ReorderWritten::Section),
            Self::Pass {
                from,
                drawn,
                unit,
                past,
            } => {
                let shown = wt_store::ShownSection {
                    name: from.as_deref(),
                    drawn,
                };
                store
                    .swap_shown_units(shown, unit, past)?
                    .map(|()| ReorderWritten::Pass)
            }
            Self::Cross {
                from,
                destination,
                rows,
                unit,
                drawn,
                to_drawn,
                meets,
                onto,
                down,
            } => {
                let leaving = wt_store::ShownSection {
                    name: from.as_deref(),
                    drawn,
                };
                let entering = wt_store::ShownSection {
                    name: destination.as_deref(),
                    drawn: to_drawn,
                };
                store
                    .move_shown_unit(
                        rows,
                        unit,
                        leaving,
                        entering,
                        *down,
                        wt_store::Join {
                            rows: meets,
                            onto: onto.as_deref(),
                        },
                    )?
                    .map(|moved| ReorderWritten::Cross {
                        moved,
                        to: destination.clone().unwrap_or_else(|| "Inbox".to_owned()),
                    })
            }
        })
    }
}

/// The units a press lists, with what decides where the board draws each
/// besides its stored order. The board draws by status first, and leaves a
/// unit that has neither a status nor an order behind the unit it was
/// created after.
fn shown_units(board: &wt_tui::Board, units: &[String]) -> Vec<wt_store::ShownUnit> {
    units
        .iter()
        .map(|key| wt_store::ShownUnit {
            key: key.clone(),
            band: wt_tui::unit_rank(board, key).unwrap_or(u8::MAX),
            anchored: wt_tui::unit_at_creation_position(board, key),
        })
        .collect()
}

/// The rows a press moves together must be one stack as this host knows it:
/// each is the unit's own row or stacked, however deep, on it.
/// What a crossing's step says about how its stack meets the rows drawn
/// in the section it enters (`wt_tui::stack_meeting` on the board the
/// person saw) still holds of the stacks here: `onto` is a unit drawn
/// there that `unit` is stacked on, and every row of `meets` is stacked
/// on a moving row or belongs to `onto`'s stack. Where the rows are drawn
/// is the step's to say; the store compares that with the stored layout.
fn check_meeting(
    board: &wt_tui::Board,
    unit: &str,
    rows: &[String],
    meets: &[String],
    onto: Option<&str>,
    to: &str,
    to_units: &[String],
) -> Result<()> {
    let parent = |key: &str| {
        board
            .rows
            .iter()
            .find(|row| row.key == key)
            .and_then(|row| row.stack_parent.as_deref())
    };
    // Bounded by the rows listed, so a malformed cycle of parents ends.
    let below = |key: &str, ancestor: &dyn Fn(&str) -> bool| {
        let mut at = parent(key);
        for _ in 0..board.rows.len() {
            match at {
                Some(above) if ancestor(above) => return true,
                Some(above) => at = parent(above),
                None => return false,
            }
        }
        false
    };
    let stale = |what: String| Err(wt_app_core::host_errors::stale(what));
    if let Some(onto) = onto
        && (!to_units.iter().any(|listed| listed == onto) || !below(unit, &|above| above == onto))
    {
        return stale(format!("{unit} is no longer stacked on {onto}"));
    }
    for row in meets {
        let joins = below(row, &|above| rows.iter().any(|moving| moving == above));
        let joined = onto.is_some_and(|onto| row == onto || below(row, &|above| above == onto));
        if !joins && !joined {
            return stale(format!("{row} is no longer stacked with {unit}"));
        }
    }
    // And no row drawn there that this board stacks with it is left out,
    // which the store would restate as staying where it was. Only a row of
    // a unit the step lists there counts: this board can be behind a burst
    // on where a row is drawn, never ahead of the person.
    let Some(drawn) = board.sections.iter().find(|section| section.key == to) else {
        return Ok(());
    };
    let key_at = |at: usize| board.rows[at].key.as_str();
    let drawn_there = |key: &str| drawn.rows.iter().any(|&at| key_at(at) == key);
    for &at in &drawn.rows {
        let row = key_at(at);
        if meets.iter().any(|met| met == row) {
            continue;
        }
        let mut top = row;
        for _ in 0..board.rows.len() {
            match parent(top).filter(|above| drawn_there(above)) {
                Some(above) => top = above,
                None => break,
            }
        }
        if !to_units.iter().any(|listed| listed == top) {
            continue;
        }
        let joins = parent(top).is_some_and(|above| rows.iter().any(|moving| moving == above));
        if joins || onto == Some(top) {
            return stale(format!("{row} is now stacked with {unit}"));
        }
    }
    Ok(())
}

fn check_unit_rows(board: &wt_tui::Board, unit: &str, rows: &[String]) -> Result<()> {
    let parent = |key: &str| {
        board
            .rows
            .iter()
            .find(|row| row.key == key)
            .and_then(|row| row.stack_parent.as_deref())
    };
    for row in rows {
        let mut at = row.as_str();
        // Bounded by the rows listed, so a malformed cycle of parents ends.
        let mut steps = 0;
        while at != unit {
            match parent(at) {
                Some(above) if steps < board.rows.len() => at = above,
                _ => {
                    return Err(wt_app_core::host_errors::stale(format!(
                        "{row} is no longer stacked on {unit}"
                    )));
                }
            }
            steps += 1;
        }
    }
    Ok(())
}

/// Delete a named section; its rows (live, being removed and remote) return to
/// the Inbox. `seen` is the sorted keys of the live rows the user saw in it,
/// rechecked against stored placement inside the write.
pub async fn delete(
    ctx: &AppContext,
    section: String,
    seen: Seen<Vec<String>>,
    board: Option<&wt_tui::Board>,
) -> Result<UiReply> {
    if section.starts_with('\0') {
        bail!("This group is named by wt and cannot be deleted");
    }
    let board = board.context("worktree metadata is still loading")?;
    let stale = |name: &str| {
        wt_app_core::host_errors::stale(format!(
            "{name} changed since you asked; look again before deleting it"
        ))
    };
    if board.section_witness(&section) != seen.0 {
        return Err(stale(&section));
    }
    // Under the write, the rows the user saw must still be filed there, and
    // no other row the board shows as movable may have been filed since.
    let movable = board
        .rows
        .iter()
        .filter(|row| row.removal.is_none() && !row.pending_creation)
        .map(|row| row.key.clone())
        .collect::<Vec<_>>();
    let name = section.clone();
    let writes = ctx.section_writes.clone();
    let moved = ctx
        .database
        .call(move |store| {
            store.remove_section_checked(&name, |state| {
                let mut current = movable
                    .into_iter()
                    .filter(|key| stored_section(state, key).as_deref() == Some(name.as_str()))
                    .collect::<Vec<_>>();
                current.sort();
                if current != seen.0 {
                    return Err(stale(&name));
                }
                // Every row filed here (remote too) lands in the
                // Inbox; none of those moves is news to the user who deleted it.
                let members = ["slugs", "remoteLayouts"]
                    .into_iter()
                    .filter_map(|collection| state[collection].as_object())
                    .flatten()
                    .filter(|(_, entry)| entry["section"].as_str() == Some(name.as_str()))
                    .map(|(key, _)| key.clone());
                writes.record(members, None);
                Ok(())
            })?
        })
        .await?;
    tracing::info!(%section, moved, "deleted section");
    Ok(UiReply {
        message: format!("Deleted section {section}"),
        ..Default::default()
    })
}

pub async fn rename(ctx: &AppContext, old: String, new: String) -> Result<UiReply> {
    if old.starts_with('\0') {
        bail!("This group is named by wt and cannot be renamed");
    }
    if let Some(error) = section::invalid_name(&new) {
        bail!("{error}");
    }
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let from = section::resolve_section(&state, &old).context("Section no longer exists")?;
    let new = new.trim().to_owned();
    let to = section::resolve_section(&state, &new).unwrap_or(new);
    let target = to.clone();
    let was = from.clone();
    let members = ["slugs", "remoteLayouts"]
        .into_iter()
        .filter_map(|collection| state[collection].as_object())
        .flatten()
        .filter(|(_, entry)| entry["section"].as_str() == Some(from.as_str()))
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    ctx.section_writes.record(members, Some(&target));
    ctx.database
        .call(move |store| Ok(store.rename_section(&from, &target)?))
        .await?;
    Ok(UiReply {
        message: format!("Renamed section {was} to {to}"),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn move_refuses_when_the_section_the_menu_showed_changed() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let facts = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let board = wt_sources::inventory::board(&fixture.ctx.config, &facts, &state);
        // The menu showed the Inbox; another writer files the row under Release.
        fixture
            .ctx
            .database
            .call(|store| {
                store.move_worktrees_to_section(&["one".to_owned()], Some("Release"))?;
                Ok(())
            })
            .await
            .unwrap();
        let error = move_row(
            &fixture.ctx,
            "one".into(),
            Some("Next".into()),
            Some(Seen(None)),
            Some(&board),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<wt_app_core::host_errors::Stale>())
        );
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert_eq!(state["slugs"]["one"]["section"], "Release");
        // The same move from the menu that saw Release goes through.
        move_row(
            &fixture.ctx,
            "one".into(),
            Some("Next".into()),
            Some(Seen(Some("Release".into()))),
            Some(&board),
        )
        .await
        .unwrap();
        fixture.close().await.unwrap();
    }

    /// The fixture's board with `two` stacked on `one`.
    async fn stacked_board(fixture: &wt_app_core::test_support::CommandFixture) -> wt_tui::Board {
        fixture
            .ctx
            .database
            .call(|store| {
                store.set_slug_base("two", Some(("feature/one", None)))?;
                Ok(())
            })
            .await
            .unwrap();
        let facts = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        wt_sources::inventory::board(&fixture.ctx.config, &facts, &state)
    }

    async fn sections(
        fixture: &wt_app_core::test_support::CommandFixture,
    ) -> (serde_json::Value, serde_json::Value) {
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        (
            state["slugs"]["one"]["section"].clone(),
            state["slugs"]["two"]["section"].clone(),
        )
    }

    #[tokio::test]
    async fn a_landed_head_moves_alone_and_its_unlanded_children_stay() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let mut board = stacked_board(&fixture).await;
        let head = board.rows.iter().position(|row| row.key == "one").unwrap();
        board.rows[head].git.landed_on = Some(wt_tui::LandingKind::Base);
        move_row(
            &fixture.ctx,
            "one".into(),
            Some("Shipped".into()),
            None,
            Some(&board),
        )
        .await
        .unwrap();
        assert_eq!(
            sections(&fixture).await,
            (serde_json::json!("Shipped"), serde_json::Value::Null)
        );
        // What was stacked on it is its own unit now and moves by itself.
        move_row(
            &fixture.ctx,
            "two".into(),
            Some("Next".into()),
            None,
            Some(&board),
        )
        .await
        .unwrap();
        assert_eq!(
            sections(&fixture).await,
            (serde_json::json!("Shipped"), serde_json::json!("Next"))
        );
        // Reordering one past the edge of its section takes only it along.
        fixture
            .ctx
            .database
            .call(|store| {
                store.move_worktrees_to_section(
                    &["one".to_owned(), "two".to_owned()],
                    Some("Next"),
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        wt_sources::board_layout::prepare(&mut board, &state, &fixture.ctx.config.branch.base);
        let last = board
            .sections
            .iter()
            .find(|section| section.key == "Next")
            .and_then(|section| section.rows.last())
            .map(|&index| board.rows[index].key.clone())
            .unwrap();
        let ctx = fixture.ctx.clone();
        press(&ctx, &board, &board, Some(last.as_str()), "Next", true)
            .await
            .unwrap_err();
        // A section below with a row on screen takes the row.
        fixture
            .ctx
            .database
            .call(|store| {
                store.place_slug("ghost", Some("Later"), false)?;
                Ok(())
            })
            .await
            .unwrap();
        drawn_alone(&mut board, "ghost", "Later");
        press(&ctx, &board, &board, Some(last.as_str()), "Next", true)
            .await
            .unwrap();
        let (one, two) = sections(&fixture).await;
        let (moved, stayed) = if last == "one" {
            (one, two)
        } else {
            (two, one)
        };
        assert_eq!(
            (moved, stayed),
            (serde_json::json!("Later"), serde_json::json!("Next"))
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn rows_and_blocks_derived_from_what_is_owed_are_not_moved_or_reordered() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        fixture
            .ctx
            .database
            .call(|store| {
                store.place_slug("one", Some("Batch"), false)?;
                store.place_slug("two", Some("Batch"), false)?;
                Ok(())
            })
            .await
            .unwrap();
        let mut board = stacked_board(&fixture).await;
        let head = board.rows.iter().position(|row| row.key == "one").unwrap();
        board.rows[head].git.landed_on = Some(wt_tui::LandingKind::Base);
        board.rows[head].owed_phase = Some(wt_core::OwedPhase::Done);
        board.rows[head].owed_block = Some(wt_core::OwedBlock::Done);
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        wt_sources::board_layout::prepare(&mut board, &state, &fixture.ctx.config.branch.base);
        let done = wt_tui::LANDED_SECTION.to_owned();
        let refused = |error: anyhow::Error| {
            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<wt_app_core::host_errors::Notice>()),
                "{error:#}"
            );
            assert_eq!(
                error.to_string(),
                "Landed is derived from what landed rows owe; its rows cannot be moved by hand"
            );
        };
        // Out of the block, inside it, and the block itself.
        refused(
            move_row(
                &fixture.ctx,
                "one".into(),
                Some("Next".into()),
                None,
                Some(&board),
            )
            .await
            .unwrap_err(),
        );
        for down in [true, false] {
            refused(
                press(&fixture.ctx, &board, &board, Some("one"), &done, down)
                    .await
                    .unwrap_err(),
            );
            refused(
                press(&fixture.ctx, &board, &board, None, &done, down)
                    .await
                    .unwrap_err(),
            );
            // The host refuses on its own account, whatever the request says.
            refused(
                reorder(
                    &fixture.ctx,
                    Some("one".into()),
                    done.clone(),
                    down,
                    wt_tui::ReorderStep::Cross {
                        unit: "one".into(),
                        rows: vec!["one".into()],
                        units: vec!["one".into()],
                        to: "Batch".into(),
                        to_units: vec!["two".into()],
                        meeting: Default::default(),
                    },
                    Some(&board),
                )
                .await
                .unwrap_err(),
            );
            refused(
                reorder(
                    &fixture.ctx,
                    Some("two".into()),
                    "Batch".into(),
                    down,
                    wt_tui::ReorderStep::Cross {
                        unit: "two".into(),
                        rows: vec!["two".into()],
                        units: vec!["two".into()],
                        to: done.clone(),
                        to_units: vec!["one".into()],
                        meeting: Default::default(),
                    },
                    Some(&board),
                )
                .await
                .unwrap_err(),
            );
        }
        // Into it: a row at the bottom of the last stored section has
        // nowhere further to go, and no section moves past a derived block.
        let order: Vec<&str> = board
            .sections
            .iter()
            .filter(|section| section.drawn())
            .map(|section| section.key.as_str())
            .collect();
        assert_eq!(order, ["Batch", done.as_str()]);
        let bottom = press(&fixture.ctx, &board, &board, Some("two"), "Batch", true)
            .await
            .unwrap_err();
        assert_eq!(bottom.to_string(), "already at bottom");
        let bottom = press(&fixture.ctx, &board, &board, None, "Batch", true)
            .await
            .unwrap_err();
        assert_eq!(bottom.to_string(), "section already at bottom");
        // Nothing stored changed: off again, the row is where it was filed.
        let after = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert_eq!(after["slugs"], state["slugs"]);
        assert_eq!(after["sectionsOrder"], state["sectionsOrder"]);
        assert_eq!(after["slugs"]["one"]["section"], "Batch");
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn adoption_keeps_every_section_and_stamps_it() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        fixture
            .ctx
            .database
            .call(|store| {
                store.place_slug("one", Some("Live"), false)?;
                store.place_slug("two", Some("Shelved"), false)?;
                store.place_slug("gone", Some("Stale"), false)?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(adopt_explicit_sections(&fixture.ctx).await.unwrap());
        assert!(!adopt_explicit_sections(&fixture.ctx).await.unwrap());
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert_eq!(
            state["sectionsOrder"],
            serde_json::json!([wt_sources::board_layout::INBOX, "Live", "Shelved", "Stale"])
        );
        for name in ["Live", "Shelved", "Stale"] {
            assert!(
                wt_store::section_last_used(&state, name).is_some(),
                "{name}"
            );
        }
        assert_eq!(state["slugs"]["gone"]["section"], "Stale");
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn delete_refuses_a_section_that_changed_and_moves_rows_to_the_inbox() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        fixture
            .ctx
            .database
            .call(|store| Ok(store.place_slug("one", Some("Batch"), false)?))
            .await
            .unwrap();
        let facts = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let board = wt_sources::inventory::board(&fixture.ctx.config, &facts, &state);
        // The user saw Batch empty, but `one` is in it now.
        let stale = delete(&fixture.ctx, "Batch".into(), Seen(vec![]), Some(&board)).await;
        assert!(stale.is_err());
        delete(
            &fixture.ctx,
            "Batch".into(),
            Seen(vec!["one".into()]),
            Some(&board),
        )
        .await
        .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(state["slugs"]["one"]["section"].is_null());
        // The move is the user's own, so the attention feed stays quiet.
        assert!(fixture.ctx.section_writes.consume("one", None));
        assert!(
            !state["sectionsOrder"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "Batch")
        );
        fixture.close().await.unwrap();
    }

    /// A landed row is drawn in a derived block
    /// and stays filed in its section. Deleting that section moves it too,
    /// and the witness the board builds is the stored placement the host
    /// checks, so the delete goes through.
    #[tokio::test]
    async fn delete_counts_a_landed_row_filed_in_the_section_and_drawn_elsewhere() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        ctx.database
            .call(|store| {
                store.place_slug("one", Some("Batch"), false)?;
                Ok(store.place_slug("two", Some("Batch"), false)?)
            })
            .await
            .unwrap();
        let facts = ctx
            .repository
            .inventory_status(&ctx.cancellation)
            .await
            .unwrap();
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let mut board = wt_sources::inventory::board(&ctx.config, &facts, &state);
        let one = board.rows.iter().position(|row| row.key == "one").unwrap();
        board.rows[one].git.landed_on = Some(wt_tui::LandingKind::Base);
        board.rows[one].owed_phase = Some(wt_core::OwedPhase::Done);
        board.rows[one].owed_block = Some(wt_core::OwedBlock::Done);
        wt_sources::board_layout::prepare(&mut board, &state, &ctx.config.branch.base);
        let drawn = |name: &str| {
            board
                .sections
                .iter()
                .find(|section| section.title == name)
                .map(|section| {
                    section
                        .rows
                        .iter()
                        .map(|&row| board.rows[row].key.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        assert_eq!(drawn("Batch"), ["two"]);
        assert_eq!(drawn("Landed"), ["one"]);
        let seen = board.section_witness("Batch");
        assert_eq!(seen, ["one", "two"]);
        // Only what is drawn there is not what is stored there.
        let partial = delete(ctx, "Batch".into(), Seen(vec!["two".into()]), Some(&board)).await;
        assert!(partial.is_err());
        delete(ctx, "Batch".into(), Seen(seen), Some(&board))
            .await
            .unwrap();
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(state["slugs"]["one"]["section"].is_null());
        assert!(state["slugs"]["two"]["section"].is_null());
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn reorder_swaps_only_same_rank_units_and_crosses_into_visible_sections() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let facts = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let mut board = wt_sources::inventory::board(&fixture.ctx.config, &facts, &state);
        let inbox = wt_sources::board_layout::INBOX;
        press(&fixture.ctx, &board, &board, Some("one"), inbox, true)
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        wt_sources::board_layout::prepare(&mut board, &state, &fixture.ctx.config.branch.base);
        let inbox = board
            .sections
            .iter()
            .find(|section| section.key == wt_sources::board_layout::INBOX)
            .unwrap();
        assert_eq!(board.rows[inbox.rows[0]].key, "two");
        let first = inbox.rows[0];
        board.rows[first].work_rank = 0;
        let ctx = fixture.ctx.clone();
        let inbox = wt_sources::board_layout::INBOX;
        let pinned = press(&ctx, &board, &board, Some("two"), inbox, true)
            .await
            .unwrap_err();
        assert_eq!(pinned.to_string(), wt_tui::STATUS_SORT_PINS);
        // The host applies the rule itself to a request that ignores it.
        let pinned = reorder(
            &ctx,
            Some("two".into()),
            inbox.into(),
            true,
            wt_tui::ReorderStep::Pass {
                unit: "two".into(),
                past: "one".into(),
                units: vec!["two".into(), "one".into()],
            },
            Some(&board),
        )
        .await
        .unwrap_err();
        assert_eq!(pinned.to_string(), wt_tui::STATUS_SORT_PINS);
        // A group with no row is not drawn, so moving down past the last row
        // skips it; a section below with a row on screen takes the row.
        board.sections.push(wt_tui::BoardSection {
            key: wt_tui::LANDED_SECTION.into(),
            title: wt_tui::LANDED_TITLE.into(),
            ..Default::default()
        });
        assert!(
            press(&fixture.ctx, &board, &board, Some("one"), inbox, true)
                .await
                .is_err()
        );
        fixture
            .ctx
            .database
            .call(|store| {
                store.place_slug("ghost", Some("Next"), false)?;
                Ok(())
            })
            .await
            .unwrap();
        drawn_alone(&mut board, "ghost", "Next");
        press(&fixture.ctx, &board, &board, Some("one"), inbox, true)
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert_eq!(state["slugs"]["one"]["section"], "Next");
        fixture.close().await.unwrap();
    }

    /// Send the press a person looking at `seen` would make to a host whose
    /// own board is `host`. A press that moves nothing is a notice, as the
    /// terminal says it.
    async fn press(
        ctx: &AppContext,
        seen: &wt_tui::Board,
        host: &wt_tui::Board,
        key: Option<&str>,
        section: &str,
        down: bool,
    ) -> Result<UiReply> {
        let step = wt_tui::plan_reorder(seen, key, section, down)
            .map_err(wt_app_core::host_errors::notice)?;
        reorder(
            ctx,
            key.map(str::to_owned),
            section.to_owned(),
            down,
            step,
            Some(host),
        )
        .await
    }

    /// The same press, also shown on `seen` the way the terminal shows it
    /// before the host has answered.
    async fn press_and_show(
        ctx: &AppContext,
        seen: &mut wt_tui::Board,
        host: &wt_tui::Board,
        key: Option<&str>,
        section: &str,
        down: bool,
    ) -> Result<UiReply> {
        let step = wt_tui::plan_reorder(seen, key, section, down)
            .map_err(wt_app_core::host_errors::notice)?;
        let action = wt_tui::UiAction::Reorder {
            key: key.map(str::to_owned),
            section: section.to_owned(),
            down,
            step: step.clone(),
        };
        show(seen, &action);
        reorder(
            ctx,
            key.map(str::to_owned),
            section.to_owned(),
            down,
            step,
            Some(host),
        )
        .await
    }

    fn show(seen: &mut wt_tui::Board, action: &wt_tui::UiAction) {
        use wt_runtime::Mutation;
        let wt_tui::Effect::Mutation(shown) = action.effect(seen) else {
            panic!("a reorder changes the board");
        };
        shown.apply(seen);
    }

    /// Show and send a press already resolved from `seen`.
    async fn send_shown(
        ctx: &AppContext,
        seen: &mut wt_tui::Board,
        host: &wt_tui::Board,
        key: &str,
        section: &str,
        down: bool,
        step: &wt_tui::ReorderStep,
    ) -> Result<UiReply> {
        show(
            seen,
            &wt_tui::UiAction::Reorder {
                key: Some(key.to_owned()),
                section: section.to_owned(),
                down,
                step: step.clone(),
            },
        );
        reorder(
            ctx,
            Some(key.to_owned()),
            section.to_owned(),
            down,
            step.clone(),
            Some(host),
        )
        .await
    }

    async fn stored(fixture: &wt_app_core::test_support::CommandFixture) -> serde_json::Value {
        fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap()
    }

    /// `board` laid out again from what is stored now.
    async fn relaid(
        fixture: &wt_app_core::test_support::CommandFixture,
        board: &wt_tui::Board,
    ) -> wt_tui::Board {
        let mut board = board.clone();
        // The board source files a remote row from the controller's layout.
        let mut state = stored(fixture).await;
        let remote = state["remoteLayouts"].clone();
        for (key, layout) in remote.as_object().into_iter().flatten() {
            state["slugs"][key] = layout.clone();
        }
        wt_sources::board_layout::prepare(&mut board, &state, &fixture.ctx.config.branch.base);
        board
    }

    fn drawn(board: &wt_tui::Board, section: &str) -> Vec<String> {
        board
            .sections
            .iter()
            .find(|drawn| drawn.key == section)
            .map(|drawn| {
                drawn
                    .rows
                    .iter()
                    .map(|&row| board.rows[row].key.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The fixture's board with rows that exist only on it. A reorder
    /// writes placement, which needs no checkout.
    async fn board_with(
        fixture: &wt_app_core::test_support::CommandFixture,
        extra: &[&str],
    ) -> wt_tui::Board {
        let facts = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let state = stored(fixture).await;
        let mut board = wt_sources::inventory::board(&fixture.ctx.config, &facts, &state);
        for key in extra {
            let mut row = board
                .rows
                .iter()
                .find(|row| row.key == "one")
                .unwrap()
                .clone();
            row.key = (*key).into();
            row.slug = (*key).into();
            row.branch = format!("feature/{key}");
            row.id = None;
            if let Some(reference) = wt_core::parse_worktree_ledger_key(key)
                && let wt_core::WorktreeRef::Remote { host, .. } = reference
            {
                row.host = Some(host);
            }
            board.rows.push(row);
        }
        relaid(fixture, &board).await
    }

    /// Draw `key`, a copy of row "one", alone in `section`: a section is on
    /// screen only while a row is drawn in it.
    fn drawn_alone(board: &mut wt_tui::Board, key: &str, section: &str) {
        let mut row = board
            .rows
            .iter()
            .find(|row| row.key == "one")
            .unwrap()
            .clone();
        row.key = key.into();
        row.slug = key.into();
        row.branch = format!("feature/{key}");
        row.id = None;
        row.git.landed_on = None;
        row.stack_parent = None;
        board.rows.push(row);
        board.sections.push(wt_tui::BoardSection {
            key: section.into(),
            title: section.into(),
            rows: vec![board.rows.len() - 1],
            ..Default::default()
        });
    }

    fn is_stale(error: &anyhow::Error) -> bool {
        error
            .chain()
            .any(|cause| cause.is::<wt_app_core::host_errors::Stale>())
    }

    /// A crossing names how its stack meets the rows of the section it
    /// enters, as the person saw it; this board only checks those are still
    /// its stacks, and refuses the step as stale when they are not.
    #[test]
    fn a_crossing_whose_stack_no_longer_meets_the_rows_it_names_is_stale() {
        let row = |key: &str, parent: Option<&str>| wt_tui::BoardRow {
            key: key.into(),
            stack_parent: parent.map(Into::into),
            ..wt_tui::BoardRow::default()
        };
        let board = wt_tui::Board {
            rows: vec![
                row("root", None),
                row("mid", Some("root")),
                row("leaf", Some("mid")),
                row("other", None),
            ],
            ..wt_tui::Board::default()
        };
        let check = |unit: &str, meets: &[&str], onto: Option<&str>, to_units: &[&str]| {
            let owned =
                |keys: &[&str]| keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>();
            check_meeting(
                &board,
                unit,
                &[unit.to_owned()],
                &owned(meets),
                onto,
                "Two",
                &owned(to_units),
            )
        };
        check("mid", &["root", "leaf"], Some("root"), &["root", "other"]).unwrap();
        check("root", &["mid", "leaf"], None, &["mid", "other"]).unwrap();
        for error in [
            check("mid", &["other"], None, &["other"]),
            check("mid", &[], Some("other"), &["other"]),
            check("leaf", &[], Some("root"), &["other"]),
        ] {
            assert!(is_stale(&error.unwrap_err()));
        }
    }

    /// A row drawn where the unit enters that is stacked on it here, though
    /// the person's board did not show it so, would be restated as staying
    /// while it is drawn with the arriving stack. A row this board draws
    /// there that the person did not list there is only this board being
    /// behind a burst, and is no reason to refuse.
    #[test]
    fn a_crossing_that_leaves_out_a_row_stacked_on_it_here_is_stale() {
        let row = |key: &str, parent: Option<&str>| wt_tui::BoardRow {
            key: key.into(),
            stack_parent: parent.map(Into::into),
            ..wt_tui::BoardRow::default()
        };
        let section = |key: &str, rows: Vec<usize>| wt_tui::BoardSection {
            key: key.into(),
            title: key.into(),
            rows,
            ..wt_tui::BoardSection::default()
        };
        let board = wt_tui::Board {
            rows: vec![
                row("moving", None),
                row("joined", Some("moving")),
                row("behind", Some("moving")),
                row("other", None),
            ],
            sections: vec![section("One", vec![0]), section("Two", vec![1, 2, 3])],
            ..wt_tui::Board::default()
        };
        let cross = |to_units: &[&str]| {
            plan_reorder_write(
                Some("moving"),
                "One",
                true,
                wt_tui::ReorderStep::Cross {
                    unit: "moving".into(),
                    rows: vec!["moving".into()],
                    units: vec!["moving".into()],
                    to: "Two".into(),
                    to_units: to_units.iter().map(|key| (*key).to_owned()).collect(),
                    meeting: Box::default(),
                },
                &board,
            )
        };
        let Err(error) = cross(&["joined", "other"]) else {
            panic!("a crossing that leaves out a row stacked on it is refused");
        };
        assert!(is_stale(&error), "{error:#}");
        cross(&["other"]).unwrap();
    }

    /// The regression this guards: the host chose the neighbour from its own
    /// board, which still showed the order from before its last write, and
    /// swapped the same pair back.
    #[tokio::test]
    async fn a_burst_of_presses_lands_each_one_on_a_host_whose_board_is_behind() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = fixture.ctx.clone();
        let inbox = wt_sources::board_layout::INBOX;
        // The host's board is never read again here; the person's follows
        // each press.
        let behind = board_with(&fixture, &["four", "three"]).await;
        assert_eq!(drawn(&behind, inbox), ["four", "one", "three", "two"]);
        let mut seen = behind.clone();
        for _ in 0..3 {
            press_and_show(&ctx, &mut seen, &behind, Some("four"), inbox, true)
                .await
                .unwrap();
        }
        assert_eq!(drawn(&seen, inbox), ["one", "three", "two", "four"]);
        assert_eq!(
            drawn(&relaid(&fixture, &behind).await, inbox),
            drawn(&seen, inbox)
        );
        for _ in 0..2 {
            press_and_show(&ctx, &mut seen, &behind, Some("four"), inbox, false)
                .await
                .unwrap();
        }
        assert_eq!(drawn(&seen, inbox), ["one", "four", "three", "two"]);
        assert_eq!(
            drawn(&relaid(&fixture, &behind).await, inbox),
            drawn(&seen, inbox)
        );

        // A press resolved from the board that shows none of it is refused
        // inside the write, and stores nothing.
        let before = stored(&fixture).await;
        let error = press(&ctx, &behind, &behind, Some("four"), inbox, true)
            .await
            .unwrap_err();
        assert!(is_stale(&error), "{error:#}");
        assert_eq!(stored(&fixture).await, before);

        // Another process reorders the section between the person's look
        // and their press.
        fixture
            .ctx
            .database
            .call(|store| {
                let theirs: Vec<String> =
                    ["one", "four", "three", "two"].map(str::to_owned).to_vec();
                let theirs: Vec<wt_store::ShownUnit> = theirs
                    .into_iter()
                    .map(|key| wt_store::ShownUnit {
                        key,
                        band: 0,
                        anchored: false,
                    })
                    .collect();
                let shown = wt_store::ShownSection {
                    name: None,
                    drawn: &theirs,
                };
                Ok(store.swap_shown_units(shown, "three", "two")?)
            })
            .await
            .unwrap()
            .unwrap();
        let error = press(&ctx, &seen, &behind, Some("one"), inbox, true)
            .await
            .unwrap_err();
        assert!(is_stale(&error), "{error:#}");
        assert_eq!(error.to_string(), "three and ZR two have changed places");
        // The list then shows the true order, and a press from it goes through.
        let truth = relaid(&fixture, &behind).await;
        assert_eq!(drawn(&truth, inbox), ["one", "four", "two", "three"]);
        press(&ctx, &truth, &behind, Some("one"), inbox, true)
            .await
            .unwrap();
        assert_eq!(
            drawn(&relaid(&fixture, &behind).await, inbox),
            ["four", "one", "two", "three"]
        );
        // A row the host no longer lists was shown by an older board.
        let mut gone = behind.clone();
        gone.rows.retain(|row| row.key != "three");
        let error = press(&ctx, &truth, &gone, Some("one"), inbox, true)
            .await
            .unwrap_err();
        assert!(is_stale(&error), "{error:#}");
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_stack_reorders_as_one_unit_and_remote_rows_keep_their_own_layout() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = fixture.ctx.clone();
        let inbox = wt_sources::board_layout::INBOX;
        fixture
            .ctx
            .database
            .call(|store| {
                store.set_slug_base("two", Some(("feature/one", None)))?;
                Ok(())
            })
            .await
            .unwrap();
        let remote = "@remote/box/far";
        let behind = board_with(&fixture, &["three", remote]).await;
        // A unit sorts by its root, wherever its members would sort alone.
        assert_eq!(drawn(&behind, inbox), [remote, "one", "two", "three"]);
        let two = behind.rows.iter().find(|row| row.key == "two").unwrap();
        assert_eq!(two.stack_parent.as_deref(), Some("one"));
        let mut seen = behind.clone();
        // From the member: the whole stack passes its neighbour.
        press_and_show(&ctx, &mut seen, &behind, Some("two"), inbox, true)
            .await
            .unwrap();
        assert_eq!(drawn(&seen, inbox), [remote, "three", "one", "two"]);
        assert_eq!(
            drawn(&relaid(&fixture, &behind).await, inbox),
            drawn(&seen, inbox)
        );
        // The remote row's order is the controller's, in its own collection.
        press_and_show(&ctx, &mut seen, &behind, Some(remote), inbox, true)
            .await
            .unwrap();
        assert_eq!(drawn(&seen, inbox), ["three", remote, "one", "two"]);
        assert_eq!(
            drawn(&relaid(&fixture, &behind).await, inbox),
            drawn(&seen, inbox)
        );
        let state = stored(&fixture).await;
        assert!(state["remoteLayouts"][remote]["order"].is_number());
        assert!(state["slugs"].get(remote).is_none());

        // A member filed in another section is a unit there, and crossing
        // back takes only it.
        fixture
            .ctx
            .database
            .call(|store| {
                store.move_worktrees_to_section(&["two".to_owned()], Some("Later"))?;
                Ok(())
            })
            .await
            .unwrap();
        let split = relaid(&fixture, &behind).await;
        assert_eq!(drawn(&split, "Later"), ["two"]);
        assert_eq!(drawn(&split, inbox), ["three", remote, "one"]);
        let mut seen = split.clone();
        // The Inbox is drawn above Later here, so up leaves Later for its
        // bottom.
        press_and_show(&ctx, &mut seen, &split, Some("two"), "Later", false)
            .await
            .unwrap();
        let state = stored(&fixture).await;
        assert!(state["slugs"]["two"]["section"].is_null());
        assert!(state["slugs"]["one"]["section"].is_null());
        assert_eq!(drawn(&seen, inbox), ["three", remote, "one", "two"]);
        assert_eq!(
            drawn(&relaid(&fixture, &split).await, inbox),
            drawn(&seen, inbox)
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn status_sort_compares_and_moves_only_within_one_status() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = fixture.ctx.clone();
        let inbox = wt_sources::board_layout::INBOX;
        // Stored manual order: one, three, two.
        fixture
            .ctx
            .database
            .call(|store| {
                for key in ["one", "three", "two"] {
                    store.place_slug(key, None, false)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        // Status sort draws "three" first: its status ranks before theirs.
        let mut board = board_with(&fixture, &["three"]).await;
        assert_eq!(drawn(&board, inbox), ["one", "three", "two"]);
        let index = |board: &wt_tui::Board, key: &str| {
            board.rows.iter().position(|row| row.key == key).unwrap()
        };
        let (one, two, three) = (
            index(&board, "one"),
            index(&board, "two"),
            index(&board, "three"),
        );
        board.rows[three].work_rank = 0;
        let section = board
            .sections
            .iter_mut()
            .find(|section| section.key == inbox)
            .unwrap();
        section.rows = vec![three, one, two];
        // "one" passes "two"; "three" keeps its place in the manual order
        // although the list drawn does not show it there.
        let mut seen = board.clone();
        press_and_show(&ctx, &mut seen, &board, Some("one"), inbox, true)
            .await
            .unwrap();
        assert_eq!(drawn(&seen, inbox), ["three", "two", "one"]);
        assert_eq!(
            drawn(&relaid(&fixture, &board).await, inbox),
            ["three", "two", "one"]
        );
        // A neighbour of another status is not passed.
        let pinned = press(&ctx, &seen, &board, Some("two"), inbox, false)
            .await
            .unwrap_err();
        assert_eq!(pinned.to_string(), wt_tui::STATUS_SORT_PINS);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_section_moves_past_the_one_shown_on_a_host_whose_board_is_behind() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = fixture.ctx.clone();
        fixture
            .ctx
            .database
            .call(|store| {
                store.place_slug("one", Some("First"), false)?;
                store.place_slug("two", Some("Second"), false)?;
                store.place_slug("ghost", Some("Third"), false)?;
                Ok(())
            })
            .await
            .unwrap();
        let behind = board_with(&fixture, &["ghost"]).await;
        let named = |board: &wt_tui::Board| -> Vec<String> {
            board
                .sections
                .iter()
                .filter(|section| !section.key.starts_with('\0'))
                .map(|section| section.key.clone())
                .collect()
        };
        assert_eq!(named(&behind), ["First", "Second", "Third"]);
        let mut seen = behind.clone();
        for _ in 0..2 {
            press_and_show(&ctx, &mut seen, &behind, None, "First", true)
                .await
                .unwrap();
        }
        assert_eq!(named(&seen), ["Second", "Third", "First"]);
        assert_eq!(named(&relaid(&fixture, &behind).await), named(&seen));
        let error = press(&ctx, &behind, &behind, None, "First", true)
            .await
            .unwrap_err();
        assert!(is_stale(&error), "{error:#}");
        assert_eq!(named(&relaid(&fixture, &behind).await), named(&seen));
        // A crossing refused inside the write leaves no claim that the move
        // was this process's own.
        let crossing = |rows: &[&str], to_units: &[&str]| wt_tui::ReorderStep::Cross {
            unit: "two".into(),
            rows: rows.iter().map(|row| (*row).to_owned()).collect(),
            units: vec!["two".into()],
            to: "Third".into(),
            to_units: to_units.iter().map(|unit| (*unit).to_owned()).collect(),
            meeting: Default::default(),
        };
        let cross = |step| {
            reorder(
                &ctx,
                Some("two".into()),
                "Second".into(),
                true,
                step,
                Some(&behind),
            )
        };
        let error = cross(crossing(&["two"], &["one"])).await.unwrap_err();
        assert!(is_stale(&error), "{error:#}");
        assert_eq!(error.to_string(), "NH one is filed elsewhere now");
        assert!(!fixture.ctx.section_writes.consume("two", Some("Third")));
        // Rows that are not one stack do not move as one unit.
        let error = cross(crossing(&["two", "one"], &[])).await.unwrap_err();
        assert!(is_stale(&error), "{error:#}");
        assert_eq!(stored(&fixture).await["slugs"]["one"]["section"], "First");
        // A row at the edge enters the section the person saw next.
        press_and_show(&ctx, &mut seen, &behind, Some("two"), "Second", true)
            .await
            .unwrap();
        assert_eq!(stored(&fixture).await["slugs"]["two"]["section"], "Third");
        assert!(fixture.ctx.section_writes.consume("two", Some("Third")));
        fixture.close().await.unwrap();
    }

    /// A row of a fabricated board: what is stored for it, and whether the
    /// board lists it. A reorder writes placement, which needs no checkout.
    #[derive(Clone, Debug)]
    struct Fabricated {
        /// A remote host's row when it is a remote ledger key.
        key: String,
        /// `None` is the Inbox.
        section: Option<&'static str>,
        order: Option<f64>,
        /// Created from the board: behind this row, or first when `None`.
        created_after: Option<Option<String>>,
        /// The branch of the row it is stacked on.
        stacked_on: Option<String>,
        status: Option<wt_core::WorkState>,
        /// Filed in the section and not listed by the board.
        hidden: bool,
    }

    impl Fabricated {
        fn new(key: &str, section: &'static str) -> Self {
            Self {
                key: key.to_owned(),
                section: Some(section),
                order: None,
                created_after: None,
                stacked_on: None,
                status: None,
                hidden: false,
            }
        }

        fn branch(&self) -> &str {
            self.key.rsplit('/').next().unwrap_or(&self.key)
        }
    }

    /// The sections the fabricated board draws, by key, in the order drawn.
    const FABRICATED_SECTIONS: [&str; 4] = [wt_sources::board_layout::INBOX, "S", "T", "U"];

    /// Store `rows` as the whole layout and return the rows a board lists.
    async fn fabricate(
        fixture: &wt_app_core::test_support::CommandFixture,
        rows: &[Fabricated],
    ) -> Vec<wt_tui::BoardRow> {
        let mut slugs = serde_json::Map::new();
        let mut remote = serde_json::Map::new();
        let mut listed = Vec::new();
        for row in rows {
            let record = row
                .status
                .map(|state| wt_core::WorkStatusRecord::new(state, "2026-10-11T00:00:00Z"));
            let mut entry = serde_json::json!({ "section": row.section });
            if let Some(order) = row.order {
                entry["order"] = serde_json::json!(order);
            }
            if let Some(after) = &row.created_after {
                entry["order"] = serde_json::Value::Null;
                entry["creationAfter"] = serde_json::json!(after);
            }
            if let Some(base) = &row.stacked_on {
                entry["baseBranch"] = serde_json::json!(base);
            }
            if let Some(record) = &record {
                entry["work"] = serde_json::to_value(record).unwrap();
                assert!(wt_core::parse_work_status(&entry["work"]).is_some());
            }
            let host = match wt_core::parse_worktree_ledger_key(&row.key) {
                Some(wt_core::WorktreeRef::Remote { host, .. }) => Some(host),
                _ => None,
            };
            if host.is_some() {
                remote.insert(row.key.clone(), entry);
            } else {
                slugs.insert(row.key.clone(), entry);
            }
            if !row.hidden {
                listed.push(wt_tui::BoardRow {
                    key: row.key.clone(),
                    host,
                    slug: row.branch().to_owned(),
                    title: row.key.clone(),
                    branch: row.branch().to_owned(),
                    base_branch: row.stacked_on.clone(),
                    work_rank: wt_core::work_record_rank(record.as_ref()),
                    work: record.map(|record| wt_tui::WorkPresentation {
                        record: Some(record),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            }
        }
        let state = serde_json::json!({
            "sectionsOrder": ["S", "T", "U"],
            "slugs": slugs,
            "remoteLayouts": remote,
        });
        fixture
            .ctx
            .database
            .call(move |store| Ok(store.write_repository_state_json(&state.to_string())?))
            .await
            .unwrap();
        listed
    }

    /// What is stored, as the board source hands it to the layout: a remote
    /// row's placement is the controller's.
    async fn stored_layout(
        fixture: &wt_app_core::test_support::CommandFixture,
        listed: &[wt_tui::BoardRow],
    ) -> serde_json::Value {
        let mut state = stored(fixture).await;
        let remote = state["remoteLayouts"].clone();
        for (key, layout) in remote.as_object().into_iter().flatten() {
            let mut entry = serde_json::json!({});
            for field in [
                "section",
                "order",
                "creationAfter",
                "creationSlot",
                "creationAs",
                "unitIdentity",
            ] {
                if let Some(value) = layout.get(field) {
                    entry[field] = value.clone();
                }
            }
            // What its host says of a row it lists; of one it no longer
            // lists the controller has only the placement.
            if listed.iter().any(|row| row.key == *key) {
                entry["baseBranch"] = layout["baseBranch"].clone();
                entry["work"] = layout["work"].clone();
            }
            state["slugs"][key] = entry;
        }
        state
    }

    /// The board the layout draws from what is stored now.
    async fn laid_out(
        fixture: &wt_app_core::test_support::CommandFixture,
        rows: &[wt_tui::BoardRow],
    ) -> wt_tui::Board {
        laid_out_with(fixture, rows, |_| {}).await
    }

    /// The same, for a board the caller says more about first.
    async fn laid_out_with(
        fixture: &wt_app_core::test_support::CommandFixture,
        rows: &[wt_tui::BoardRow],
        tell: impl FnOnce(&mut wt_tui::Board),
    ) -> wt_tui::Board {
        let mut board = wt_tui::Board {
            rows: rows.to_vec(),
            ..Default::default()
        };
        tell(&mut board);
        wt_sources::board_layout::prepare(
            &mut board,
            &stored_layout(fixture, rows).await,
            &fixture.ctx.config.branch.base,
        );
        board
    }

    /// Status sort draws a row that has a status by that status, also one
    /// created from the board that was never ordered. Taken for a row still
    /// behind the row it was created after, it was stored on the near side
    /// of its neighbour: accepted, shown, and drawn back.
    #[tokio::test]
    async fn under_status_sort_a_started_row_created_from_the_board_passes_its_neighbour() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = fixture.ctx.clone();
        let rows = [
            Fabricated {
                order: Some(5.0),
                status: Some(wt_core::WorkState::Ready),
                ..Fabricated::new("p", "S")
            },
            Fabricated {
                order: Some(1.0),
                status: Some(wt_core::WorkState::Review),
                ..Fabricated::new("q", "S")
            },
            Fabricated {
                created_after: Some(Some("p".into())),
                status: Some(wt_core::WorkState::Review),
                ..Fabricated::new("a", "S")
            },
            Fabricated {
                order: Some(2.0),
                status: Some(wt_core::WorkState::Review),
                ..Fabricated::new("z", "S")
            },
        ];
        for (key, down, expected) in [
            ("a", true, ["p", "q", "a", "z"]),
            ("q", false, ["p", "q", "a", "z"]),
            // Neither of the pair is that row, and it still must not move.
            ("q", true, ["p", "a", "z", "q"]),
            ("z", false, ["p", "a", "z", "q"]),
        ] {
            let listed = fabricate(&fixture, &rows).await;
            let board = laid_out(&fixture, &listed).await;
            assert_eq!(drawn(&board, "S"), ["p", "a", "q", "z"]);
            let mut seen = board.clone();
            press_and_show(&ctx, &mut seen, &board, Some(key), "S", down)
                .await
                .unwrap();
            assert_eq!(drawn(&seen, "S"), expected, "{key} down={down}");
            assert_eq!(
                drawn(&laid_out(&fixture, &listed).await, "S"),
                expected,
                "{key} down={down}"
            );
        }
        fixture.close().await.unwrap();
    }

    /// A held J crosses a section edge and goes on in the next section
    /// before this host has read its own write. The row was created from
    /// the board and has no status, so the host's board still shows it at
    /// its creation position; the crossing gave it a stored order.
    #[tokio::test]
    async fn a_row_at_its_creation_position_crosses_an_edge_and_goes_on() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = fixture.ctx.clone();
        let rows = [
            Fabricated {
                order: Some(1.0),
                ..Fabricated::new("x", "S")
            },
            Fabricated {
                created_after: Some(Some("x".into())),
                ..Fabricated::new("new", "S")
            },
            Fabricated {
                order: Some(1.0),
                ..Fabricated::new("t1", "T")
            },
            Fabricated {
                order: Some(2.0),
                ..Fabricated::new("t2", "T")
            },
        ];
        let listed = fabricate(&fixture, &rows).await;
        let behind = laid_out(&fixture, &listed).await;
        assert_eq!(drawn(&behind, "S"), ["x", "new"]);
        let mut seen = behind.clone();
        let mut section = "S";
        for expected in [
            ["new", "t1", "t2"],
            ["t1", "new", "t2"],
            ["t1", "t2", "new"],
        ] {
            press_and_show(&ctx, &mut seen, &behind, Some("new"), section, true)
                .await
                .unwrap();
            section = "T";
            assert_eq!(drawn(&seen, "T"), expected);
            assert_eq!(drawn(&laid_out(&fixture, &listed).await, "T"), expected);
        }
        fixture.close().await.unwrap();
    }

    /// A row created from the board and never ordered is drawn behind the
    /// row it was created after. When that row is no longer drawn in the
    /// section, by whatever path, the new row stays where it is drawn
    /// instead of jumping to the top of the section.
    #[tokio::test]
    async fn a_row_at_its_creation_position_keeps_its_place_when_the_row_before_it_leaves() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ordered = |key: &str, order: f64| Fabricated {
            order: Some(order),
            ..Fabricated::new(key, "S")
        };
        let rows = [
            ordered("p", 0.0),
            ordered("x", 1.0),
            Fabricated {
                created_after: Some(Some("x".into())),
                ..Fabricated::new("new", "S")
            },
            // Created after the new row in turn.
            Fabricated {
                created_after: Some(Some("new".into())),
                ..Fabricated::new("newer", "S")
            },
            ordered("y", 2.0),
        ];
        let stays = ["p", "new", "newer", "y"];
        let without = |listed: &[wt_tui::BoardRow], gone: &str| -> Vec<wt_tui::BoardRow> {
            listed
                .iter()
                .filter(|row| row.key != gone)
                .cloned()
                .collect()
        };
        let start = || async {
            let listed = fabricate(&fixture, &rows).await;
            let board = laid_out(&fixture, &listed).await;
            assert_eq!(drawn(&board, "S"), ["p", "x", "new", "newer", "y"]);
            listed
        };
        let database = &fixture.ctx.database;

        // Filed elsewhere: `wt section mv` and the section menu.
        let listed = start().await;
        database
            .call(|store| Ok(store.move_worktrees_to_section(&["x".to_owned()], Some("T"))?))
            .await
            .unwrap();
        let board = laid_out(&fixture, &listed).await;
        assert_eq!(drawn(&board, "S"), stays, "moved");
        assert_eq!(drawn(&board, "T"), ["x"]);
        // The same through the write that places one row.
        let listed = start().await;
        database
            .call(|store| Ok(store.place_slug("x", None, false)?))
            .await
            .unwrap();
        let board = laid_out(&fixture, &listed).await;
        assert_eq!(drawn(&board, "S"), stays, "placed");

        // Landed into the Landed block: still filed in the section, drawn
        // elsewhere, and nothing is written.
        let listed = start().await;
        let board = laid_out_with(&fixture, &listed, |board| {
            board.rows[1].git.landed_on = Some(wt_tui::LandingKind::Base);
            board.rows[1].owed_block = Some(wt_core::OwedBlock::Done);
        })
        .await;
        assert_eq!(drawn(&board, "S"), stays, "landed");
        assert_eq!(drawn(&board, wt_tui::LANDED_SECTION), ["x"]);

        // Removed: its record is cleared, or reaped with its checkout.
        let listed = start().await;
        database
            .call(|store| Ok(store.clear_slug_state("x")?))
            .await
            .unwrap();
        let board = laid_out(&fixture, &without(&listed, "x")).await;
        assert_eq!(drawn(&board, "S"), stays, "cleared");
        let listed = start().await;
        database
            .call(|store| {
                let live = ["p", "new", "newer", "y"].map(str::to_owned).into();
                Ok(store.reap_wt_state(&live)?)
            })
            .await
            .unwrap();
        let board = laid_out(&fixture, &without(&listed, "x")).await;
        assert_eq!(drawn(&board, "S"), stays, "reaped");

        // The row in between leaves: the one behind it follows what
        // that one followed.
        let listed = start().await;
        database
            .call(|store| Ok(store.move_worktrees_to_section(&["new".to_owned()], Some("T"))?))
            .await
            .unwrap();
        let board = laid_out(&fixture, &listed).await;
        assert_eq!(drawn(&board, "S"), ["p", "x", "newer", "y"]);

        // The section is deleted: its rows go to the Inbox in the order
        // they had, the new rows still behind the row before them.
        let listed = start().await;
        database
            .call(|store| Ok(store.remove_section("S")?))
            .await
            .unwrap();
        let board = laid_out(&fixture, &listed).await;
        assert_eq!(
            drawn(&board, wt_sources::board_layout::INBOX),
            ["p", "x", "new", "newer", "y"],
            "deleted"
        );
        fixture.close().await.unwrap();
    }

    /// A removal does not delete the removed worktree's record: it records
    /// the removal, and then the board no longer lists the row. A row created after it stays where it is drawn
    /// throughout, and so does a chain of them when a cleanup removes
    /// several rows at once.
    #[tokio::test]
    async fn a_row_at_its_creation_position_keeps_its_place_through_a_removal() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let database = &fixture.ctx.database;
        let trunk = fixture.ctx.config.branch.base.clone();
        for ordered in [false, true] {
            let said = format!("rows ordered: {ordered}");
            let placed = |key: &str, order: f64| Fabricated {
                order: ordered.then_some(order),
                ..Fabricated::new(key, "S")
            };
            let rows = [
                Fabricated {
                    status: Some(wt_core::WorkState::Working),
                    ..placed("w", 0.0)
                },
                placed("x", 1.0),
                Fabricated {
                    created_after: Some(Some("x".into())),
                    ..Fabricated::new("new", "S")
                },
                Fabricated {
                    created_after: Some(Some("new".into())),
                    ..Fabricated::new("newer", "S")
                },
                placed("y", 2.0),
                placed("z", 3.0),
            ];
            for removed in [&["x"][..], &["x", "new"], &["new"]] {
                let listed = fabricate(&fixture, &rows).await;
                let board = laid_out(&fixture, &listed).await;
                assert_eq!(
                    drawn(&board, "S"),
                    ["w", "x", "new", "newer", "y", "z"],
                    "{said}"
                );
                let stays: Vec<&str> = ["w", "x", "new", "newer", "y", "z"]
                    .into_iter()
                    .filter(|key| !removed.contains(key))
                    .collect();
                // Running: drawn in place as being removed.
                let board = laid_out_with(&fixture, &listed, |board| {
                    for row in &mut board.rows {
                        if removed.contains(&row.key.as_str()) {
                            row.removal = Some(wt_tui::RemovalView {
                                checkout_absent: true,
                                ..Default::default()
                            });
                        }
                    }
                })
                .await;
                assert_eq!(
                    drawn(&board, "S"),
                    ["w", "x", "new", "newer", "y", "z"],
                    "removing, {said}"
                );
                // Committed: the removal is recorded and the row is gone.
                for key in removed {
                    let (key, trunk) = ((*key).to_owned(), trunk.clone());
                    database
                        .call(move |store| {
                            store.reparent_base_references(&key, &trunk, Some(&key))?;
                            store.record_removed_worktrees(
                                &[wt_store::RemovedWorktree {
                                    slug: key.clone(),
                                    branch: key.clone(),
                                    removed_at: "2026-11-28T00:00:00.000Z".into(),
                                    work: None,
                                    automations_paused: None,
                                    extra: Default::default(),
                                }],
                                1_795_824_000_000,
                            )?;
                            Ok(())
                        })
                        .await
                        .unwrap();
                }
                let left: Vec<wt_tui::BoardRow> = listed
                    .iter()
                    .filter(|row| !removed.contains(&row.key.as_str()))
                    .cloned()
                    .collect();
                let board = laid_out(&fixture, &left).await;
                assert_eq!(drawn(&board, "S"), stays, "removed {removed:?}, {said}");
            }
            // The row before it lands into the Landed block.
            let listed = fabricate(&fixture, &rows).await;
            let board = laid_out_with(&fixture, &listed, |board| {
                board.rows[1].git.landed_on = Some(wt_tui::LandingKind::Base);
                board.rows[1].owed_block = Some(wt_core::OwedBlock::Done);
            })
            .await;
            assert_eq!(
                drawn(&board, "S"),
                ["w", "new", "newer", "y", "z"],
                "{said}"
            );
            assert_eq!(drawn(&board, wt_tui::LANDED_SECTION), ["x"], "{said}");
        }
        fixture.close().await.unwrap();
    }

    /// The store calls a removal makes for a local row once it is done. The
    /// row's own record stays.
    async fn remove(fixture: &wt_app_core::test_support::CommandFixture, key: &str) {
        // A remote row is removed on its host, which then stops listing it.
        if wt_core::is_remote_worktree_ledger_key(key) {
            return;
        }
        let (key, trunk) = (key.to_owned(), fixture.ctx.config.branch.base.clone());
        fixture
            .ctx
            .database
            .call(move |store| {
                store.reparent_base_references(&key, &trunk, Some(&key))?;
                store.record_removed_worktrees(
                    &[wt_store::RemovedWorktree {
                        slug: key.clone(),
                        branch: key.clone(),
                        removed_at: "2026-11-28T00:00:00.000Z".into(),
                        work: None,
                        automations_paused: None,
                        extra: Default::default(),
                    }],
                    1_795_824_000_000,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    /// Several rows of a section were created from the board and never
    /// ordered, some after each other, some after rows that are removed one
    /// by one. Two of them come to follow removed rows that would both be
    /// drawn behind the same remaining row. No removal may change the order
    /// of the rows that remain.
    #[tokio::test]
    async fn removing_rows_keeps_the_order_of_the_rows_created_after_them() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        for ordered in [true, false] {
            let said = format!("rows ordered: {ordered}");
            let placed = |key: &str, order: f64| Fabricated {
                order: ordered.then_some(order),
                ..Fabricated::new(key, "S")
            };
            let fresh = |key: &str, after: &str| Fabricated {
                created_after: Some(Some(after.to_owned())),
                ..Fabricated::new(key, "S")
            };
            let rows = [
                placed("a01", 1.0),
                placed("a02", 2.0),
                fresh("F-dd", "a02"),
                placed("a03", 3.0),
                fresh("F-ee", "a03"),
                placed("a04", 4.0),
                fresh("F-bb", "a04"),
                fresh("F-cc", "F-bb"),
                fresh("F-ff", "F-cc"),
                placed("a07", 7.0),
                placed("a08", 8.0),
            ];
            let mut listed = fabricate(&fixture, &rows).await;
            let mut expected = drawn(&laid_out(&fixture, &listed).await, "S");
            assert_eq!(
                expected,
                [
                    "a01", "a02", "F-dd", "a03", "F-ee", "a04", "F-bb", "F-cc", "F-ff", "a07",
                    "a08"
                ],
                "{said}"
            );
            // Some also drop the removed row's record, as a re-created
            // slug does: what followed it is told where it was.
            for (gone, forgotten) in [
                ("a02", false),
                ("a03", false),
                ("a04", true),
                ("F-cc", false),
                ("a07", true),
                ("a01", true),
            ] {
                remove(&fixture, gone).await;
                if forgotten {
                    let gone = gone.to_owned();
                    fixture
                        .ctx
                        .database
                        .call(move |store| Ok(store.clear_slug_state(&gone)?))
                        .await
                        .unwrap();
                }
                listed.retain(|row| row.key != gone);
                expected.retain(|key| key != gone);
                assert_eq!(
                    drawn(&laid_out(&fixture, &listed).await, "S"),
                    expected,
                    "after removing {gone}, {said}"
                );
            }
        }
        fixture.close().await.unwrap();
    }

    /// Three removals whose rows used to be redrawn elsewhere: the first row
    /// of a stack, a remote row, and a fresh row whose slug is then created
    /// again.
    #[tokio::test]
    async fn removing_a_stack_row_a_remote_row_or_a_recreated_slug_keeps_the_rest_in_place() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let database = &fixture.ctx.database;
        let on = |key: &str, order: Option<f64>| Fabricated {
            order,
            ..Fabricated::new(key, "S")
        };
        let stacked = |key: &str, on: &str| Fabricated {
            stacked_on: Some(on.to_owned()),
            ..Fabricated::new(key, "S")
        };
        let fresh = |key: &str, after: &str| Fabricated {
            created_after: Some(Some(after.to_owned())),
            ..Fabricated::new(key, "S")
        };
        let without = |listed: &[wt_tui::BoardRow], gone: &str| -> Vec<wt_tui::BoardRow> {
            listed
                .iter()
                .filter(|row| row.key != gone)
                .cloned()
                .collect()
        };
        // The first row of a stack: drawn by its order, never ordered,
        // and at its creation position. The rows stacked on it are
        // units of their own now, and stay where the unit was, with
        // what was created after its rows behind all of them.
        for root in [on("root", Some(2.0)), on("root", None), fresh("root", "p")] {
            let ordered = root.created_after.is_some() || root.order.is_some();
            let said = format!("the stack's first row: {root:?}");
            let rows = [
                on("p", ordered.then_some(1.0)),
                root,
                stacked("k2", "root"),
                stacked("k1", "root"),
                stacked("deep", "k1"),
                fresh("f", "deep"),
                fresh("g", "root"),
                on("z", ordered.then_some(3.0)),
            ];
            let listed = fabricate(&fixture, &rows).await;
            let board = laid_out(&fixture, &listed).await;
            assert_eq!(
                drawn(&board, "S"),
                ["p", "root", "k1", "deep", "k2", "f", "g", "z"],
                "{said}"
            );
            remove(&fixture, "root").await;
            let listed = without(&listed, "root");
            let stays = ["p", "k1", "deep", "k2", "f", "g", "z"];
            let board = laid_out(&fixture, &listed).await;
            assert_eq!(drawn(&board, "S"), stays, "{said}");
            // Its record dropped as well.
            database
                .call(|store| Ok(store.clear_slug_state("root")?))
                .await
                .unwrap();
            let board = laid_out(&fixture, &listed).await;
            assert_eq!(drawn(&board, "S"), stays, "forgotten, {said}");
        }

        // A fresh row whose slug is created again: the row created after
        // it stays ahead of the fresh row's sibling, which a row that
        // simply followed their common row would not.
        let rows = [
            on("a", Some(1.0)),
            fresh("x", "a"),
            fresh("y", "a"),
            fresh("zz", "x"),
            on("z", Some(2.0)),
        ];
        let listed = fabricate(&fixture, &rows).await;
        let board = laid_out(&fixture, &listed).await;
        assert_eq!(drawn(&board, "S"), ["a", "x", "zz", "y", "z"]);
        remove(&fixture, "x").await;
        database
            .call(|store| Ok(store.clear_slug_state("x")?))
            .await
            .unwrap();
        let listed = without(&listed, "x");
        let board = laid_out(&fixture, &listed).await;
        assert_eq!(drawn(&board, "S"), ["a", "zz", "y", "z"]);

        // A remote row: its host stops listing it, and later its
        // placement is reaped.
        let far = "@remote/box/far";
        let rows = [
            on("a", Some(1.0)),
            Fabricated {
                status: Some(wt_core::WorkState::Ready),
                ..on(far, Some(2.0))
            },
            fresh("n", far),
            on("z", Some(3.0)),
        ];
        let listed = fabricate(&fixture, &rows).await;
        let board = laid_out(&fixture, &listed).await;
        let before = drawn(&board, "S");
        let listed = without(&listed, far);
        for reaped in [false, true] {
            if reaped {
                database
                    .call(|store| Ok(store.reap_remote_layouts("box", &Default::default())?))
                    .await
                    .unwrap();
            }
            let now = drawn(&laid_out(&fixture, &listed).await, "S");
            // The remote row was drawn first, by a status the
            // controller never stored. The row created after it is
            // drawn by the remote row's stored order alone: not where
            // it was, and not at the top either.
            assert_eq!(before, [far, "n", "a", "z"]);
            assert_eq!(now, ["a", "n", "z"], "reaped: {reaped}");
        }
        fixture.close().await.unwrap();
    }

    /// The same sections on every run.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % sides
        }

        fn chance(&mut self, percent: u64) -> bool {
            self.roll(100) < percent
        }

        fn status(&mut self) -> Option<wt_core::WorkState> {
            [
                None,
                Some(wt_core::WorkState::Ready),
                Some(wt_core::WorkState::Review),
                Some(wt_core::WorkState::Todo),
            ][self.roll(4) as usize]
        }
    }

    fn random_sections(dice: &mut Dice) -> Vec<Fabricated> {
        let count = 3 + dice.roll(7);
        let mut rows: Vec<Fabricated> = Vec::new();
        for index in 0..count {
            let section = [None, Some("S"), Some("S"), Some("T")][dice.roll(4) as usize];
            let key = if dice.chance(15) {
                format!("@remote/box/r{index}")
            } else {
                format!("r{index}")
            };
            let mut row = Fabricated {
                section,
                ..Fabricated::new(&key, "S")
            };
            match dice.roll(10) {
                0..=4 => row.order = Some(dice.roll(6) as f64),
                5..=6 => {}
                _ => {
                    let peers: Vec<&Fabricated> =
                        rows.iter().filter(|peer| peer.section == section).collect();
                    row.created_after = Some(if peers.is_empty() || dice.chance(25) {
                        None
                    } else {
                        Some(peers[dice.roll(peers.len() as u64) as usize].key.clone())
                    });
                }
            }
            row.status = dice.status();
            if !rows.is_empty() && dice.chance(25) {
                let parent = &rows[dice.roll(rows.len() as u64) as usize];
                row.stacked_on = (!parent.hidden).then(|| parent.branch().to_owned());
            }
            row.hidden = dice.chance(10);
            rows.push(row);
        }
        rows
    }

    /// Each row's section and stored order, local and remote.
    fn placements(
        state: &serde_json::Value,
    ) -> std::collections::BTreeMap<String, (Option<String>, Option<f64>)> {
        ["slugs", "remoteLayouts"]
            .into_iter()
            .filter_map(|collection| state[collection].as_object())
            .flatten()
            .map(|(key, layout)| {
                let section = layout["section"].as_str().map(str::to_owned);
                (key.clone(), (section, layout["order"].as_f64()))
            })
            .collect()
    }

    /// What no press may do, whatever the board it was resolved from and
    /// whatever this host's board says: file a row it does not name in
    /// another section, or change the stored order between two rows that
    /// are not of the status it moved within. A refused press writes
    /// nothing.
    fn assert_conserved(
        before: &serde_json::Value,
        after: &serde_json::Value,
        step: &wt_tui::ReorderStep,
        host: &wt_tui::Board,
        accepted: bool,
        said: &str,
    ) {
        if !accepted {
            assert_eq!(before, after, "a refused press wrote\n{said}");
            return;
        }
        let (unit, moved, listed): (&str, &[String], Vec<&String>) = match step {
            wt_tui::ReorderStep::Pass { unit, units, .. } => (unit, &[], units.iter().collect()),
            wt_tui::ReorderStep::Cross {
                unit,
                rows,
                units,
                to_units,
                ..
            } => (unit, rows, units.iter().chain(to_units).collect()),
            wt_tui::ReorderStep::Section { .. } => {
                assert_eq!(before["slugs"], after["slugs"], "{said}");
                return;
            }
        };
        let band = |key: &str| wt_tui::unit_rank(host, key);
        let pressed = |key: &String| {
            key == unit || moved.contains(key) || (listed.contains(&key) && band(key) == band(unit))
        };
        let (before, after) = (placements(before), placements(after));
        for (key, (section, _)) in before.iter().filter(|(key, _)| !moved.contains(*key)) {
            assert_eq!(
                Some(section),
                after.get(key).map(|now| &now.0),
                "{key}\n{said}"
            );
        }
        let others: Vec<(&String, &Option<String>, f64)> = before
            .iter()
            .filter(|(key, _)| !pressed(key))
            .filter_map(|(key, (section, order))| Some((key, section, (*order)?)))
            .collect();
        for (a, section_a, order_a) in &others {
            for (b, section_b, order_b) in &others {
                if section_a == section_b && order_a < order_b {
                    let now = |key: &String| after.get(key).and_then(|now| now.1);
                    assert!(
                        now(a).zip(now(b)).is_some_and(|(a, b)| a < b),
                        "{a} was stored before {b}, now {:?} and {:?}\n{said}",
                        now(a),
                        now(b)
                    );
                }
            }
        }
    }

    /// The row a section sorts and moves `key` with: the first row of its
    /// stack drawn in the same section.
    fn unit_of(board: &wt_tui::Board, key: &str) -> String {
        let section = board
            .sections
            .iter()
            .find(|section| section.rows.iter().any(|&row| board.rows[row].key == key));
        let drawn_here = |key: &str| {
            section
                .is_some_and(|section| section.rows.iter().any(|&row| board.rows[row].key == key))
        };
        let mut at = key.to_owned();
        for _ in 0..board.rows.len() {
            let above = board
                .rows
                .iter()
                .find(|row| row.key == at)
                .and_then(|row| row.stack_parent.clone())
                .filter(|above| drawn_here(above));
            match above {
                Some(above) => at = above,
                None => break,
            }
        }
        at
    }

    /// Removing a row never changes the order of the rows that remain.
    ///
    /// Where that cannot hold, the rows concerned are compared as one or
    /// left out, and the rest still exactly:
    /// - Removed from inside a stack, the row leaves a stack that the board
    ///   draws as a tree, children by branch: the rows that were stacked on
    ///   it are drawn among its siblings. The unit stays where it is. A row
    ///   stacked on the removed row and filed in the section of the row
    ///   under it joins that row's unit.
    /// - The board draws a stack under the status of its most urgent row.
    ///   Without the removed row that can be another status, and the rows
    ///   stacked on a removed first row are units of their own, each under
    ///   its own.
    /// - A remote row's status decided where the rows
    ///   created after it are drawn, and the controller never stored it.
    ///   They are drawn by its stored order alone, and never jump to the
    ///   top of their section. The same when the record is dropped of a
    ///   row created from the board that had a status: the board drew it by
    ///   that, and the rows created after it take the place its stored order
    ///   gives it (`status_forgotten`).
    fn assert_removal_conserved(
        before: &wt_tui::Board,
        after: &wt_tui::Board,
        gone: &str,
        status_forgotten: bool,
        said: &str,
    ) {
        let removed = before.rows.iter().find(|row| row.key == gone).unwrap();
        let unit = unit_of(before, gone);
        let in_unit = |key: &str| unit_of(before, key) == unit;
        let inside = unit != gone;
        let leads = !inside
            && before
                .rows
                .iter()
                .any(|row| row.key != gone && in_unit(&row.key));
        // Stacked, however deep, on the removed row, and now drawn with a
        // row that was not.
        let above_gone = |key: &str| {
            let mut at = key.to_owned();
            for _ in 0..before.rows.len() {
                match before
                    .rows
                    .iter()
                    .find(|row| row.key == at)
                    .and_then(|row| row.stack_parent.clone())
                {
                    Some(under) if under == gone => return true,
                    Some(under) => at = under,
                    None => break,
                }
            }
            false
        };
        let joined = |key: &str| {
            let with = unit_of(after, key);
            !inside && above_gone(key) && with != key && !above_gone(&with)
        };
        let at_creation = |key: &str| {
            before
                .rows
                .iter()
                .any(|row| row.key == key && row.creation_placement.is_some())
        };
        for section in FABRICATED_SECTIONS {
            let was: Vec<String> = drawn(before, section)
                .into_iter()
                .filter(|key| key != gone)
                .collect();
            let now = drawn(after, section);
            let compared = |keys: &[String]| -> Vec<String> {
                let mut compared: Vec<String> = Vec::new();
                for key in keys {
                    let token = if ((inside || leads) && in_unit(key)) || joined(key) {
                        continue;
                    } else if inside && in_unit(key) {
                        // One unit, wherever its rows are drawn in it.
                        unit.clone()
                    } else if (removed.host.is_some() || status_forgotten) && at_creation(key) {
                        continue;
                    } else {
                        key.clone()
                    };
                    if compared.last() != Some(&token) {
                        compared.push(token);
                    }
                }
                compared
            };
            assert_eq!(compared(&now), compared(&was), "in {section:?}\n{said}");
            // Whatever is left out above still does not jump to the top,
            // except a row of the removed row's unit that lost the status it
            // was drawn by: it is drawn at its creation position again, which
            // for a row created at the top is the top.
            let stays = |key: &String| {
                !at_creation(key) && !((inside || leads) && in_unit(key)) && !joined(key)
            };
            let reanchored = |key: &&String| (inside || leads) && in_unit(key) && at_creation(key);
            if was.first().is_some_and(stays) {
                let first = now.iter().find(|key| !reanchored(key));
                assert_eq!(first, was.first(), "in {section:?}\n{said}");
            }
        }
    }

    /// For sections of every kind the layout draws (ordered rows, rows never
    /// ordered, rows at their creation position, rows filed there and not
    /// drawn, stacks whole and split, local and remote rows, the Inbox and
    /// named sections, with and without statuses).
    ///
    /// Half the runs hold a key: a burst of presses, each resolved from the
    /// board the one before left on screen, against a host whose board is
    /// the one from before the first. Every press it accepts is stored so
    /// that the board draws exactly what the terminal showed.
    ///
    /// The other half change statuses between the person's look and the
    /// press, so this host's board is newer than the one the press was
    /// resolved from. The press may then go through or be refused.
    ///
    /// Either way no press files or reorders rows it has no business with.
    #[tokio::test]
    async fn every_accepted_press_redraws_the_board_as_it_was_shown() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let (mut passes, mut crossings, mut refused, mut drifted) = (0, 0, 0, 0);
        let mut removals = 0;
        let layout = |board: &wt_tui::Board| {
            FABRICATED_SECTIONS.map(|section| (section, drawn(board, section)))
        };
        for seed in 0..2000u64 {
            let mut dice = Dice(seed);
            let drift = seed % 4 >= 2;
            let ctx = fixture.ctx.clone();
            let mut rows = random_sections(&mut dice);
            let mut listed = fabricate(&fixture, &rows).await;
            let shown = laid_out(&fixture, &listed).await;
            let mut host = shown.clone();
            if drift {
                for _ in 0..=dice.roll(2) {
                    let changed = dice.roll(rows.len() as u64) as usize;
                    rows[changed].status = dice.status();
                }
                listed = fabricate(&fixture, &rows).await;
                host = laid_out(&fixture, &listed).await;
            }
            let mut seen = shown;
            for press in 0..if drift { 1 } else { 4 } {
                // A removal between presses, of any row the board lists: the
                // rows that remain keep the order they were drawn in. The
                // presses that follow are resolved from the board after it
                // and sent to a host that has not read since.
                if !drift && dice.chance(30) {
                    let board = laid_out(&fixture, &listed).await;
                    // A remote stack is its host's: the controller is not
                    // told how the host redrew it.
                    let candidates: Vec<&wt_tui::BoardRow> = board
                        .rows
                        .iter()
                        .filter(|row| {
                            row.host.is_none()
                                || !board.rows.iter().any(|other| {
                                    other.stack_parent.as_deref() == Some(&row.key)
                                        || row.stack_parent.as_deref() == Some(&other.key)
                                })
                        })
                        .collect();
                    if !candidates.is_empty() {
                        let gone = candidates[dice.roll(candidates.len() as u64) as usize];
                        let (gone, remote) = (gone.key.clone(), gone.host.is_some());
                        let before = stored(&fixture).await;
                        remove(&fixture, &gone).await;
                        listed.retain(|row| row.key != gone);
                        // Its record is dropped too: a local slug is created
                        // again, a remote row's placement is reaped.
                        let forgotten = dice.chance(50);
                        if forgotten {
                            let (gone, live) = (gone.clone(), listed.clone());
                            fixture
                                .ctx
                                .database
                                .call(move |store| {
                                    if remote {
                                        let live = live
                                            .iter()
                                            .filter(|row| row.host.is_some())
                                            .map(|row| row.slug.clone())
                                            .collect();
                                        store.reap_remote_layouts("box", &live)?;
                                    } else {
                                        store.clear_slug_state(&gone)?;
                                    }
                                    Ok(())
                                })
                                .await
                                .unwrap();
                        }
                        let after = laid_out(&fixture, &listed).await;
                        let said = format!(
                            "seed {seed} press {press}: removed {gone} (forgotten: {forgotten})\nstored {} {}\ndrawn {:?}\nredrawn {:?}",
                            before["slugs"],
                            before["remoteLayouts"],
                            layout(&board),
                            layout(&after),
                        );
                        let record = &before["slugs"][&gone];
                        let status_forgotten = forgotten
                            && !remote
                            && record["work"].is_object()
                            && record.get("creationAfter").is_some()
                            && !record["order"].is_number();
                        assert_removal_conserved(&board, &after, &gone, status_forgotten, &said);
                        removals += 1;
                        host = after.clone();
                        seen = after;
                    }
                }
                let drawn_now = layout(&seen);
                let candidates: Vec<(&str, &String)> = drawn_now
                    .iter()
                    .flat_map(|(section, keys)| keys.iter().map(|key| (*section, key)))
                    .collect();
                if candidates.is_empty() {
                    break;
                }
                let (section, key) = candidates[dice.roll(candidates.len() as u64) as usize];
                let down = dice.chance(50);
                // Nothing to do (an edge, a status that pins the row).
                let Ok(step) = wt_tui::plan_reorder(&seen, Some(key), section, down) else {
                    continue;
                };
                let before = stored(&fixture).await;
                let said = format!(
                    "seed {seed} press {press}: {key} {} in {section:?}{}\nstep {step:?}\nstored {} {}\ndrawn {drawn_now:?}",
                    if down { "down" } else { "up" },
                    if drift { ", statuses changed" } else { "" },
                    before["slugs"],
                    before["remoteLayouts"],
                );
                // Not compared: a split stack member that crosses into the
                // section of the row it is stacked on joins that unit, and
                // its status can move the whole unit to another status. Where among those is decided by a stored
                // order the board does not carry.
                let joins_its_stack = matches!(
                    &step,
                    wt_tui::ReorderStep::Cross { unit, to, .. }
                        if seen
                            .rows
                            .iter()
                            .find(|row| row.key == *unit)
                            .and_then(|row| row.stack_parent.as_ref())
                            .is_some_and(|parent| drawn(&seen, to).contains(parent))
                );
                let result = send_shown(&ctx, &mut seen, &host, key, section, down, &step).await;
                let after = stored(&fixture).await;
                assert_conserved(&before, &after, &step, &host, result.is_ok(), &said);
                match result {
                    // The board on screen is no longer what will be drawn.
                    Ok(_) if joins_its_stack => break,
                    Ok(_) if drift => drifted += 1,
                    Ok(_) => {
                        let redrawn = laid_out(&fixture, &listed).await;
                        assert_eq!(layout(&redrawn), layout(&seen), "{said}");
                        if matches!(step, wt_tui::ReorderStep::Pass { .. }) {
                            passes += 1;
                        } else {
                            crossings += 1;
                        }
                    }
                    Err(error) => {
                        assert!(
                            is_stale(&error) || error.is::<wt_app_core::host_errors::Notice>(),
                            "{error:#}\n{said}"
                        );
                        // Resolved from this host's own board, a press is
                        // never refused: nothing else wrote.
                        assert!(drift || press > 0, "{error:#}\n{said}");
                        refused += 1;
                        break;
                    }
                }
            }
        }
        // Enough of each went through for the comparisons to mean something.
        assert!(
            passes > 450
                && crossings > 250
                && drifted > 100
                && removals > 300
                && refused < passes / 10,
            "{passes} passes, {crossings} crossings, {drifted} after a status change, {removals} removals, {refused} refused"
        );
        fixture.close().await.unwrap();
    }

    /// Measurement, not a check. Run with
    /// `cargo test -p wt-host timing_of_a_press -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "timing measurement of one J or K press"]
    async fn timing_of_a_press_shown_and_stored() {
        use std::time::{Duration, Instant};
        use wt_runtime::Mutation;
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = fixture.ctx.clone();
        let inbox = wt_sources::board_layout::INBOX;
        let extra: Vec<String> = (0..40).map(|row| format!("r{row:02}")).collect();
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        let behind = board_with(&fixture, &extra).await;
        let mut seen = behind.clone();
        let (mut shown, mut written, mut reread) = (Vec::new(), Vec::new(), Vec::new());
        for press in 0..60 {
            let down = (press / 20) % 2 == 0;
            // What the keypress waits for now: resolving and showing it.
            let started = Instant::now();
            let step = wt_tui::plan_reorder(&seen, Some("one"), inbox, down).unwrap();
            let action = wt_tui::UiAction::Reorder {
                key: Some("one".into()),
                section: inbox.into(),
                down,
                step: step.clone(),
            };
            let wt_tui::Effect::Mutation(change) = action.effect(&seen) else {
                panic!("a reorder changes the board");
            };
            change.apply(&mut seen);
            shown.push(started.elapsed());
            let started = Instant::now();
            reorder(
                &ctx,
                Some("one".into()),
                inbox.into(),
                down,
                step,
                Some(&behind),
            )
            .await
            .unwrap();
            written.push(started.elapsed());
            // What it waited for before, at the least: the write, then the
            // stored state read again and the board laid out from it.
            let again = relaid(&fixture, &behind).await;
            reread.push(started.elapsed());
            assert_eq!(drawn(&again, inbox), drawn(&seen, inbox));
        }
        let report = |name: &str, samples: &mut Vec<Duration>| {
            samples.sort();
            println!(
                "{name}: p50 {:?}, p90 {:?}, max {:?}",
                samples[samples.len() / 2],
                samples[samples.len() * 9 / 10],
                samples[samples.len() - 1]
            );
        };
        report("shown at the keypress", &mut shown);
        report("stored by the host", &mut written);
        report("stored, read again and laid out", &mut reread);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn moving_files_the_stack_and_rename_preserves_unrelated_state() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        fixture
            .ctx
            .database
            .call(|store| {
                store.set_slug_base("two", Some(("feature/one", None)))?;
                store.set_slug_title("two", "Pinned", wt_store::TitleSource::User, None)?;
                Ok(())
            })
            .await
            .unwrap();
        let rows = fixture
            .ctx
            .repository
            .inventory(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let row = rows.iter().find(|row| row.target.slug() == "one").unwrap();
        let key = wt_core::worktree_target_key(&row.target);
        let facts = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let mut board = wt_sources::inventory::board(&fixture.ctx.config, &facts, &state);
        move_row(
            &fixture.ctx,
            key.clone(),
            Some("Release".into()),
            None,
            Some(&board),
        )
        .await
        .unwrap();
        rename(&fixture.ctx, "Release".into(), "Today".into())
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert_eq!(state["slugs"]["one"]["section"], "Today");
        assert_eq!(state["slugs"]["two"]["section"], "Today");
        assert_eq!(state["slugs"]["two"]["manualTitle"], "Pinned");
        board
            .rows
            .iter_mut()
            .find(|row| row.key == "one")
            .unwrap()
            .removal = Some(wt_tui::RemovalView::default());
        assert!(
            move_row(&fixture.ctx, key, None, None, Some(&board))
                .await
                .is_err()
        );
        assert!(
            rename(&fixture.ctx, "\0inbox".into(), "Renamed".into())
                .await
                .is_err()
        );
        fixture.close().await.unwrap();
    }
}
