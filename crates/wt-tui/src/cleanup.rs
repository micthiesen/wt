//! Cleanup review from the prepared board. Opening this menu does no I/O.
use std::collections::BTreeSet;

use ratatui::style::Color;

use wt_core::cleanup_review::phrase;
use wt_core::session_state::KeptReason;

use crate::{
    Board, BoardRow, BusyView, CleanupTarget, ConfirmAction, OtherPrView, OwedView, UiModal, theme,
};

/// Title of the overlay shown when nothing can be cleaned.
pub(crate) const LOG_TITLE: &str = "Clean worktrees";
const NOT_LANDED: &str = wt_core::cleanup_review::NOT_LANDED;
const HOST_UNAVAILABLE: &str = "host is unavailable";
const CHECKOUT_UNAVAILABLE: &str = "checkout is unavailable";
const OPERATION_IN_PROGRESS: &str = "operation in progress";
const GIT_UNAVAILABLE: &str = "Git state is unavailable";
const CHANGES_LOADING: &str = "checkout changes are still loading";
const WORK_IN_PROGRESS: &str = "work is still in progress";
const WAITING_ON_YOU: &str = "work is waiting on you";
const AGENT_UNKNOWN: &str = "its agent state is unknown";
const REBASING: &str = "rebase or merge is in progress";
const UNCOMMITTED: &str = "uncommitted changes";
/// What nothing to remove reads as.
const NOTHING_READY: &str = "Nothing is ready to clean.";
/// Said once, at the foot of the review.
pub(crate) const RECHECKED: &str =
    "From background results. Each removal checks current state again.";
/// A kept group longer than this shows its first rows and a count until
/// `V` shows everything.
const GROUP_SHOWN: usize = 6;

/// What the open cleanup menu decided for a row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CleanupMark {
    /// Confirming removes it.
    Remove,
    /// Its work landed, but something still holds the checkout.
    Held,
    /// wt cannot tell yet.
    Unknown,
    /// Its work has not landed.
    Unlanded,
}

impl CleanupMark {
    pub(crate) fn from_reason(reason: &str) -> Self {
        match reason {
            NOT_LANDED => Self::Unlanded,
            HOST_UNAVAILABLE
            | CHECKOUT_UNAVAILABLE
            | OPERATION_IN_PROGRESS
            | GIT_UNAVAILABLE
            | CHANGES_LOADING
            | AGENT_UNKNOWN => Self::Unknown,
            _ => Self::Held,
        }
    }

    /// The color of a kept row's title and of its reason in the menu.
    pub(crate) fn color(self) -> Color {
        match self {
            Self::Remove => theme::OK,
            Self::Held => theme::WARN,
            Self::Unknown => theme::INFO,
            Self::Unlanded => theme::FG_DIM,
        }
    }
}

/// The open cleanup menu's decisions, for painting the list behind it.
pub(crate) struct CleanupPreview<'a> {
    targets: BTreeSet<&'a str>,
}

impl<'a> CleanupPreview<'a> {
    pub(crate) fn new(targets: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            targets: targets.into_iter().collect(),
        }
    }

    /// The displayed targets are what confirming acts on, so they decide
    /// `Remove` even after a refresh. A row that became cleanable since the
    /// menu opened is not one of them, and reads as unknown until reopened.
    /// A row the menu leaves out (see [`surprising`]) wears no mark.
    pub(crate) fn mark(&self, board: &Board, row: &BoardRow) -> Option<CleanupMark> {
        if row.key.starts_with('\0') {
            return None;
        }
        if self.targets.contains(row.key.as_str()) {
            return Some(CleanupMark::Remove);
        }
        match hold_reason(board, row) {
            None => Some(CleanupMark::Unknown),
            Some(reason) if surprising(row, &reason) => Some(CleanupMark::from_reason(&reason)),
            Some(_) => None,
        }
    }
}

/// What a kept row is kept for, by its most blocking reason. The review
/// lists kept rows in this order, under these headings.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum KeptGroup {
    /// Its work asks for a person (needs-human), as the Landed block's
    /// `human` count says.
    WaitingOnYou,
    /// It still owes a check or a step.
    Owed,
    /// Its checkout has work Git would lose.
    Changes,
    /// Another branch it was on carries a pull request nobody else sees.
    OtherPr,
    /// Dropped, or its pull request closed: it never lands, so only a
    /// person removes it.
    NeverLands,
    /// Its work may have landed, but nothing proves it.
    Unproven,
    /// Something is under way (an operation, an agent, a read): it clears
    /// on its own, so waiting is the remedy.
    InProgress,
    /// wt cannot read its host, checkout or Git state: something needs
    /// fixing before it can be decided.
    Unreadable,
}

impl KeptGroup {
    /// The group's heading with its count: `Still owed · 6`, and the
    /// advice after the count where there is one.
    pub(crate) fn heading(self, count: usize) -> String {
        let title = match self {
            Self::WaitingOnYou => "Waiting on you",
            Self::Owed => "Still owed",
            Self::Changes => "Local changes",
            Self::OtherPr => "Another branch has a PR",
            Self::NeverLands => "Never landed",
            Self::Unproven => "Landing not proven",
            Self::InProgress => "In progress",
            Self::Unreadable => "Cannot be read",
        };
        match self {
            Self::NeverLands => format!("{title} · {count} · remove with d"),
            _ => format!("{title} · {count}"),
        }
    }

    /// How the summary line counts the group.
    fn counted(self, count: usize) -> String {
        match self {
            Self::WaitingOnYou => format!("{count} waiting on you"),
            Self::Owed => format!("{count} still owed"),
            Self::Changes => format!("{count} with changes"),
            Self::OtherPr => format!("{count} with another PR"),
            Self::NeverLands => format!("{count} never landed"),
            Self::Unproven => format!("{count} unproven"),
            Self::InProgress => format!("{count} in progress"),
            Self::Unreadable => format!("{count} unreadable"),
        }
    }
}

/// One row as the review shows it: a single line, with `details` beneath
/// it only when `V` asks for everything.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReviewRow {
    /// What the board calls the row.
    pub(crate) title: String,
    /// The worktree's number, drawn in the list's number column.
    pub(crate) number: Option<wt_core::WorktreeId>,
    /// The host's label, for a row on another host.
    pub(crate) host: Option<String>,
    pub(crate) mark: CleanupMark,
    /// For a kept row, why, most blocking first (`staging check due`); for a
    /// row to remove, why that is safe (`PR #12 merged`).
    pub(crate) phrases: Vec<String>,
    /// Every reason in full, as removal itself words them.
    pub(crate) details: Vec<String>,
}

