//! What each user action does to the board before a fetch confirms it.
//! `effect` maps every `UiAction` to its change; each family module owns the
//! projection, confirmation and deadlines of its kinds.
mod effect;
mod github;
mod layout;
mod lifecycle;
mod row;
#[cfg(test)]
mod tests;

use wt_core::Domain;
use wt_runtime::{Deadlines, Mutation, Target};

use crate::{Board, BoardRow, BoardSection, UiReply, board::INBOX_SECTION};

pub use effect::Effect;
pub use github::GithubChange;
pub use layout::PressReply;
pub use layout::{
    Burst, LayoutChange, ReorderStep, STATUS_SORT_PINS, StackMeeting, plan_reorder,
    reorder_refusal, stack_meeting, unit_at_creation_position, unit_rank,
};
pub use lifecycle::LifecycleChange;
pub use row::RowChange;

/// The palette entry the controller offers for merge-when-ready. The model
/// resolves it into an explicit enable/disable before sending.
pub const AUTO_MERGE_ACTION_ID: &str = "__auto_merge__";
/// Domains a pending change may wait on. Each must be published by a leaf
/// source on every host (wt-sources' registry test checks that), otherwise a
/// change could only end at its deadline. An empty list settles as soon as
/// the host accepts.
pub const SETTLING_DOMAINS: &[Domain] = &[
    Domain::Git,
    Domain::Metadata,
    Domain::Github,
    Domain::Sessions,
    Domain::Actions,
];

#[derive(Clone, Debug, PartialEq)]
pub struct UiMutation {
    pub target: Target,
    pub kind: MutationKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MutationKind {
    Github(GithubChange),
    Layout(LayoutChange),
    Row(RowChange),
    Lifecycle(LifecycleChange),
    /// A write with no field-level projection, such as starting a session or
    /// an action run. It still shows as pending until the host answers and a
    /// fetch of its domains follows.
    Unprojected {
        label: &'static str,
        domains: &'static [Domain],
    },
}

impl From<GithubChange> for MutationKind {
    fn from(change: GithubChange) -> Self {
        Self::Github(change)
    }
}

impl From<LayoutChange> for MutationKind {
    fn from(change: LayoutChange) -> Self {
        Self::Layout(change)
    }
}

impl From<RowChange> for MutationKind {
    fn from(change: RowChange) -> Self {
        Self::Row(change)
    }
}

impl From<LifecycleChange> for MutationKind {
    fn from(change: LifecycleChange) -> Self {
        Self::Lifecycle(change)
    }
}

/// What one family of changes does to the board. `apply` and `observed`
/// receive the change's target: its host and, for a row change, the row key.
trait Family {
    /// The field the change writes; with the target it identifies the change.
    fn field(&self) -> String;
    fn label(&self) -> String;
    /// The domains whose fetch can confirm the change.
    fn domains(&self) -> &'static [Domain];
    /// Show the change on `board`.
    fn apply(&self, target: &Target, board: &mut Board);
    /// Whether confirmed data already shows the change.
    fn observed(&self, target: &Target, board: &Board) -> bool;
    /// Deadlines that differ from the defaults.
    fn deadlines(&self) -> Option<Deadlines> {
        None
    }
    /// Whether the field alone identifies the change, whichever row it
    /// marks: a claim that a later one with the same field replaces.
    fn pairwise(&self) -> bool {
        false
    }
    /// The rows the change writes besides its target; their reads confirm
    /// it too.
    fn rows(&self) -> Vec<String> {
        Vec::new()
    }
}

impl MutationKind {
    fn family(&self) -> Option<&dyn Family> {
        match self {
            Self::Github(change) => Some(change),
            Self::Layout(change) => Some(change),
            Self::Row(change) => Some(change),
            Self::Lifecycle(change) => Some(change),
            Self::Unprojected { .. } => None,
        }
    }
}

/// Begin `mutation` as request `id`. A move of a burst (J, K, or the
/// section picker) takes over the pending claim of its burst.
pub fn begin(
    pending: &mut wt_runtime::Pending<Board, UiMutation>,
    id: u64,
    mut mutation: UiMutation,
    now: tokio::time::Instant,
) {
    let burst = pending
        .mutations()
        .find(|earlier| earlier.key() == mutation.key());
    mutation.absorb_presses(id, burst);
    pending.begin(id, mutation, now);
}

/// Stop showing request `id`, whose write failed or changed nothing. When
/// it is the last move of a burst, the move before it becomes the claim
/// again, in the state the host's answer to it left it.
pub fn withdraw(
    pending: &mut wt_runtime::Pending<Board, UiMutation>,
    id: u64,
    now: tokio::time::Instant,
) {
    let Some(UiMutation {
        kind: MutationKind::Layout(mut change),
        ..
    }) = pending.remove(id)
    else {
        return;
    };
    let Some(mut earlier) = change
        .burst_mut()
        .map(|burst| std::mem::take(&mut burst.earlier))
    else {
        return;
    };
    let Some(layout::Press { target, mut change }) = earlier.pop() else {
        return;
    };
    let Some(burst) = change.burst_mut() else {
        return;
    };
    burst.earlier = earlier;
    let (op, reply) = (burst.press, burst.reply);
    let mut claim = UiMutation {
        target,
        kind: MutationKind::Layout(change),
    };
    claim.whole_layout_for_section_passes();
    pending.begin(op, claim, now);
    match reply {
        layout::PressReply::InFlight => {}
        layout::PressReply::Accepted(at) => {
            pending.accept(op, at, now);
        }
        layout::PressReply::Uncertain => {
            pending.uncertain(op, now);
        }
    }
}

impl UiMutation {
    /// Name a move of a burst by the request `id` that sends it, and carry
    /// the moves of `burst`, the pending claim it replaces, in front of it.
    fn absorb_presses(&mut self, id: u64, burst: Option<&UiMutation>) {
        let MutationKind::Layout(change) = &mut self.kind else {
            return;
        };
        let Some(own) = change.burst_mut() else {
            return;
        };
        own.press = id;
        let Some((target, MutationKind::Layout(before))) =
            burst.map(|burst| (&burst.target, &burst.kind))
        else {
            return;
        };
        let mut before = before.clone();
        let Some(theirs) = before.burst_mut() else {
            return;
        };
        let mut earlier = std::mem::take(&mut theirs.earlier);
        earlier.push(layout::Press {
            target: target.clone(),
            change: before,
        });
        own.earlier = earlier;
        self.whole_layout_for_section_passes();
    }