/// The cleanup menu's content, built once from the board when it opens.
/// It never changes while open, so it says what confirming does.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct CleanupReview {
    /// The keys confirming removes, in the order the confirmation names them.
    pub(crate) targets: Vec<String>,
    /// Hosts the board could not read: label and error.
    pub(crate) hosts: Vec<(String, String)>,
    pub(crate) remove: Vec<ReviewRow>,
    pub(crate) kept: Vec<(KeptGroup, Vec<ReviewRow>)>,
    /// `V`: every kept row, each with its reasons in full.
    pub(crate) expanded: bool,
}

/// One logical line of the review, in the order it is drawn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReviewEntry<'a> {
    Summary,
    Host {
        label: &'a str,
        error: &'a str,
    },
    Blank,
    RemoveHeading,
    KeptHeading(KeptGroup, usize),
    Row(&'a ReviewRow),
    /// Rows of a long group the collapsed review leaves out.
    More(usize),
    Footnote,
}

impl CleanupReview {
    /// `6 to remove · 14 kept`: the summary without each group's count,
    /// for when the full one does not fit on a line. The headings carry the
    /// breakdown.
    pub(crate) fn short_summary(&self) -> String {
        let kept: usize = self.kept.iter().map(|(_, rows)| rows.len()).sum();
        match (self.remove.len(), kept) {
            (0, 0) => NOTHING_READY.into(),
            (0, kept) => format!("{} · {kept} kept", NOTHING_READY.trim_end_matches('.')),
            (remove, 0) => format!("{remove} to remove"),
            (remove, kept) => format!("{remove} to remove · {kept} kept"),
        }
    }

    /// `6 to remove · 14 kept: 5 still owed, 4 with changes`.
    pub(crate) fn summary(&self) -> String {
        let kept: usize = self.kept.iter().map(|(_, rows)| rows.len()).sum();
        let head = if self.remove.is_empty() {
            NOTHING_READY.trim_end_matches('.').to_owned()
        } else {
            format!("{} to remove", self.remove.len())
        };
        if kept == 0 {
            return if self.remove.is_empty() {
                NOTHING_READY.into()
            } else {
                head
            };
        }
        let groups = self
            .kept
            .iter()
            .map(|(group, rows)| group.counted(rows.len()))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{head} · {kept} kept: {groups}")
    }

    /// Whether this review is the one an open cleanup menu draws: the
    /// confirmation removing exactly its targets, or (`None`) the overlay
    /// saying nothing is ready.
    pub(crate) fn belongs_to(&self, targets: Option<&[CleanupTarget]>) -> bool {
        match targets {
            Some(targets) => {
                targets.len() == self.targets.len()
                    && targets
                        .iter()
                        .zip(&self.targets)
                        .all(|(target, key)| target.key == *key)
            }
            None => self.targets.is_empty(),
        }
    }

    /// Whether `V` would show more than the collapsed review does.
    pub(crate) fn expandable(&self) -> bool {
        !self.kept.is_empty()
    }

    /// What is drawn, line by line. Collapsed, a group longer than
    /// [`GROUP_SHOWN`] shows its first rows and counts the rest. Rows to
    /// remove are never collapsed: the confirmation shows all it does.
    pub(crate) fn entries(&self) -> Vec<ReviewEntry<'_>> {
        self.entries_as(self.expanded)
    }

    fn entries_as(&self, expanded: bool) -> Vec<ReviewEntry<'_>> {
        let mut entries = vec![ReviewEntry::Summary];
        entries.extend(
            self.hosts
                .iter()
                .map(|(label, error)| ReviewEntry::Host { label, error }),
        );
        if self.remove.is_empty() && self.kept.is_empty() {
            return entries;
        }
        if !self.remove.is_empty() {
            entries.push(ReviewEntry::Blank);
            entries.push(ReviewEntry::RemoveHeading);
            entries.extend(self.remove.iter().map(ReviewEntry::Row));
        }
        for (group, rows) in &self.kept {
            entries.push(ReviewEntry::Blank);
            entries.push(ReviewEntry::KeptHeading(*group, rows.len()));
            let shown = if expanded || rows.len() <= GROUP_SHOWN {
                rows.len()
            } else {
                GROUP_SHOWN - 1
            };
            entries.extend(rows[..shown].iter().map(ReviewEntry::Row));
            if shown < rows.len() {
                entries.push(ReviewEntry::More(rows.len() - shown));
            }
        }
        entries.push(ReviewEntry::Blank);
        entries.push(ReviewEntry::Footnote);
        entries
    }

    /// The review as plain text, one line per entry of the expanded review:
    /// the most lines the overlay can scroll through.
    pub(crate) fn lines(&self) -> Vec<String> {
        self.entries_as(true)
            .into_iter()
            .map(|entry| match entry {
                ReviewEntry::Summary => self.summary(),
                ReviewEntry::Host { label, error } => format!("{label} unavailable: {error}"),
                ReviewEntry::Blank => String::new(),
                ReviewEntry::RemoveHeading => format!("Remove · {}", self.remove.len()),
                ReviewEntry::KeptHeading(group, count) => group.heading(count),
                ReviewEntry::Row(row) => {
                    let host = row
                        .host
                        .as_ref()
                        .map_or_else(String::new, |host| format!(" · {host}"));
                    format!("  {}{host}: {}", row.title, row.phrases.join(", "))
                }
                ReviewEntry::More(count) => format!("  +{count} more"),
                ReviewEntry::Footnote => RECHECKED.into(),
            })
            .collect()
    }
}

/// What keeps `row` out of `c`'s sweep, in the review's words, or `None`
/// when the sweep would remove it now. The Landed block's pane asks here,
/// so it and the review agree.
pub(crate) fn kept_phrase(board: &Board, row: &BoardRow) -> Option<String> {
    holds(board, row, true)
        .first()
        .map(|hold| hold.phrase(board))
}

/// The menu `c` opens.
#[cfg(test)]
pub(crate) fn menu(board: &Board) -> UiModal {
    open(board).0
}

/// The menu `c` opens and the review it draws. The confirmation's
/// action is the witness; the review only presents it.
pub(crate) fn open(board: &Board) -> (UiModal, CleanupReview) {
    let mut review = CleanupReview::default();
    let mut targets = Vec::new();
    for (host, error) in &board.host_errors {
        review
            .hosts
            .push((host_label(board, host).to_owned(), error.clone()));
    }
    let mut kept: Vec<(KeptGroup, bool, ReviewRow)> = Vec::new();
    // Whether a target ended with nothing to land, which the title cannot
    // call landed.
    let mut ended = false;
    for row in &board.rows {
        // Temporary creation rows have no checkout to review.
        if row.key.starts_with('\0') {
            continue;
        }
        let host = row
            .host
            .as_ref()
            .map(|host| host_label(board, host).to_owned());
        let title = if !row.title.trim().is_empty() {
            row.title.clone()
        } else if row.slug.is_empty() {
            row.key.clone()
        } else {
            row.slug.clone()
        };
        let holds = holds(board, row, true);
        if let Some(reason) = reason(&holds, row) {
            if !surprising(row, &reason) {
                continue;
            }
            let mut words: Vec<(String, String)> = holds
                .iter()
                .map(|hold| (hold.phrase(board), hold.detail()))
                .collect();
            words.extend(extras(row));
            let phrases = words.iter().map(|(phrase, _)| phrase.clone()).collect();
            // A detail that says no more than its phrase is left out of V.
            let details = words
                .into_iter()
                .filter(|(phrase, detail)| phrase != detail)
                .map(|(_, detail)| detail)
                .collect();
            let due = row
                .owes
                .iter()
                .any(|item| item.holds_cleanup() && item.due());
            kept.push((
                holds[0].group(),
                !due,
                ReviewRow {
                    title,
                    number: row.number,
                    host,
                    mark: CleanupMark::from_reason(&reason),
                    phrases,
                    details,
                },
            ));
        } else {
            review.remove.push(ReviewRow {
                title,
                number: row.number,
                host,
                mark: CleanupMark::Remove,
                phrases: vec![safe_phrase(row)],
                details: Vec::new(),
            });
            ended |= row.git.landed_on.is_none() && row.nothing_to_land;
            targets.push(CleanupTarget {
                key: row.key.clone(),
                path: row.path.clone(),
                branch: row.branch.clone(),
                head: row.git.head_sha.clone().expect("candidate HEAD is known"),
            });
        }
    }
    // Groups in their order, what is due first inside one, else the board's.
    kept.sort_by_key(|(group, waits, _)| (*group, *waits));
    for (group, _, row) in kept {
        match review.kept.last_mut() {
            Some((last, rows)) if *last == group => rows.push(row),
            _ => review.kept.push((group, vec![row])),
        }
    }
    review.targets = targets.iter().map(|target| target.key.clone()).collect();
    let lines = review.lines();
    let modal = if targets.is_empty() {
        UiModal::Log {
            title: LOG_TITLE.into(),
            lines,
            close_key: Some('c'),
            refresh: None,
        }
    } else {
        UiModal::Confirm {
            title: format!(
                "Clean {} {} worktree{}?",
                targets.len(),
                if ended { "finished" } else { "landed" },
                if targets.len() == 1 { "" } else { "s" }
            ),
            lines,
            action: ConfirmAction::CleanupTargets { targets },
            cancel_key: Some('c'),
        }
    };
    (modal, review)
}

fn host_label<'a>(board: &'a Board, host: &'a str) -> &'a str {
    board
        .hosts
        .iter()
        .find(|choice| choice.id.as_deref() == Some(host))
        .map_or(host, |choice| choice.label.as_str())
}