    /// A section press is confirmed by a read of the whole layout, so a
    /// burst holding one is too.
    fn whole_layout_for_section_passes(&mut self) {
        let MutationKind::Layout(change) = &self.kind else {
            return;
        };
        let section_pass =
            |change: &LayoutChange| matches!(change, LayoutChange::SectionPass { .. });
        if section_pass(change)
            || change
                .earlier()
                .iter()
                .any(|press| section_pass(&press.change))
        {
            self.target.key = None;
        }
    }

    /// Record the host's answer to this claim's own move, which a later move
    /// of its burst may carry.
    pub fn record_reply(&mut self, reply: layout::PressReply) {
        if let MutationKind::Layout(change) = &mut self.kind
            && let Some(burst) = change.burst_mut()
        {
            burst.reply = reply;
        }
    }

    /// The earlier move `id` this claim carries.
    pub fn carried_press(&mut self, id: u64) -> Option<&mut layout::Press> {
        let MutationKind::Layout(change) = &mut self.kind else {
            return None;
        };
        change
            .burst_mut()?
            .earlier
            .iter_mut()
            .find(|press| press.change.burst().is_some_and(|burst| burst.press == id))
    }

    /// Stop showing the earlier move `id` of this claim's burst.
    pub fn drop_press(&mut self, id: u64) {
        if let MutationKind::Layout(change) = &mut self.kind
            && let Some(burst) = change.burst_mut()
        {
            burst
                .earlier
                .retain(|press| press.change.burst().is_none_or(|burst| burst.press != id));
        }
    }

    /// Whether this claim carries the earlier move `id`.
    pub fn carries_press(&self, id: u64) -> bool {
        let MutationKind::Layout(change) = &self.kind else {
            return false;
        };
        change
            .earlier()
            .iter()
            .any(|press| press.change.burst().is_some_and(|burst| burst.press == id))
    }

    /// Give each creation its own operation identity, separate from inventory.
    pub fn assign_creation(&mut self, id: u64) -> bool {
        let MutationKind::Lifecycle(LifecycleChange::Create { request_id, .. }) = &mut self.kind
        else {
            return false;
        };
        *request_id = id;
        self.target.key = Some(format!("\0creating:{id}"));
        true
    }

    /// Record what the host's accepting reply decided: the key of a created
    /// row, or the harness a cycle switched to.
    pub fn on_accepted(&mut self, reply: &UiReply) {
        match &mut self.kind {
            MutationKind::Lifecycle(LifecycleChange::Create {
                resolved,
                placement,
                ..
            }) => {
                if reply.creation_reused {
                    *placement = None;
                }
                *resolved = reply.select_when_visible.clone();
                self.target.key = resolved.clone().or_else(|| self.target.key.clone());
            }
            MutationKind::Row(RowChange::Primary { harness }) => {
                *harness = reply.primary_harness.clone();
            }
            _ => {}
        }
    }
}

impl Mutation<Board> for UiMutation {
    fn key(&self) -> String {
        let target = format!(
            "{}/{}",
            self.target.host.as_deref().unwrap_or(""),
            self.target.key.as_deref().unwrap_or("")
        );
        let field = match &self.kind {
            MutationKind::Unprojected { label, .. } => format!("unprojected:{label}"),
            kind => kind.family().map(Family::field).unwrap_or_default(),
        };
        if self.kind.family().is_some_and(Family::pairwise) {
            return format!("#{field}");
        }
        format!("{target}#{field}")
    }