/// One thing that keeps a checkout, in the order removal weighs them: the
/// first is the reason the row is kept.
#[derive(Clone, Debug)]
enum Hold<'a> {
    HostUnavailable,
    CheckoutUnavailable,
    Busy(&'a BusyView),
    GitUnavailable,
    /// Its own work is not proven landed: `reason` in full, and whether it
    /// will never land.
    Unlanded {
        reason: String,
        phrase: String,
        never: bool,
    },
    WorkInProgress {
        needs_human: bool,
    },
    /// An agent session is not closed or idle, or a terminal is attached
    /// to one, or the sessions are not read (`agent_hold`).
    AgentActive(KeptReason),
    Owes(&'a OwedView),
    Rebasing {
        rebasing: bool,
        conflicts: usize,
    },
    ChangesLoading,
    Changes {
        tracked: u32,
        untracked: u32,
    },
    /// Another branch the checkout was on carries an open pull request, or
    /// GitHub has not answered for it: removal refuses it until that branch
    /// has its own worktree.
    OtherPr(&'a OtherPrView),
}

impl Hold<'_> {
    fn group(&self) -> KeptGroup {
        match self {
            Self::Owes(_) => KeptGroup::Owed,
            Self::Rebasing { .. } | Self::Changes { .. } => KeptGroup::Changes,
            Self::OtherPr(_) => KeptGroup::OtherPr,
            Self::Unlanded { never: true, .. } => KeptGroup::NeverLands,
            Self::Unlanded { never: false, .. } => KeptGroup::Unproven,
            Self::WorkInProgress { needs_human: true } => KeptGroup::WaitingOnYou,
            Self::Busy(_)
            | Self::WorkInProgress { needs_human: false }
            | Self::AgentActive(_)
            | Self::ChangesLoading => KeptGroup::InProgress,
            Self::HostUnavailable | Self::CheckoutUnavailable | Self::GitUnavailable => {
                KeptGroup::Unreadable
            }
        }
    }

    /// The few words the review's one line gives it.
    fn phrase(&self, board: &Board) -> String {
        match self {
            Self::HostUnavailable => "host unavailable".into(),
            Self::CheckoutUnavailable => "checkout missing".into(),
            Self::Busy(busy) if busy.label.trim().is_empty() => "busy".into(),
            Self::Busy(busy) => busy.label.clone(),
            Self::GitUnavailable => "Git state unknown".into(),
            Self::Unlanded { phrase, .. } => phrase.clone(),
            Self::WorkInProgress { needs_human: true } => "waiting on you".into(),
            Self::WorkInProgress { needs_human: false } => "agent working".into(),
            Self::AgentActive(KeptReason::Attached) => "terminal attached".into(),
            Self::AgentActive(KeptReason::Unknown | KeptReason::PendingUnknown(_)) => {
                "agent state unknown".into()
            }
            Self::AgentActive(kept) => format!("agent {}", kept.text()),
            Self::Owes(item) => owed_phrase(item, board),
            Self::OtherPr(other) => phrase::other_pr(
                &other.branch,
                other.number,
                other.draft,
                other.state == wt_core::OtherPrState::Open,
            ),
            Self::Rebasing { rebasing: true, .. } => "rebase in progress".into(),
            Self::Rebasing { conflicts, .. } => phrase::plural(*conflicts, "conflicted file"),
            Self::ChangesLoading => "changes loading".into(),
            Self::Changes { tracked, untracked } => phrase::changes(*tracked, *untracked),
        }
    }

    /// The reason in full, as the remove menu and removal word it.
    fn detail(&self) -> String {
        match self {
            Self::HostUnavailable => HOST_UNAVAILABLE.into(),
            Self::CheckoutUnavailable => CHECKOUT_UNAVAILABLE.into(),
            Self::Busy(_) => OPERATION_IN_PROGRESS.into(),
            Self::GitUnavailable => GIT_UNAVAILABLE.into(),
            Self::Unlanded { reason, .. } => reason.clone(),
            Self::WorkInProgress { needs_human: true } => WAITING_ON_YOU.into(),
            Self::WorkInProgress { needs_human: false } => WORK_IN_PROGRESS.into(),
            Self::AgentActive(KeptReason::Attached) => {
                "a terminal is attached to its agent session".into()
            }
            Self::AgentActive(KeptReason::Unknown) => AGENT_UNKNOWN.into(),
            Self::AgentActive(kept) => format!("its agent is not idle ({})", kept.text()),
            // The phrase already says it is owed; the detail says what, in
            // full (the headline stops at 80 characters).
            Self::Owes(item) => owed_in_full(item),
            Self::Rebasing { .. } => REBASING.into(),
            Self::ChangesLoading => CHANGES_LOADING.into(),
            Self::Changes { .. } => UNCOMMITTED.into(),
            Self::OtherPr(other) if other.state == wt_core::OtherPrState::Open => {
                wt_core::open_pr_hazard(&other.branch, other.number, None, true)
            }
            Self::OtherPr(other) => wt_core::unknown_pr_hazard(&other.branch),
        }
    }
}

/// Everything that keeps the row's checkout, most blocking first. Empty
/// when nothing the board knows of does. Facts that cannot be read past
/// the first (a host or checkout that is gone, Git that cannot be read)
/// end the list there.
fn holds<'a>(board: &Board, row: &'a BoardRow, landing_required: bool) -> Vec<Hold<'a>> {
    if row
        .host
        .as_ref()
        .is_some_and(|host| board.host_errors.contains_key(host))
    {
        return vec![Hold::HostUnavailable];
    }
    let mut holds = checkout_holds(row, landing_required);
    if landing_required
        && !matches!(holds.as_slice(), [Hold::CheckoutUnavailable])
        && let Some(kept) = agent_hold(board, row)
    {
        // With the rest of the work in progress, after what says whether
        // the work is done.
        let at = holds
            .iter()
            .rposition(|hold| {
                matches!(
                    hold,
                    Hold::Busy(_)
                        | Hold::GitUnavailable
                        | Hold::Unlanded { .. }
                        | Hold::WorkInProgress { .. }
                )
            })
            .map_or(0, |at| at + 1);
        holds.insert(at, Hold::AgentActive(kept));
    }
    holds
}

/// Why the row's agents keep it from cleanup, as the board shows them, or
/// `None`: every agent session closed or idle with no terminal attached
/// (`SessionState::cleanup_kept`). Sessions not read yet, here or on the
/// row's host, keep it. Removal checks the same rule again under its lock.
fn agent_hold(board: &Board, row: &BoardRow) -> Option<KeptReason> {
    let key = crate::session_menu_key(Some(&row.key), crate::SessionTarget::Harness);
    let Some(entries) = board.session_menus.get(&key) else {
        return Some(KeptReason::Unknown);
    };
    entries
        .iter()
        .filter(|entry| crate::menus::idle::eligible(entry))
        .find_map(|entry| entry.session().cleanup_kept())
}

fn checkout_holds(row: &BoardRow, landing_required: bool) -> Vec<Hold<'_>> {
    if row.path_missing || row.path.is_empty() {
        return vec![Hold::CheckoutUnavailable];
    }
    let mut holds = Vec::new();
    if let Some(busy) = &row.busy {
        holds.push(Hold::Busy(busy));
    }
    let owed = row
        .owes
        .iter()
        .filter(|item| item.holds_cleanup())
        .map(Hold::Owes);
    if row.git.error.is_some() || row.git.head_sha.as_deref().is_none_or(str::is_empty) {
        holds.push(Hold::GitUnavailable);
        holds.extend(owed);
        return holds;
    }
    // Work that ended with nothing to land has nothing to lose but what it
    // owes; removal still refuses unpushed commits under its lock.
    let unproven = landing_required && row.git.landed_on.is_none() && !row.nothing_to_land;
    if unproven {
        // Removing it is refused while it owes something, so that comes
        // first: the advice to remove it must work when followed.
        holds.extend(owed.clone());
        let base = row.base_branch.as_deref().unwrap_or("its base branch");
        let kept = kept(row);
        let never = kept.dropped || kept.pr_state == Some("CLOSED");
        holds.push(Hold::Unlanded {
            reason: kept.unlanded_reason(base, "d"),
            phrase: phrase::unlanded(&kept, base, row.pr.as_ref().and_then(|pr| pr.number)),
            never,
        });
    }
    let state = row.work.as_ref().and_then(|work| work.effective_state);
    if landing_required
        && matches!(
            state,
            Some(wt_core::WorkState::Working | wt_core::WorkState::NeedsHuman)
        )
    {
        // Whatever Git says, an agent still at work (or waiting on the
        // human) has not finished with this checkout.
        holds.push(Hold::WorkInProgress {
            needs_human: state == Some(wt_core::WorkState::NeedsHuman),
        });
    }
    if !unproven {
        // The host refuses this removal; say so before it is offered.
        holds.extend(owed);
    }
    if row.git.rebasing || !row.git.conflict_files.is_empty() {
        holds.push(Hold::Rebasing {
            rebasing: row.git.rebasing,
            conflicts: row.git.conflict_files.len(),
        });
    }
    match (row.git.tracked_changes, row.git.untracked_files) {
        (Some(0), Some(0)) => {}
        (Some(tracked), Some(untracked)) => holds.push(Hold::Changes { tracked, untracked }),
        _ => holds.push(Hold::ChangesLoading),
    }
    if landing_required {
        // Removal refuses it (`docs/owed.md`, "What holds cleanup"), so
        // offering it would send a confirmation the host turns down; the
        // remove menu leaves it to the host, which returns it as a hazard
        // for review. Unpushed commits are not held here: the board's count
        // is against the upstream, while removal forgives copies of pushed
        // commits and the base's own, which only the host reads.
        holds.extend(
            row.other_prs
                .iter()
                .filter(|other| other.unsettled())
                .map(Hold::OtherPr),
        );
    }
    holds
}