    fn target(&self) -> Target {
        self.target.clone()
    }

    fn label(&self) -> String {
        match &self.kind {
            MutationKind::Unprojected { label, .. } => (*label).into(),
            kind => kind.family().map(Family::label).unwrap_or_default(),
        }
    }

    fn domains(&self) -> &'static [Domain] {
        match &self.kind {
            MutationKind::Unprojected { domains, .. } => domains,
            kind => kind.family().map_or(&[], Family::domains),
        }
    }

    fn confirming(&self) -> Vec<Target> {
        match &self.kind {
            // One entry can remove several rows; each is confirmed by a read
            // of that row, or by a listing that no longer has it.
            MutationKind::Lifecycle(LifecycleChange::Remove { keys }) if !keys.is_empty() => keys
                .iter()
                .map(|key| Target::row(self.target.host.clone(), key.clone()))
                .collect(),
            kind => {
                let mut confirming = vec![self.target.clone()];
                // A change to the whole board already waits for every row.
                if self.target.key.is_some() {
                    for key in kind.family().map(Family::rows).unwrap_or_default() {
                        let row = Target::row(self.target.host.clone(), key);
                        if !confirming.contains(&row) {
                            confirming.push(row);
                        }
                    }
                }
                confirming
            }
        }
    }

    fn apply(&self, board: &mut Board) {
        if let Some(family) = self.kind.family() {
            family.apply(&self.target, board);
        }
    }

    fn deadlines(&self) -> Option<Deadlines> {
        self.kind.family().and_then(Family::deadlines)
    }

    fn observed(&self, board: &Board) -> bool {
        self.kind
            .family()
            .is_none_or(|family| family.observed(&self.target, board))
    }
}

fn row<'a>(board: &'a Board, key: &str) -> Option<&'a BoardRow> {
    board.rows.iter().find(|row| row.key == key)
}

fn row_mut<'a>(board: &'a mut Board, key: &str) -> Option<&'a mut BoardRow> {
    board.rows.iter_mut().find(|row| row.key == key)
}

/// The targeted row as `board` shows it.
fn target_row<'a>(board: &'a Board, target: &Target) -> Option<&'a BoardRow> {
    target.key.as_deref().and_then(|key| row(board, key))
}

/// The targeted row, for an edit.
fn target_row_mut<'a>(board: &'a mut Board, target: &Target) -> Option<&'a mut BoardRow> {
    row_mut(board, target.key.as_deref().unwrap_or_default())
}

/// Position of the targeted row.
fn target_index(board: &Board, target: &Target) -> Option<usize> {
    let key = target.key.as_deref().unwrap_or_default();
    board.rows.iter().position(|row| row.key == key)
}

/// The section drawn as `key`, added where the next read will draw it
/// when it is not on the board: a remembered section at its stored place,
/// a new one after the stored ones, and either before the Landed block.
fn section_index(board: &mut Board, key: &str, title: &str) -> usize {
    if let Some(index) = board.sections.iter().position(|section| section.key == key) {
        return index;
    }
    let rank = |name: &str| board.section_order.iter().position(|stored| stored == name);
    let own = rank(key).unwrap_or(board.section_order.len());
    let at = board
        .sections
        .iter()
        .position(|section| {
            section.owed_block()
                || (!section.key.starts_with('\0') && rank(&section.key).is_some_and(|at| at > own))
        })
        .unwrap_or(board.sections.len());
    board.sections.insert(
        at,
        BoardSection {
            key: key.into(),
            title: title.into(),
            ..Default::default()
        },
    );
    at
}

fn find_section(board: &Board, name: &str) -> Option<usize> {
    board
        .sections
        .iter()
        .position(|s| s.key.eq_ignore_ascii_case(name) || s.title.eq_ignore_ascii_case(name))
}

fn row_section(board: &Board, index: usize) -> Option<usize> {
    board
        .sections
        .iter()
        .position(|section| section.rows.contains(&index))
}

/// Move a row between sections in the presentation only. A row set aside
/// for later moves inside the later view, which lists no empty section.
fn place(board: &mut Board, index: usize, key: &str, title: &str) {
    for section in board.sections.iter_mut().chain(&mut board.later) {
        section.rows.retain(|row| *row != index);
    }
    if board.rows.get(index).is_some_and(|row| row.later.is_some()) {
        let key = format!("{}{key}", crate::LATER_PREFIX);
        match board.later.iter_mut().find(|section| section.key == key) {
            Some(section) => section.rows.push(index),
            None => board.later.push(BoardSection {
                key,
                title: title.into(),
                rows: vec![index],
                ..Default::default()
            }),
        }
    } else {
        let target = section_index(board, key, title);
        board.sections[target].rows.push(index);
    }
    board.later.retain(BoardSection::drawn);
}

const INBOX_TITLE: &str = "Inbox";