/// The one reason a row is kept: its first hold, in removal's words. An
/// owed item counts what else is owed.
fn reason(holds: &[Hold<'_>], row: &BoardRow) -> Option<String> {
    Some(match holds.first()? {
        Hold::Owes(_) => owed_reason(row)?,
        hold => hold.detail(),
    })
}

fn hold_reason(board: &Board, row: &BoardRow) -> Option<String> {
    reason(&holds(board, row, true), row)
}

/// The board with every row's agent sessions read and none running, as
/// a fixture whose rows should be judged on everything else.
#[cfg(test)]
pub(crate) fn sessions_read(mut board: Board) -> Board {
    let keys: Vec<String> = board.rows.iter().map(|row| row.key.clone()).collect();
    for key in keys {
        board.session_menus.entry(key).or_default();
    }
    board
}

#[cfg(test)]
fn keep_reason(row: &BoardRow) -> Option<String> {
    reason(&checkout_holds(row, true), row)
}

/// The row as the shared cleanup review rule reads it.
fn kept(row: &BoardRow) -> wt_core::cleanup_review::KeptRow<'_> {
    wt_core::cleanup_review::KeptRow {
        landed: row.git.landed_on.is_some(),
        ended: row.nothing_to_land,
        dropped: row.work.as_ref().is_some_and(|work| {
            work.record
                .as_ref()
                .map(|record| record.state)
                .or(work.effective_state)
                == Some(wt_core::WorkState::Dropped)
        }),
        pr_state: row.pr.as_ref().and_then(|pr| pr.state.as_deref()),
    }
}

/// Whether a kept row belongs in the review (see
/// [`wt_core::cleanup_review::KeptRow::surprising`]). A row left out is
/// also unmarked in the list behind the menu.
fn surprising(row: &BoardRow, reason: &str) -> bool {
    reason != WORK_IN_PROGRESS && kept(row).surprising()
}

/// `<headline> (<when>)`, the words the removal hazard uses, so the
/// review and the refusal read alike.
fn owed_words(item: &OwedView) -> String {
    if item.when.trim().is_empty() {
        item.headline.clone()
    } else {
        format!("{} ({})", item.headline, item.when)
    }
}

/// The item's whole text on one line, which the review wraps, with when
/// it is due: what `V` shows, where a headline would be cut.
fn owed_in_full(item: &OwedView) -> String {
    let text = item
        .what
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let what = match item.kind {
        wt_core::OwedKind::Check => format!("check: {text}"),
        wt_core::OwedKind::Gate | wt_core::OwedKind::Step => text,
    };
    if item.when.trim().is_empty() {
        what
    } else {
        format!("{what} ({})", item.when)
    }
}

/// The one reason a row that still owes something is kept:
/// `still owes: <headline> (<when>)`, counting what else it owes. A merge gate alone
/// holds nothing.
fn owed_reason(row: &BoardRow) -> Option<String> {
    let mut holding = row.owes.iter().filter(|item| item.holds_cleanup());
    let what = owed_words(holding.next()?);
    let more = holding.count();
    Some(if more == 0 {
        format!("{}: {what}", wt_core::OWED_HAZARD)
    } else {
        format!("{}: {what} (+{more} more)", wt_core::OWED_HAZARD)
    })
}

/// [`phrase::owed`] of a board item, its time in the host's terse words.
pub(crate) fn owed_phrase(item: &OwedView, board: &Board) -> String {
    phrase::owed(phrase::OwedFacts {
        kind: item.kind,
        stage: item.stage,
        due: item.due(),
        overdue: item.overdue,
        block: item.block,
        at: item
            .next_at_ms
            .and_then(|at| board.history_times.get(&at))
            .map(|stamp| stamp.terse.as_str()),
    })
}

/// What else the board knows that removal would weigh, said after the
/// reasons that keep the row: short words and the full ones.
fn extras(row: &BoardRow) -> Vec<(String, String)> {
    let mut extras = Vec::new();
    // Ahead of the upstream, which is not what removal counts as lost (it
    // forgives copies of pushed commits), so it holds nothing here.
    if let Some(ahead) = row.git.ahead.filter(|ahead| *ahead > 0) {
        let words = format!(
            "{} ahead of upstream",
            phrase::plural(ahead as usize, "commit")
        );
        extras.push((words.clone(), words));
    }
    if let Some(error) = row
        .removal
        .as_ref()
        .and_then(|removal| removal.error.as_ref())
    {
        let first = error.lines().next().unwrap_or_default().trim();
        extras.push((
            format!("removal failed: {first}"),
            format!("removal failed: {error}"),
        ));
    }
    extras
}

/// Why removing a candidate is safe, in two or three words.
fn safe_phrase(row: &BoardRow) -> String {
    if row
        .removal
        .as_ref()
        .is_some_and(|removal| removal.error.is_some())
    {
        return "finishes a failed removal".into();
    }
    if row.git.landed_on.is_none() && row.nothing_to_land {
        return phrase::NOTHING_TO_LAND.into();
    }
    phrase::safe(
        row.pr
            .as_ref()
            .filter(|pr| pr.state.as_deref() == Some("MERGED"))
            .and_then(|pr| pr.number),
        row.git.landed_on == Some(crate::LandingKind::Production),
        row.base_branch.as_deref().unwrap_or("its base"),
    )
}

/// Why a row's checkout cannot be removed from the board alone. Shared by the
/// `c` cleanup menu and the `d` remove menu. Cleanup also needs proof that the
/// row's own work landed, or that it ended with nothing to land; the remove menu does not, because the host plans
/// unpushed work itself and returns its hazards for review.
pub(crate) fn checkout_hold_reason(row: &BoardRow, landing_required: bool) -> Option<String> {
    reason(&checkout_holds(row, landing_required), row)
}

#[cfg(test)]
pub(crate) mod review_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GitPresentation, LandingKind, OwedView, WatchActionKind, WorkPresentation};
    use wt_core::{OwedKind, OwedState, WorkState};

    fn landed(slug: &str) -> BoardRow {
        BoardRow {
            key: slug.into(),
            slug: slug.into(),
            path: format!("/worktrees/{slug}"),
            branch: format!("feature/{slug}"),
            git: GitPresentation {
                head_sha: Some("head".into()),
                landed_on: Some(LandingKind::Base),
                tracked_changes: Some(0),
                untracked_files: Some(0),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn unlanded(slug: &str) -> BoardRow {
        let mut row = landed(slug);
        row.git.landed_on = None;
        row
    }

    fn status(state: WorkState) -> Option<WorkPresentation> {
        Some(WorkPresentation {
            record: Some(wt_core::WorkStatusRecord::new(
                state,
                "2026-10-09T00:00:00Z",
            )),
            effective_state: Some(state),
            ..Default::default()
        })
    }

    fn pr(state: &str) -> Option<crate::PrPresentation> {
        Some(crate::PrPresentation {
            number: Some(7),
            state: Some(state.into()),
            ..Default::default()
        })
    }

    #[test]
    fn marks_follow_the_displayed_targets_and_each_rows_reason() {
        let mut dirty = landed("dirty");
        dirty.git.untracked_files = Some(1);
        let mut loading = landed("loading");
        loading.git.tracked_changes = None;
        let mut down = landed("down");
        down.host = Some("builder".into());
        // Its checkout changed after the menu opened; it stays a target.
        let mut target = landed("target");
        target.git.untracked_files = Some(1);
        let fresh = landed("fresh");
        let mut temporary = landed("creating");
        temporary.key = "\0creating".into();
        // Dropped work that never landed is kept, and worth saying so.
        let mut dropped = unlanded("dropped");
        dropped.work = status(WorkState::Dropped);
        let board = Board {
            host_errors: [("builder".to_owned(), "down".to_owned())].into(),
            session_menus: [
                "dirty", "loading", "down", "target", "fresh", "creating", "dropped",
            ]
            .map(|key| (key.to_owned(), Vec::new()))
            .into(),
            ..Default::default()
        };
        let preview = CleanupPreview::new(["target"]);
        let mark = |row: &BoardRow| preview.mark(&board, row);
        assert_eq!(mark(&target), Some(CleanupMark::Remove));
        assert_eq!(mark(&dirty), Some(CleanupMark::Held));
        // It will never land: removing it is the person's move.
        assert_eq!(mark(&dropped), Some(CleanupMark::Held));
        assert_eq!(mark(&loading), Some(CleanupMark::Unknown));
        assert_eq!(mark(&down), Some(CleanupMark::Unknown));
        assert_eq!(mark(&fresh), Some(CleanupMark::Unknown));
        assert_eq!(mark(&temporary), None);
    }

    /// A task that needed no code never lands, and has nothing to lose: once
    /// it owes nothing it is removed as a landed row is, and while it owes
    /// something it is listed by what it owes.
    #[test]
    fn work_that_ended_with_nothing_to_land_is_cleaned_once_it_owes_nothing() {
        let mut done = unlanded("done");
        done.work = status(WorkState::Verified);
        done.nothing_to_land = true;
        let mut owing = done.clone();
        owing.key = "owing".into();
        owing.slug = "owing".into();
        owing.owes = vec![OwedView::new(
            OwedKind::Step,
            OwedState::Waiting,
            "confirm prod logs",
        )];
        let board = sessions_read(Board {
            rows: vec![done, owing],
            ..Default::default()
        });
        let UiModal::Confirm {
            title,
            lines,
            action: ConfirmAction::CleanupTargets { targets },
            ..
        } = menu(&board)
        else {
            panic!("the row that owes nothing is removable");
        };
        assert_eq!(title, "Clean 1 finished worktree?");
        assert_eq!(
            targets
                .iter()
                .map(|target| target.key.as_str())
                .collect::<Vec<_>>(),
            ["done"]
        );
        assert_eq!(lines[2..4], ["Remove · 1", "  done: nothing to land"]);
        assert_eq!(lines[5..7], ["Still owed · 1", "  owing: step waiting"]);
    }

    #[test]
    fn a_landed_row_is_kept_until_its_agents_are_idle_or_closed() {
        let entry = |state: &str, attached| crate::SessionMenuEntry {
            slot: false,
            selection: crate::SessionSelection {
                key: Some("done".into()),
                target: crate::SessionTarget::Harness,
                harness: wt_core::HarnessId::Claude,
                session_id: Some("done-id".into()),
                live_slot: Some(crate::LiveSessionIdentity {
                    id: "tmux-done".into(),
                    created_at: 1,
                }),
                managed_name: None,
                mode: crate::SessionMode::Resume,
                live: true,
                seen_live: None,
            },
            display_name: "primary".into(),
            state: Some(state.into()),
            is_live: true,
            last_active_ms: None,
            attached,
            live_status: true,
            session_state: None,
        };
        let board = |sessions: Option<Vec<crate::SessionMenuEntry>>| {
            let mut board = Board {
                rows: vec![landed("done")],
                ..Default::default()
            };
            if let Some(sessions) = sessions {
                board.session_menus.insert("done".into(), sessions);
            }
            board
        };
        let judged = |board: &Board| {
            let row = &board.rows[0];
            let reason = hold_reason(board, row);
            let mark = CleanupPreview::new([]).mark(board, row);
            (reason, mark)
        };
        let busy = board(Some(vec![entry("Working", false)]));
        assert_eq!(
            judged(&busy),
            (
                Some("its agent is not idle (working)".into()),
                Some(CleanupMark::Held)
            )
        );
        assert_eq!(
            judged(&board(Some(vec![entry("Waiting", true)]))),
            (
                Some("a terminal is attached to its agent session".into()),
                Some(CleanupMark::Held)
            )
        );
        // Sessions not read yet, here or on the row's host.
        assert_eq!(
            judged(&board(None)),
            (Some(AGENT_UNKNOWN.into()), Some(CleanupMark::Unknown))
        );
        // A finished turn, or no session at all, lets it go.
        assert_eq!(judged(&board(Some(vec![entry("Waiting", false)]))).0, None);
        assert_eq!(judged(&board(Some(Vec::new()))).0, None);
        let UiModal::Log { lines, .. } = menu(&busy) else {
            panic!("its agent is at work");
        };
        assert_eq!(
            lines[0],
            "Nothing is ready to clean · 1 kept: 1 in progress"
        );
        assert!(
            lines.contains(&"  done: agent working".to_owned()),
            "{lines:?}"
        );
        // `d` is a person's decision: the agent does not hold it there.
        assert!(
            holds(&busy, &busy.rows[0], false)
                .iter()
                .all(|hold| !matches!(hold, Hold::AgentActive(_)))
        );
    }

    #[test]
    fn unfinished_and_unstarted_work_is_left_out_and_unmarked() {
        // Nothing asserted, in progress, open PR, or landed in Git with its
        // agent still at work: none of it is cleanup's business.
        let unstarted = unlanded("unstarted");
        let mut working = unlanded("working");
        working.work = status(WorkState::Working);
        let mut open = unlanded("open");
        open.work = status(WorkState::Ready);
        open.pr = pr("OPEN");
        let mut busy = landed("busy");
        busy.work = status(WorkState::Working);
        let mut broken = unlanded("broken");
        broken.git.error = Some("boom".into());
        // These a person could expect gone: say why they stay.
        let mut dropped = unlanded("dropped");
        dropped.work = status(WorkState::Dropped);
        dropped.base_branch = Some("main".into());
        let mut closed = unlanded("closed");
        closed.pr = pr("CLOSED");
        let mut merged = unlanded("merged");
        merged.pr = pr("MERGED");
        let mut owing = landed("owing");
        owing.owes = vec![OwedView::new(
            OwedKind::Check,
            OwedState::Waiting,
            "open /health",
        )];
        let rows = vec![
            unstarted, working, open, busy, broken, dropped, closed, merged, owing,
        ];
        let board = sessions_read(Board {
            rows,
            ..Default::default()
        });
        let UiModal::Log { lines, .. } = menu(&board) else {
            panic!("nothing here can be removed");
        };
        assert_eq!(
            lines,
            [
                "Nothing is ready to clean · 4 kept: 1 still owed, 2 never landed, 1 unproven",
                "",
                "Still owed · 1",
                "  owing: check waiting",
                "",
                "Never landed · 2 · remove with d",
                "  dropped: dropped (not on main)",
                "  closed: PR #7 closed unmerged",
                "",
                "Landing not proven · 1",
                "  merged: landing not proven",
                "",
                RECHECKED,
            ]
        );
        let preview = CleanupPreview::new([]);
        let marks: Vec<_> = board
            .rows
            .iter()
            .map(|row| preview.mark(&board, row))
            .collect();
        assert_eq!(
            marks,
            [
                None,
                None,
                None,
                None,
                None,
                Some(CleanupMark::Held),
                Some(CleanupMark::Held),
                Some(CleanupMark::Unlanded),
                Some(CleanupMark::Held),
            ]
        );
    }

    #[test]
    fn an_abandoned_row_that_still_owes_something_is_kept_for_that() {
        // Removing it would be refused for what it owes, so that is the
        // reason: "remove it with d" is said only once it would work.
        let mut dropped = unlanded("dropped");
        dropped.work = status(WorkState::Dropped);
        dropped.base_branch = Some("main".into());
        dropped.owes = vec![OwedView::new(
            OwedKind::Step,
            OwedState::Due,
            "confirm logs",
        )];
        assert_eq!(
            keep_reason(&dropped).as_deref(),
            Some("still owes: confirm logs")
        );
        dropped.owes.clear();
        assert_eq!(
            keep_reason(&dropped).as_deref(),
            Some("dropped, but its commits are not on main: remove it with d")
        );
    }

    #[test]
    fn a_board_of_unfinished_work_says_only_that_nothing_is_ready() {
        let mut working = unlanded("working");
        working.work = status(WorkState::Working);
        let board = sessions_read(Board {
            rows: vec![unlanded("unstarted"), working],
            ..Default::default()
        });
        let UiModal::Log {
            lines,
            close_key,
            refresh,
            ..
        } = menu(&board)
        else {
            panic!("nothing here can be removed");
        };
        assert_eq!(lines, ["Nothing is ready to clean."]);
        assert_eq!(close_key, Some('c'));
        assert!(refresh.is_none());
        // With something to remove, the unfinished rows still stay out.
        let board = sessions_read(Board {
            rows: vec![unlanded("unstarted"), landed("done")],
            ..Default::default()
        });
        let UiModal::Confirm { lines, .. } = menu(&board) else {
            panic!("one row is ready");
        };
        assert_eq!(
            lines,
            [
                "1 to remove",
                "",
                "Remove · 1",
                "  done: landed on its base",
                "",
                RECHECKED,
            ]
        );
    }

    #[test]
    fn one_reason_says_what_a_landed_row_still_owes() {
        let step = |state, what: &str| OwedView::new(OwedKind::Step, state, what);
        let mut waking = landed("waking");
        waking.owes = vec![step(
            OwedState::Waiting,
            "rerun the renewal check\nthen report",
        )];
        assert_eq!(
            keep_reason(&waking).as_deref(),
            Some("still owes: rerun the renewal check")
        );
        // The remove menu says it too: the host refuses that removal.
        assert_eq!(checkout_hold_reason(&waking, false), keep_reason(&waking));
        // The most urgent item names it; the rest are counted.
        waking
            .owes
            .insert(0, step(OwedState::Due, "confirm prod logs"));
        waking.owes.push(OwedView::new(
            OwedKind::Check,
            OwedState::Waiting,
            "open /health",
        ));
        assert_eq!(
            keep_reason(&waking).as_deref(),
            Some("still owes: confirm prod logs (+2 more)")
        );
        assert_eq!(
            CleanupMark::from_reason(&keep_reason(&waking).unwrap()),
            CleanupMark::Held
        );
        // A leftover merge gate holds nothing; one whose watch also wakes
        // the session does. A notification is not owed at all.
        let mut gated = landed("gated");
        gated.owes = vec![OwedView::new(OwedKind::Gate, OwedState::Waiting, "QA")];
        assert_eq!(keep_reason(&gated), None);
        gated.owes[0].wakes = true;
        assert_eq!(keep_reason(&gated).as_deref(), Some("still owes: QA"));
        let mut telling = landed("telling");
        telling.watches = vec![crate::WatchView {
            id: "abc234".into(),
            actions: vec![WatchActionKind::Notify],
            ..Default::default()
        }];
        assert_eq!(keep_reason(&telling), None);
    }

    #[test]
    fn work_in_progress_is_never_offered_for_cleanup() {
        for (state, reason) in [
            (WorkState::Working, WORK_IN_PROGRESS),
            (WorkState::NeedsHuman, WAITING_ON_YOU),
        ] {
            let mut row = landed("busy");
            row.work = Some(WorkPresentation {
                effective_state: Some(state),
                ..Default::default()
            });
            assert_eq!(keep_reason(&row).as_deref(), Some(reason));
        }
        let mut ready = landed("done");
        ready.work = Some(WorkPresentation {
            effective_state: Some(WorkState::Ready),
            ..Default::default()
        });
        assert_eq!(keep_reason(&ready), None);
    }

    /// The Landed block counts a row that asks for a person on its own;
    /// the review lists it too, so the two agree, and still keeps it.
    #[test]
    fn a_landed_row_waiting_on_you_is_listed_and_kept() {
        let mut asking = landed("asking");
        asking.work = Some(WorkPresentation {
            effective_state: Some(WorkState::NeedsHuman),
            ..Default::default()
        });
        let mut working = landed("working");
        working.work = Some(WorkPresentation {
            effective_state: Some(WorkState::Working),
            ..Default::default()
        });
        let board = sessions_read(Board {
            rows: vec![landed("done"), asking, working],
            ..Default::default()
        });
        let (modal, review) = open(&board);
        let UiModal::Confirm {
            action: ConfirmAction::CleanupTargets { targets },
            ..
        } = modal
        else {
            panic!("the landed row is removable");
        };
        assert_eq!(
            targets
                .iter()
                .map(|target| target.key.as_str())
                .collect::<Vec<_>>(),
            ["done"]
        );
        assert_eq!(
            review.lines(),
            [
                "1 to remove · 1 kept: 1 waiting on you",
                "",
                "Remove · 1",
                "  done: landed on its base",
                "",
                "Waiting on you · 1",
                "  asking: waiting on you",
                "",
                RECHECKED,
            ]
        );
        assert_eq!(
            CleanupPreview::new(["done"]).mark(&board, &board.rows[1]),
            Some(CleanupMark::Held)
        );
    }

    #[test]
    fn menu_uses_local_and_remote_rows_from_the_board() {
        let local = landed("local");
        let mut remote = landed("same");
        remote.host = Some("builder".into());
        remote.key = wt_core::remote_worktree_ledger_key("builder", "same");
        let board = sessions_read(Board {
            rows: vec![local, remote],
            ..Default::default()
        });
        let UiModal::Confirm {
            action: ConfirmAction::CleanupTargets { targets },
            lines,
            ..
        } = menu(&board)
        else {
            panic!("prepared candidates must open confirmation");
        };
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].key, "local");
        assert_eq!(
            targets[1].key,
            wt_core::remote_worktree_ledger_key("builder", "same")
        );
        assert!(lines.contains(&"  same · builder: landed on its base".into()));
    }

    #[test]
    fn no_candidates_still_opens_a_persistent_menu_with_keep_reasons() {
        let mut debt = landed("debt");
        debt.owes = vec![OwedView::new(
            OwedKind::Check,
            OwedState::Due,
            "open /health",
        )];
        let mut dirty = landed("dirty");
        dirty.git.untracked_files = Some(1);
        let mut loading = landed("loading");
        loading.git.tracked_changes = None;
        let board = sessions_read(Board {
            rows: vec![debt, dirty, loading, unlanded("unlanded")],
            ..Default::default()
        });
        let UiModal::Log {
            lines,
            close_key,
            refresh,
            ..
        } = menu(&board)
        else {
            panic!("keep reasons must remain visible");
        };
        assert_eq!(
            lines[0],
            "Nothing is ready to clean · 3 kept: 1 still owed, 1 with changes, 1 in progress"
        );
        assert!(lines.contains(&"  debt: check due".into()));
        assert!(lines.contains(&"  dirty: 1 untracked file".into()));
        assert!(lines.contains(&"  loading: changes loading".into()));
        assert!(!lines.iter().any(|line| line.contains("unlanded")));
        assert_eq!(close_key, Some('c'));
        assert!(refresh.is_none());
    }

    #[test]
    fn cached_rows_from_a_failed_host_are_kept_without_waiting_for_it() {
        let mut row = landed("one");
        row.host = Some("builder".into());
        row.key = wt_core::remote_worktree_ledger_key("builder", "one");
        let board = sessions_read(Board {
            rows: vec![row],
            host_errors: [("builder".into(), "Permission denied".into())].into(),
            ..Default::default()
        });
        let UiModal::Log { lines, .. } = menu(&board) else {
            panic!("failed hosts cannot nominate removal");
        };
        assert!(lines.contains(&"builder unavailable: Permission denied".into()));
        assert!(lines.contains(&"  one · builder: host unavailable".into()));
    }

    #[test]
    fn managed_host_labels_never_replace_cleanup_target_identity() {
        let host =
            "michael@10.10.1.90 [config: ~/.local/share/wt/managed/code-cozee-dev/config.toml]";
        let mut row = landed("done");
        row.host = Some(host.into());
        row.key = wt_core::remote_worktree_ledger_key(host, "done");
        let key = row.key.clone();
        let board = sessions_read(Board {
            hosts: vec![crate::HostChoice {
                id: Some(host.into()),
                label: "MaxBook".into(),
                sign_in_needed: Vec::new(),
            }],
            rows: vec![row],
            ..Default::default()
        });
        let UiModal::Confirm {
            lines,
            action: ConfirmAction::CleanupTargets { targets },
            ..
        } = menu(&board)
        else {
            panic!("candidate expected")
        };
        assert!(lines.contains(&"  done · MaxBook: landed on its base".into()));
        assert!(lines.iter().all(|line| !line.contains("config.toml")));
        assert_eq!(targets[0].key, key);
    }
}
