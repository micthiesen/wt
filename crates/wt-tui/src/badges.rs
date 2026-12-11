//! The single source of truth for every concept rendered as a glyph, shared
//! by the list and the details pane.
//!
//! 1. Same concept, same glyph everywhere. The list teaches itself because
//!    the details pane uses the identical icon for the identical fact.
//! 2. A glyph and its adjacent label share one color; standalone metadata
//!    (separators, parentheticals) is dim.
//! 3. Details give every state of a state machine a glyph, with color
//!    carrying active versus quiet. The list uses absence as signal instead:
//!    quiet states render nothing, so busy rows stand out.
//! 4. Glyphs are followed by two cells of room (see `glyphs`).

use ratatui::{
    style::{Color, Style},
    text::Span,
};
use unicode_width::UnicodeWidthStr;
use wt_core::{
    AutomationOutcomeKind, ChecksChange, LandedOn, PrChange, QueueChange, ReviewChange, WorkRisk,
    WorkState, WorktreeEventKind,
};

use crate::{
    BoardRow, CheckState, DisplayPolicy, LandingKind, OwedView, PrPresentation, ReviewState,
    SessionView, WatchTruth, WatchView, WorkPresentation, glyphs, theme,
};

pub use crate::glyphs::harness_glyph;
pub(crate) use wt_board::board::needs_you;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Badge {
    pub glyph: &'static str,
    pub color: Color,
}

const fn badge(glyph: &'static str, color: Color) -> Badge {
    Badge { glyph, color }
}

/// Color for an agent-asserted work state. A scan down the dot column answers
/// "what needs me": red is blocked on a human, yellow is verification
/// pending, green is merge it, magenta is in review, cyan is in flight, and
/// dim is queued or finished.
pub(crate) fn work_state_color(state: WorkState) -> Color {
    match state {
        WorkState::NeedsHuman => theme::ERR,
        WorkState::NeedsTesting => theme::WARN,
        WorkState::Ready => theme::OK,
        WorkState::Review => theme::INFO,
        WorkState::Working => theme::ACCENT,
        WorkState::Todo | WorkState::Verified | WorkState::Dropped => theme::FG_DIM,
    }
}

pub(crate) fn work_state_glyph(state: WorkState) -> &'static str {
    match state {
        WorkState::Dropped => glyphs::SLASH,
        // The one terminal state that succeeded wears the merged shape, dim.
        WorkState::Verified => glyphs::MERGE,
        WorkState::Todo => glyphs::DOT_OUTLINE,
        _ => glyphs::DOT,
    }
}

/// The shield a risk wears: checked, plain or crossed.
pub(crate) fn risk_glyph(risk: WorkRisk) -> &'static str {
    match risk {
        WorkRisk::Low => glyphs::RISK_LOW,
        WorkRisk::Medium => glyphs::RISK_MEDIUM,
        WorkRisk::High => glyphs::RISK_HIGH,
    }
}

/// A risk as every pane draws it: its shield, then its word, both in the
/// risk colour (`⛉ high`).
pub(crate) fn risk_token(risk: WorkRisk) -> Vec<Span<'static>> {
    let style = theme::fg(risk_color(risk));
    vec![
        Span::styled(format!("{}  ", risk_glyph(risk)), style),
        Span::styled(risk.as_str(), style),
    ]
}

pub(crate) fn risk_color(risk: WorkRisk) -> Color {
    match risk {
        WorkRisk::Low => theme::OK,
        WorkRisk::Medium => theme::WARN,
        WorkRisk::High => theme::ERR,
    }
}

/// The work-status dot. Unasserted rows get the same hollow dim dot as
/// `todo`, because a blank slot reads as a rendering gap. A gated `ready`
/// wears a warn circle-slash so a blocked branch never sits green in the
/// merge band; a stale record hollows the dot but keeps its hue.
pub(crate) fn work_status_badge(work: Option<&WorkPresentation>) -> Badge {
    let Some(work) = work else {
        return badge(glyphs::DOT_OUTLINE, theme::FG_DIM);
    };
    let Some(state) = work.effective_state else {
        return badge(glyphs::DOT_OUTLINE, theme::FG_DIM);
    };
    if work.blocked {
        return badge(glyphs::SLASH, theme::WARN);
    }
    let glyph = if work.stale == Some(true) && !work.derived {
        glyphs::DOT_OUTLINE
    } else {
        work_state_glyph(state)
    };
    badge(glyph, work_state_color(state))
}

/// The loud mechanical states that keep the marker slot: an operation in
/// flight, a vanished path, a deleted remote branch, or landed work. Dirty
/// lives in the badge cluster and clean renders nothing.
pub(crate) fn loud_status_badge(row: &BoardRow) -> Option<Badge> {
    if let Some(removal) = &row.removal {
        let glyph = if removal.error.is_some() {
            glyphs::CONFLICT
        } else {
            glyphs::TRASH
        };
        return Some(badge(glyph, theme::ERR));
    }
    if let Some(busy) = &row.busy {
        return Some(busy_badge(&busy.op));
    }
    if row.pending_creation || row.installing {
        return Some(INITIALIZING);
    }
    if row.path_missing {
        return Some(badge(glyphs::UNLINK, theme::ERR));
    }
    if row.branch_gone {
        return Some(badge(glyphs::SLASH, theme::WARN));
    }
    row.git.landed_on.map(|_| badge(glyphs::MERGE, theme::OK))
}

/// A worktree that is not ready for a session yet: its checkout is being
/// created or its create-time dependency install is still running. A shape
/// and color no settled row wears, so the change back to the work marker
/// reads at a glance.
const INITIALIZING: Badge = badge(glyphs::HOURGLASS, theme::WARN);

fn busy_badge(op: &str) -> Badge {
    match op {
        "create" => INITIALIZING,
        "remove" => badge(glyphs::TRASH, theme::ERR),
        "restack" => badge(glyphs::RESTACK, theme::ACCENT),
        _ => badge(glyphs::ROCKET, theme::ACCENT),
    }
}

pub(crate) fn is_dirty(row: &BoardRow) -> bool {
    row.git.tracked_changes.unwrap_or(0) + row.git.untracked_files.unwrap_or(0) > 0
}

/// Mechanical status as a verb for the details git line: every state has a
/// glyph, colored when active and dim when quiet.
pub(crate) fn status_verb(row: &BoardRow) -> (Badge, String) {
    if row
        .removal
        .as_ref()
        .is_some_and(|removal| removal.error.is_some())
    {
        return (badge(glyphs::CONFLICT, theme::ERR), "removal failed".into());
    }
    if let Some(busy) = &row.busy {
        let text = match &busy.age {
            Some(age) => format!("{} · {age}", busy.label),
            None => busy.label.clone(),
        };
        return (busy_badge(&busy.op), text);
    }
    if row.installing {
        let verb = if row.install_queued {
            "waiting to install"
        } else {
            "installing dependencies"
        };
        return (INITIALIZING, verb.into());
    }
    if row.path_missing {
        return (badge(glyphs::UNLINK, theme::ERR), "missing".into());
    }
    if row.branch_gone {
        return (badge(glyphs::SLASH, theme::WARN), "gone".into());
    }
    if let Some(landed) = row.git.landed_on {
        let text = match landed {
            LandingKind::Base => "merged",
            LandingKind::Production => "in production",
        };
        return (badge(glyphs::MERGE, theme::OK), text.into());
    }
    if row.git.tracked_changes.is_none() && row.git.untracked_files.is_none() {
        return (badge(glyphs::CLEAN, theme::FG_DIM), "unknown".into());
    }
    if is_dirty(row) {
        return (badge(glyphs::PENCIL, theme::WARN), "dirty".into());
    }
    (badge(glyphs::CLEAN, theme::FG_DIM), "clean".into())
}

/// What a row in the Landed block still asks for, most urgent first. Its
/// marker's colour, its label and the block's counts all read from here, so
/// the three cannot disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LandedNeed {
    /// A person: a live session of the row waits on one, or its agent
    /// asserted needs-human. Landing answers neither, and cleanup keeps
    /// such a row, so it must not sit in the colour of a row that waits.
    Human,
    /// Something it owes has been due too long.
    Overdue,
    Due,
    Waiting,
    Done,
}

impl LandedNeed {
    /// `None` outside the Landed block: there the asserted state speaks.
    pub(crate) fn of(row: &BoardRow) -> Option<Self> {
        let phase = row.owed_phase?;
        let state = row.work.as_ref().and_then(|work| work.effective_state);
        Some(if state == Some(WorkState::NeedsHuman) {
            Self::Human
        } else {
            Self::of_phase(phase, row.owes.iter().any(|item| item.overdue))
        })
    }

    /// Overdue is one state, even while the deploy it waits for is awaited.
    pub(crate) fn of_phase(phase: wt_core::OwedPhase, overdue: bool) -> Self {
        match phase {
            wt_core::OwedPhase::Done => Self::Done,
            _ if overdue => Self::Overdue,
            wt_core::OwedPhase::Due => Self::Due,
            wt_core::OwedPhase::Waiting => Self::Waiting,
        }
    }

    /// Red asks for a person, as the needs-human dot does; yellow is a
    /// check to run; blue is a change still moving through the release
    /// (the hue of an open pull request); green owes nothing. Waiting is
    /// not the teal of a watch: beside the green of the rows that are done
    /// the two read as one colour, and most of the block is one or the
    /// other.
    pub(crate) fn color(self) -> Color {
        match self {
            Self::Human => work_state_color(WorkState::NeedsHuman),
            Self::Overdue => theme::ERR,
            Self::Due => theme::WARN,
            Self::Waiting => theme::ACCENT_ALT,
            Self::Done => theme::OK,
        }
    }

    /// The marker of a row landed on the base with this need.
    pub(crate) fn merged(self) -> Badge {
        badge(glyphs::MERGE, self.color())
    }
}

/// The review stamp a row's status carries, with whether its head is still
/// the stamped commit.
pub(crate) fn stamp(row: &BoardRow) -> Option<(wt_core::Stamp, bool)> {
    let stamp = wt_core::Stamp::of(row.work.as_ref()?.record.as_ref()?)?;
    let current = stamp.current(row.git.head_sha.as_deref());
    Some((stamp, current))
}

/// A stamped row's circle is a star: solid while its head is the stamped
/// commit, hollow once it has moved. Only the circle gives way: a gated or
/// dropped row keeps its slash and a verified one its merge shape.
fn stamped(row: &BoardRow, work: Badge) -> Badge {
    if !matches!(work.glyph, glyphs::DOT | glyphs::DOT_OUTLINE) {
        return work;
    }
    match stamp(row) {
        Some((_, true)) => badge(glyphs::STAR, work.color),
        Some((_, false)) => badge(glyphs::STAR_OUTLINE, work.color),
        None => work,
    }
}

/// Leftmost glyph of a worktree row. In the Landed block the shape says
/// where the work ended up (the production glyph once released, the merge
/// glyph on the base, the row's own finished shape when nothing landed) and
/// the colour says what the row still needs, not its asserted state.
/// Elsewhere, with a production branch configured, release position owns
/// the shape and work status the colour; without one, the loud mechanical
/// states keep the slot.
pub(crate) fn marker(row: &BoardRow, policy: &DisplayPolicy) -> Badge {
    let work = stamped(row, work_status_badge(row.work.as_ref()));
    let landed = match (row.git.landed_on, policy.production) {
        (Some(LandingKind::Production), true) => Some(glyphs::PRODUCTION),
        (Some(_), _) => Some(glyphs::MERGE),
        (None, _) => None,
    };
    let base = match (LandedNeed::of(row), landed) {
        (Some(need), shape) if need != LandedNeed::Done => {
            badge(shape.unwrap_or(work.glyph), need.color())
        }
        // A landed row that owes nothing is green whatever state it
        // asserted before the merge.
        (need, Some(shape)) if policy.production => {
            badge(shape, need.map_or(work.color, LandedNeed::color))
        }
        // Without a production branch a finished row keeps the loud
        // states, which end in the same green merge glyph; a row that
        // ended with nothing to land keeps its quiet finished mark.
        _ => loud_status_badge(row).unwrap_or(work),
    };
    let base = if babysitting(row) && landed.is_none() {
        Badge {
            glyph: glyphs::BABY,
            ..base
        }
    } else {
        base
    };
    // A recorded removal recedes; its title is crossed out.
    if row.removal.is_some() {
        Badge {
            color: theme::FG_DIM,
            ..base
        }
    } else {
        base
    }
}

/// The markers a folded section's rows wear, counted, most urgent first.
/// Each entry is exactly what `marker` draws for those rows, so a folded
/// header cannot show a glyph its expanded section would not. Dim markers
/// (queued, finished, unasserted, being removed) are left out: quiet rows stay
/// quiet when folded.
pub(crate) fn marker_tally(rows: &[&BoardRow], policy: &DisplayPolicy) -> Vec<(Badge, usize)> {
    let mut tally: Vec<(Badge, u8, usize)> = Vec::new();
    for row in rows {
        let badge = marker(row, policy);
        if badge.color == theme::FG_DIM {
            continue;
        }
        let rank =
            wt_core::work_state_rank(row.work.as_ref().and_then(|work| work.effective_state));
        match tally.iter_mut().find(|entry| entry.0 == badge) {
            Some(entry) => {
                entry.1 = entry.1.min(rank);
                entry.2 += 1;
            }
            None => tally.push((badge, rank, 1)),
        }
    }
    tally.sort_by_key(|entry| entry.1);
    tally
        .into_iter()
        .map(|(badge, _, count)| (badge, count))
        .collect()
}

/// The session F12 would attach to: the first live one, preferring the
/// primary harness.
pub(crate) fn active_session<'a>(
    row: &'a BoardRow,
    policy: &DisplayPolicy,
) -> Option<&'a SessionView> {
    row.sessions
        .iter()
        .filter(|session| session.live)
        .min_by_key(|session| {
            !session
                .harness
                .eq_ignore_ascii_case(&policy.primary_harness)
        })
}

/// The state a row's agent shows: the typed state of its live session (the
/// primary harness first), and only when that is unknown the physical
/// slot's own terminal signal, which the board has when it cannot tie the
/// pane to a conversation yet (a Codex pane before its thread is known).
pub(crate) fn session_activity<'a>(
    physical: &'a [crate::LiveSlotView],
    transcripts: &'a [SessionView],
    primary: &str,
) -> Option<(&'a str, wt_core::SessionState)> {
    let slot = physical
        .iter()
        .min_by_key(|slot| !slot.harness.eq_ignore_ascii_case(primary));
    let transcript = transcripts
        .iter()
        .filter(|session| session.live)
        .filter(|session| {
            slot.is_none_or(|slot| slot.harness.eq_ignore_ascii_case(&session.harness))
        })
        .min_by_key(|session| !session.harness.eq_ignore_ascii_case(primary));
    let typed = transcript.map(|session| (session.harness.as_str(), session.session()));
    let signal = || {
        slot.map(|slot| (slot.harness.as_str(), slot.session()))
            .filter(|(_, state)| {
                !matches!(
                    state.activity,
                    wt_core::session_state::Activity::Unknown { .. }
                )
            })
    };
    let shown = match typed {
        Some((_, ref state))
            if !matches!(
                state.activity,
                wt_core::session_state::Activity::Unknown { .. }
            ) =>
        {
            typed
        }
        // Not proven to be this pane's conversation: the pane's own signal,
        // when it has one, says more.
        typed => signal()
            .or(typed)
            .or_else(|| slot.map(|slot| (slot.harness.as_str(), slot.session()))),
    };
    shown.or_else(|| gone_session(transcripts, primary))
}

/// With nothing running, the session that went away abnormally: its tmux
/// slot keeps a dead pane (killed or crashed), or its process went away
/// mid-turn. Its exited state draws dim or red. A slot that is simply absent
/// (never started, or closed with `C` or `; d`) draws nothing.
fn gone_session<'a>(
    transcripts: &'a [SessionView],
    primary: &str,
) -> Option<(&'a str, wt_core::SessionState)> {
    use wt_core::session_state::Activity;
    transcripts
        .iter()
        .filter(|session| !session.live)
        .filter_map(|session| {
            let state = session.session();
            let Activity::Exited { mid_turn } = state.activity else {
                return None;
            };
            (session.slot_retained || mid_turn).then_some((session, state))
        })
        .min_by_key(|(session, _)| {
            (
                !session.slot_retained,
                !session.harness.eq_ignore_ascii_case(primary),
            )
        })
        .map(|(session, state)| (session.harness.as_str(), state))
}

pub(crate) fn row_session_activity<'a>(
    row: &'a BoardRow,
    policy: &DisplayPolicy,
) -> Option<(&'a str, wt_core::SessionState)> {
    session_activity(&row.live_sessions, &row.sessions, &policy.primary_harness)
}

pub(crate) fn harness_color(harness: &str) -> Color {
    match harness.to_ascii_lowercase().as_str() {
        "codex" => theme::CODEX,
        "opencode" => theme::OPENCODE,
        "pi" => theme::PI,
        _ => theme::CLAUDE,
    }
}

/// The colour of a session's state, one hue each, the same for every
/// harness except the two brand states: a finished turn ("your turn")
/// wears the harness's brand colour, working its complement. Cyan works,
/// blue compacts (its close waiting on it too), purple needs you, teal will wake by itself, yellow stopped on an error,
/// steel-white is not known yet (starting, unknown, or a finished turn that
/// may still have work pending), red or dim is not running.
pub(crate) fn session_color(harness: &str, state: &wt_core::SessionState) -> Color {
    use wt_core::session_state::{Activity, PaletteKey, Pending};
    let harness = harness.to_ascii_lowercase();
    // A finished turn is your turn only when nothing is pending; one that
    // may still wake by itself is not known, whatever the words say.
    if matches!(state.activity, Activity::Finished)
        && matches!(state.pending, Pending::Unknown { .. })
    {
        return theme::SESSION_UNKNOWN;
    }
    match state.list_state().palette() {
        PaletteKey::Active => match harness.as_str() {
            "codex" => theme::CODEX_ALT,
            "opencode" => theme::OPENCODE_ALT,
            "pi" => theme::PI_ALT,
            _ => theme::ACCENT,
        },
        PaletteKey::Brand => harness_color(&harness),
        PaletteKey::Compacting => theme::SESSION_COMPACTING,
        PaletteKey::Info => theme::SESSION_NEEDS,
        PaletteKey::Teal => theme::SESSION_PENDING,
        PaletteKey::Warn => theme::SESSION_ERRORED,
        // Starting and unknown both mean wt cannot say yet; the words do.
        PaletteKey::FgMid | PaletteKey::AccentAlt => theme::SESSION_UNKNOWN,
        PaletteKey::Err => theme::ERR,
        PaletteKey::FgDim => theme::SESSION_EXITED,
    }
}

/// [`session_color`] of a legacy state word, for tests and older hosts.
#[cfg(test)]
pub(crate) fn session_state_color(harness: &str, state: &str) -> Color {
    session_color(
        harness,
        &crate::session_state::legacy(Some(state), true, true, 0),
    )
}

/// The SSH-host glyph in its one hue. Callers dim it on rows being removed.
pub(crate) const REMOTE_HOST: Badge = badge(glyphs::REMOTE, theme::REMOTE);

/// Cells a prefix takes without IDs: the glyph and two blanks.
pub(crate) const MARKER_CELLS: usize = 3;

/// Cells the ID adds to a prefix: the glyph keeps one blank after it, then
/// the two characters and one space.
pub(crate) const ID_CELLS: usize = 2;

/// Cells [`prefix`] takes.
pub(crate) const fn prefix_cells(ids: bool) -> usize {
    MARKER_CELLS + if ids { ID_CELLS } else { 0 }
}

/// How a pane names a worktree on a row of its own, where the glyph is the
/// row's marker and a reader scans the column for it: the glyph, one blank,
/// the two-character ID, then one space (`◆ B4 Title`). The list, the
/// history list, section panes, the cleanup review and the feeds draw it
/// here, so the pair reads as one name everywhere.
///
/// A row without an ID keeps the ID's cells blank, so every title in a
/// column starts in the same place; a pane too narrow for IDs (`ids`
/// false) draws the glyph and two blanks. Always two spans, the glyph and
/// the rest, so a caller can dim the words and keep the glyph's colour.
///
/// The cell after the glyph is always a plain space: Ghostty draws a Nerd
/// Font icon two cells wide, the size the list's badge cluster has, only
/// when the cell after it holds a space (or nothing). Any other character
/// there, a letter or a no-break space included, shrinks the icon to one
/// cell, and so does a symbol in the cell before it.
pub(crate) fn prefix(
    glyph: &str,
    glyph_style: ratatui::style::Style,
    id: Option<wt_core::WorktreeId>,
    ids: bool,
    id_style: ratatui::style::Style,
) -> [ratatui::text::Span<'static>; 2] {
    written_prefix(
        glyph,
        glyph_style,
        id.map(|id| id.to_string()),
        ids,
        id_style,
    )
}

/// [`prefix`] of a remote row: the ID its host gave it, in the ID's
/// cells. A caller draws the host glyph after it, so the bare ID never
/// stands alone as one of this host's.
pub(crate) fn hosted_prefix(
    glyph: &str,
    glyph_style: ratatui::style::Style,
    id: Option<&wt_core::HostedWorktreeId>,
    ids: bool,
    id_style: ratatui::style::Style,
) -> [ratatui::text::Span<'static>; 2] {
    written_prefix(
        glyph,
        glyph_style,
        id.map(wt_core::HostedWorktreeId::on_host),
        ids,
        id_style,
    )
}

fn written_prefix(
    glyph: &str,
    glyph_style: ratatui::style::Style,
    id: Option<String>,
    ids: bool,
    id_style: ratatui::style::Style,
) -> [ratatui::text::Span<'static>; 2] {
    use ratatui::text::Span;
    let rest = match (ids, id) {
        (false, _) => "  ".to_owned(),
        (true, Some(id)) => format!(" {id} "),
        (true, None) => " ".repeat(prefix_cells(true) - 1),
    };
    [
        Span::styled(glyph.to_owned(), glyph_style),
        Span::styled(rest, id_style),
    ]
}

/// How a pane names a worktree where its marker would only repeat the
/// row it was opened from (the details border, the history record, the
/// row history header): the bare ID, dim, then one space. A remote row's
/// ID is followed by the server glyph, so it cannot pass for a local one.
/// Nothing when the worktree has no ID.
pub(crate) fn id_lead(
    id: Option<String>,
    remote: bool,
    id_style: ratatui::style::Style,
) -> Vec<ratatui::text::Span<'static>> {
    use ratatui::text::Span;
    let Some(id) = id else {
        return Vec::new();
    };
    let mut lead = vec![Span::styled(format!("{id} "), id_style)];
    if remote {
        lead.push(Span::styled(
            format!("{}  ", REMOTE_HOST.glyph),
            theme::fg(REMOTE_HOST.color),
        ));
    }
    lead
}

/// Tracker status glyph. Configured status styles are not part of the
/// prepared board, so this keys on the common workflow words and falls back
/// to a dim outline.
pub(crate) fn issue_status_badge(status: &str) -> Badge {
    let status = status.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| status.contains(word));
    if has(&["cancel", "duplicate", "won't", "wont"]) {
        badge(glyphs::TASK_CANCELLED, theme::FG_DIM)
    } else if has(&["done", "complete", "closed", "merged", "released"]) {
        badge(glyphs::TASK_COMPLETE, theme::OK)
    } else if has(&["review"]) {
        badge(glyphs::HALF_CIRCLE, theme::INFO)
    } else if has(&["progress", "started"]) {
        badge(glyphs::DOT_CIRCLE, theme::WARN)
    } else if has(&["block"]) {
        badge(glyphs::SLASH, theme::ERR)
    } else {
        badge(glyphs::DOT_OUTLINE, theme::FG_DIM)
    }
}

pub(crate) fn pr_state_badge(pr: &PrPresentation) -> Badge {
    match pr.state.as_deref() {
        Some("MERGED") => badge(glyphs::PR_MERGED, theme::INFO),
        Some("CLOSED") => badge(glyphs::PR_CLOSED, theme::ERR),
        _ if pr.draft => badge(glyphs::PR_DRAFT, theme::FG_DIM),
        _ => badge(glyphs::PR_OPEN, theme::ACCENT_ALT),
    }
}

/// While the row's agent holds the merge (`wt babysit`) and its pull request
/// is still open, or not opened yet, the row's marker is a baby carriage in
/// the colour the marker would have had, so the row's status still reads.
/// A merged or closed pull request, or a landed branch, draws as it always
/// did, before the host has cleared the record too.
pub(crate) fn babysitting(row: &BoardRow) -> bool {
    row.babysat
        && row
            .pr
            .as_ref()
            .filter(|pr| pr.number.is_some())
            .is_none_or(PrPresentation::is_open)
}

/// The list's PR slot: an armed-but-not-queued PR shows the merge-queue
/// icon without a position, since the list has no room for a separate
/// auto-merge segment.
pub(crate) fn pr_slot_badge(pr: &PrPresentation) -> Badge {
    if pr.merge_queue.is_none() && pr.is_open() && !pr.draft && pr.auto_merge_armed {
        badge(glyphs::MERGE_QUEUE, theme::INFO)
    } else {
        pr_state_badge(pr)
    }
}

pub(crate) fn check_badge(checks: CheckState) -> Option<Badge> {
    match checks {
        CheckState::Pass => Some(badge(glyphs::CHECK_PASS, theme::OK)),
        CheckState::Fail => Some(badge(glyphs::CHECK_FAIL, theme::ERR)),
        CheckState::Pending => Some(badge(glyphs::CHECK_PENDING, theme::WARN)),
        CheckState::None => None,
    }
}

pub(crate) fn review_badge(review: ReviewState, policy: &DisplayPolicy) -> Option<Badge> {
    if !policy.reviewers {
        return None;
    }
    review_state_badge(review)
}

/// Changes-requested is amber, not alarm red: "needs another pass".
fn review_state_badge(review: ReviewState) -> Option<Badge> {
    match review {
        ReviewState::Approved => Some(badge(glyphs::THUMBS_UP, theme::OK)),
        ReviewState::ChangesRequested => Some(badge(glyphs::LIGHTBULB, theme::WARN)),
        ReviewState::Pending => Some(badge(glyphs::EYE, theme::WARN)),
        ReviewState::Unrequested => Some(badge(glyphs::EYE, theme::FG_DIM)),
        ReviewState::None => None,
    }
}

pub(crate) fn review_bot_glyph(policy: &DisplayPolicy) -> &'static str {
    if policy.review_bot_carrot {
        glyphs::CARROT
    } else {
        glyphs::REVIEW_CHECKLIST
    }
}

/// A clean review of an older head is not a clean bill of health for this
/// one, so a stale clean review warns instead of reading green.
pub(crate) fn review_bot_badge(pr: &PrPresentation, policy: &DisplayPolicy) -> Option<Badge> {
    if !show_review_bot(pr, policy) {
        return None;
    }
    let bot = pr.review_bot.as_ref()?;
    let glyph = review_bot_glyph(policy);
    match bot.state.as_str() {
        "unresolved" => Some(badge(glyph, theme::INFO)),
        "pending" => Some(badge(glyph, theme::WARN)),
        "clean" => Some(badge(
            glyph,
            if bot.stale { theme::WARN } else { theme::OK },
        )),
        _ => None,
    }
}

/// A thread-mode bot's "skipped draft" run completes like a real review, so
/// drafts hide the badge unless the bot reports through a checklist.
pub(crate) fn show_review_bot(pr: &PrPresentation, policy: &DisplayPolicy) -> bool {
    pr.is_open() && (!pr.draft || policy.review_bot_checklist)
}

/// Merge-queue state: green is about to land, yellow is waiting, red is
/// blocked. Unknown values pass through dim so a new enum surfaces.
pub(crate) fn merge_queue_state(state: &str) -> (String, Color) {
    match state {
        "MERGEABLE" => ("mergeable".into(), theme::OK),
        "AWAITING_CHECKS" => ("awaiting checks".into(), theme::WARN),
        "QUEUED" => ("queued".into(), theme::WARN),
        "UNMERGEABLE" => ("unmergeable".into(), theme::ERR),
        "LOCKED" => ("locked".into(), theme::ERR),
        other => (other.to_ascii_lowercase(), theme::FG_DIM),
    }
}

/// The rebase-lifecycle slot, in priority order: the restack engine holds
/// the lock (accent sync); the checkout sits mid-rebase (warn sync); the
/// branch conflicts with its base but its session is engaged, so it is being
/// resolved (warn sync); or it conflicts and nothing is working on it (red
/// triangle).
pub(crate) fn rebase_badge(
    row: &BoardRow,
    session_state: Option<&wt_core::SessionState>,
) -> Option<Badge> {
    if row.busy.as_ref().is_some_and(|busy| busy.op == "restack") {
        return Some(badge(glyphs::RESTACK, theme::ACCENT));
    }
    if row.git.rebasing || !row.git.conflict_files.is_empty() {
        return Some(badge(glyphs::RESTACK, theme::WARN));
    }
    if row
        .git
        .base_conflicts
        .as_ref()
        .is_some_and(|files| !files.is_empty())
    {
        // Only an agent at work on it now is resolving it: one whose turn is
        // over, even with a background `wt wait` running, is not.
        if session_state.is_some_and(|state| {
            matches!(
                state.activity,
                wt_core::session_state::Activity::Working { .. }
            )
        }) {
            return Some(badge(glyphs::RESTACK, theme::WARN));
        }
        return Some(badge(glyphs::CONFLICT, theme::ERR));
    }
    None
}

/// A status as it was asserted: the dot the list drew for it at the time. A
/// gated assertion wears the warn circle-slash of a blocked row.
pub(crate) fn asserted_status_badge(state: WorkState, gated: bool) -> Badge {
    work_status_badge(Some(&WorkPresentation {
        effective_state: Some(state),
        blocked: gated,
        ..Default::default()
    }))
}

/// The same hues the automations overlay gives a recorded fire.
pub(crate) fn automation_outcome_color(outcome: AutomationOutcomeKind) -> Color {
    match outcome {
        AutomationOutcomeKind::Delivered => theme::OK,
        AutomationOutcomeKind::Unconfirmed => theme::WARN,
        AutomationOutcomeKind::Skipped => theme::FG_DIM,
        AutomationOutcomeKind::Failed => theme::ERR,
    }
}

/// What wt did about a met watch. A wake nothing proved delivered asks for
/// a look at the session.
pub(crate) fn watch_fired_badge(unconfirmed: bool) -> Badge {
    badge(
        glyphs::WATCH,
        if unconfirmed { theme::WARN } else { theme::OK },
    )
}

/// The glyph a recorded history event wears: whatever the board draws for
/// the same fact, built through the board's own helpers so the two cannot
/// drift. `None` for a kind this build does not know.
pub(crate) fn event_badge(event: &WorktreeEventKind, policy: &DisplayPolicy) -> Option<Badge> {
    use WorktreeEventKind as Event;
    let pr = |state: &str, draft: bool| {
        pr_state_badge(&PrPresentation {
            state: Some(state.into()),
            draft,
            ..Default::default()
        })
    };
    Some(match event {
        Event::Created { .. } => badge(glyphs::BRANCH, theme::ACCENT_ALT),
        Event::Status { to, blocked_on, .. } => asserted_status_badge(*to, blocked_on.is_some()),
        Event::StatusCleared { .. } => work_status_badge(None),
        Event::Pr { change, .. } => match change {
            PrChange::Opened | PrChange::ReadyForReview | PrChange::Reopened => pr("OPEN", false),
            PrChange::OpenedDraft | PrChange::BackToDraft => pr("OPEN", true),
            PrChange::Closed => pr("CLOSED", false),
            PrChange::Merged => pr("MERGED", false),
        },
        Event::Checks { state, .. } => check_badge(match state {
            ChecksChange::Failing => CheckState::Fail,
            ChecksChange::Passing => CheckState::Pass,
        })?,
        Event::Review { change, .. } => match change {
            ReviewChange::Findings { .. } => badge(review_bot_glyph(policy), theme::INFO),
            ReviewChange::Clean => badge(review_bot_glyph(policy), theme::OK),
            ReviewChange::ChangesRequested => review_state_badge(ReviewState::ChangesRequested)?,
            ReviewChange::Approved => review_state_badge(ReviewState::Approved)?,
        },
        Event::MergeQueue { change } => badge(
            glyphs::MERGE_QUEUE,
            match change {
                QueueChange::Queued => merge_queue_state("QUEUED").1,
                QueueChange::Left => theme::FG_DIM,
            },
        ),
        Event::Conflict { resolved: false } => badge(glyphs::CONFLICT, theme::ERR),
        Event::Conflict { resolved: true } => badge(glyphs::RESTACK, theme::OK),
        Event::Landed { on, .. } => badge(
            match on {
                LandedOn::Base => glyphs::MERGE,
                LandedOn::Production => glyphs::PRODUCTION,
            },
            theme::OK,
        ),
        Event::Automation { outcome, .. } => {
            badge(glyphs::AUTOMATION, automation_outcome_color(*outcome))
        }
        Event::Message { delivered, .. } => badge(
            glyphs::SEND,
            match delivered {
                Some(true) => theme::ACCENT,
                None => theme::WARN,
                Some(false) => theme::ERR,
            },
        ),
        Event::Skill { .. } => badge(glyphs::SKILL, theme::FG_BRIGHT),
        Event::Mark { .. } => badge(glyphs::NOTE, theme::FG_MID),
        Event::Restack { ok: true, .. } => busy_badge("restack"),
        Event::Restack { ok: false, .. } => badge(glyphs::RESTACK, theme::ERR),
        // A removal that discarded unlanded work is the one worth noticing.
        Event::Removed { landed, .. } => badge(
            glyphs::TRASH,
            if *landed { theme::FG_DIM } else { theme::WARN },
        ),
        Event::Watch {
            change: wt_core::WatchChange::Woken,
            unconfirmed: true,
            ..
        } => watch_fired_badge(true),
        Event::Watch { change, .. } => badge(
            glyphs::WATCH,
            match change {
                wt_core::WatchChange::Set => WAITING,
                wt_core::WatchChange::Cancelled => theme::FG_DIM,
                wt_core::WatchChange::Dropped => theme::WARN,
                wt_core::WatchChange::Held
                | wt_core::WatchChange::ClearedGate
                | wt_core::WatchChange::Woken
                | wt_core::WatchChange::Notified => theme::OK,
            },
        ),
        // The dots of the owed list: due, closed, waiting again, let go.
        Event::Owed { change, .. } => match change {
            wt_core::OwedChange::Due => badge(glyphs::DOT, theme::WARN),
            wt_core::OwedChange::Done => badge(glyphs::TASK_COMPLETE, theme::OK),
            wt_core::OwedChange::Again => badge(glyphs::DOT_OUTLINE, WAITING),
            wt_core::OwedChange::Dropped => badge(glyphs::TASK_CANCELLED, theme::FG_DIM),
        },
        Event::Unknown => return None,
    })
}

/// The hue of something wt waits on: quieter than the warn of a gate, which
/// asks for a person, and the same teal a polling session wears.
pub(crate) const WAITING: Color = theme::TEAL;

/// The bell a row wears while wt will tell the person something later.
/// Only watches that tell the person count: what the row itself waits for
/// is in its owed list. Teal while waiting; warn when a condition cannot be
/// read, since such a watch may never fire; green once every condition held
/// and delivery is under way, which it is not while automations are paused.
pub(crate) fn watch_badge(watches: &[WatchView]) -> Option<Badge> {
    let mut telling = watches
        .iter()
        .filter(|watch| watch.does(crate::WatchActionKind::Notify))
        .peekable();
    telling.peek()?;
    let unreadable = |watch: &WatchView| {
        watch
            .conditions
            .iter()
            .any(|cond| cond.state == WatchTruth::Unknown)
    };
    let (mut unknown, mut delivering) = (false, true);
    for watch in telling {
        unknown |= !watch.met && unreadable(watch);
        delivering &= watch.met && !watch.held;
    }
    let color = if unknown {
        theme::WARN
    } else if delivering {
        theme::OK
    } else {
        WAITING
    };
    Some(badge(glyphs::WATCH, color))
}

/// The one mark for what a row owes, and how many items are due: a filled
/// dot while something is due (red when anything is overdue), a hollow dim
/// dot while everything waits, warn when a condition it waits for cannot be
/// read. A gate only a person clears is the marker's slash already and
/// wears no mark here.
pub(crate) fn owes_badge(owes: &[OwedView]) -> Option<(Badge, usize)> {
    let overdue = owes.iter().any(|item| item.overdue);
    let due = owes.iter().filter(|item| item.due()).count();
    if due > 0 {
        let color = if overdue { theme::ERR } else { theme::WARN };
        return Some((badge(glyphs::DOT, color), due));
    }
    if !owes
        .iter()
        .any(|item| item.holds_cleanup() || !item.conditions.is_empty())
    {
        return None;
    }
    let color = if overdue {
        theme::ERR
    } else if owes.iter().any(OwedView::unreadable) {
        theme::WARN
    } else {
        theme::FG_DIM
    };
    Some((badge(glyphs::DOT_OUTLINE, color), 0))
}

fn shows(policy: &DisplayPolicy, slot: &str) -> bool {
    !policy.hidden_badges.iter().any(|hidden| hidden == slot)
}

/// One fixed-width cell group in the right-hand cluster.
#[derive(Clone)]
pub(crate) struct ClusterSlot {
    /// The slot's place in the fixed order, so a view that lines slots up
    /// in columns can give each kind its own.
    pub kind: u8,
    text: String,
    color: Color,
    width: usize,
    /// Leading cells drawn as dots: a list fills the empty cells between
    /// a row's glyphs ([`TailColumns::align`]).
    rule: usize,
}

/// The right-aligned badge cluster for a worktree row, in a fixed slot
/// order so a glyph's position means the same thing on every row: watch,
/// action, dirty, rebase, environment, session, review bot, human review, PR
/// or merge-queue position, checks.
pub(crate) fn cluster(row: &BoardRow, policy: &DisplayPolicy) -> Vec<ClusterSlot> {
    let mut slots = Vec::new();
    let dim = row.removal.is_some().then_some(theme::FG_DIM);
    let mut push = |kind: u8, glyph: &str, color: Color, width: usize| {
        slots.push(ClusterSlot {
            kind,
            text: glyph.to_owned(),
            color,
            width,
            rule: 0,
        });
    };
    let session = row_session_activity(row, policy);
    if shows(policy, "watch") {
        match owes_badge(&row.owes) {
            Some((mark, due)) if due > 1 => {
                let count = if due >= 10 {
                    "+".to_owned()
                } else {
                    due.to_string()
                };
                push(
                    0,
                    &format!("{} {count}", mark.glyph),
                    dim.unwrap_or(mark.color),
                    4,
                );
            }
            // A landed row's marker already wears its phase; saying it
            // again here would be one signal twice.
            Some((mark, _)) if row.owed_phase.is_none() => {
                push(0, mark.glyph, dim.unwrap_or(mark.color), 2);
            }
            Some(_) | None => {}
        }
        if let Some(watch) = watch_badge(&row.watches) {
            push(1, watch.glyph, dim.unwrap_or(watch.color), 2);
        }
    }
    if row.action_running && shows(policy, "action") {
        push(2, glyphs::COMMENT, theme::OK, 2);
    }
    if is_dirty(row) && shows(policy, "dirty") {
        push(3, glyphs::PENCIL, dim.unwrap_or(theme::WARN), 2);
    }
    if shows(policy, "rebase")
        && let Some(rebase) = rebase_badge(row, session.as_ref().map(|(_, state)| state))
    {
        push(4, rebase.glyph, dim.unwrap_or(rebase.color), 2);
    }
    if row.environment_live && shows(policy, "deploy") {
        push(5, glyphs::BOLT, dim.unwrap_or(theme::WARN), 2);
    }
    if let Some((harness, state)) = session.as_ref().filter(|_| shows(policy, "session")) {
        push(6, harness_glyph(harness), session_color(harness, state), 2);
    }
    if let Some(pr) = row.pr.as_ref().filter(|pr| pr.number.is_some()) {
        if shows(policy, "review_bot")
            && let Some(bot) = review_bot_badge(pr, policy)
        {
            push(7, bot.glyph, dim.unwrap_or(bot.color), 2);
        }
        if shows(policy, "review")
            && pr.is_open()
            && !pr.draft
            && let Some(review) = review_badge(pr.review, policy)
        {
            push(8, review.glyph, dim.unwrap_or(review.color), 2);
        }
        if shows(policy, "pr") {
            if let Some(queue) = &pr.merge_queue {
                let position = if queue.position >= 10 {
                    "+".to_owned()
                } else {
                    queue.position.to_string()
                };
                push(
                    9,
                    &format!("{} {position}", glyphs::MERGE_QUEUE),
                    dim.unwrap_or(merge_queue_state(&queue.state).1),
                    4,
                );
            } else {
                let slot = pr_slot_badge(pr);
                push(9, slot.glyph, dim.unwrap_or(slot.color), 2);
            }
        }
        if shows(policy, "checks")
            && pr.is_open()
            && let Some(checks) = check_badge(pr.checks)
        {
            push(10, checks.glyph, dim.unwrap_or(checks.color), 2);
        }
    }
    slots
}

impl ClusterSlot {
    pub(crate) fn width(&self) -> usize {
        self.width
    }

    /// The slot padded to `cells`, for a view that gives each kind its own
    /// column.
    pub(crate) fn span(&self, cells: usize) -> Span<'static> {
        let pad = cells.saturating_sub(self.text.width());
        Span::styled(
            format!("{}{}", self.text, " ".repeat(pad)),
            Style::new().fg(self.color),
        )
    }
}

/// Whether the row's cluster shows the red conflict glyph: its branch will
/// not rebase cleanly onto its base. A rebase in progress wears the restack
/// glyph instead. Folded headers and section panes count from here so they
/// count exactly what the rows show.
pub(crate) fn shows_conflict(row: &BoardRow, policy: &DisplayPolicy) -> bool {
    rebase_glyph(row, policy) == Some(glyphs::CONFLICT)
}

/// Whether the row's cluster shows the restack glyph: a rebase or restack
/// in flight, or one that stopped on conflicts.
pub(crate) fn shows_rebasing(row: &BoardRow, policy: &DisplayPolicy) -> bool {
    rebase_glyph(row, policy) == Some(glyphs::RESTACK)
}

fn rebase_glyph(row: &BoardRow, policy: &DisplayPolicy) -> Option<&'static str> {
    if !shows(policy, "rebase") {
        return None;
    }
    let session = row_session_activity(row, policy);
    rebase_badge(row, session.as_ref().map(|(_, state)| state)).map(|badge| badge.glyph)
}

/// The cells the PR slot and the checks slot take in a list, the widest
/// any of its rows draws, so those glyphs stand in two columns at the
/// right edge however many other glyphs a row wears.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TailColumns {
    pr: usize,
    checks: usize,
}

impl TailColumns {
    pub(crate) fn of<'a>(
        rows: impl IntoIterator<Item = &'a BoardRow>,
        policy: &DisplayPolicy,
    ) -> Self {
        let mut columns = Self::default();
        for row in rows {
            for slot in cluster(row, policy) {
                match slot.kind {
                    9 => columns.pr = columns.pr.max(slot.width),
                    10 => columns.checks = columns.checks.max(slot.width),
                    _ => {}
                }
            }
        }
        columns
    }

    /// `slots` with the PR and checks slots widened, or held blank, to the
    /// list's columns. A row with no glyphs stays empty.
    pub(crate) fn align(self, slots: &[ClusterSlot]) -> Vec<ClusterSlot> {
        if slots.is_empty() {
            return Vec::new();
        }
        let mut aligned: Vec<ClusterSlot> =
            slots.iter().filter(|slot| slot.kind < 9).cloned().collect();
        for (kind, width) in [(9, self.pr), (10, self.checks)] {
            let slot = slots.iter().find(|slot| slot.kind == kind);
            if width == 0 {
                aligned.extend(slot.cloned());
                continue;
            }
            aligned.push(slot.map_or_else(
                || ClusterSlot {
                    kind,
                    text: String::new(),
                    color: theme::FG,
                    width,
                    rule: 0,
                },
                // Padded on the left, so a PR glyph stands beside its
                // checks however wide a merge-queue position makes the column.
                |slot| ClusterSlot {
                    text: format!(
                        "{}{}",
                        " ".repeat(width.saturating_sub(slot.width)),
                        slot.text
                    ),
                    width: width.max(slot.width),
                    ..slot.clone()
                },
            ));
        }
        // Empty cells right of the row's first glyph are dotted, so the row
        // reads as one group instead of glyphs either side of a gap. The
        // cell before a glyph stays blank, and nothing is drawn left of the
        // first glyph.
        let mut seen = false;
        for index in 0..aligned.len() {
            let lead = aligned[index].text.len() - aligned[index].text.trim_start().len();
            let held = aligned[index].text.trim().is_empty();
            if seen && held {
                let glyph_next = aligned
                    .get(index + 1)
                    .is_some_and(|next| !next.text.is_empty() && !next.text.starts_with(' '));
                let slot = &mut aligned[index];
                slot.rule = slot.width.saturating_sub(usize::from(glyph_next));
                slot.text = String::new();
            } else if seen && lead > 1 {
                let slot = &mut aligned[index];
                slot.rule = lead - 1;
                slot.text.drain(..lead - 1);
            }
            seen |= !held;
        }
        aligned
    }
}

/// Cells the cluster occupies including its two-cell lead gap; zero when
/// empty so a quiet row gives all its room to the title.
pub(crate) fn cluster_width(slots: &[ClusterSlot]) -> usize {
    match slots.iter().map(|slot| slot.width).sum::<usize>() {
        0 => 0,
        content => content + 2,
    }
}

/// Render cluster slots as spans, each padded to its slot width.
pub(crate) fn cluster_spans(
    slots: &[ClusterSlot],
    background: Option<Color>,
) -> Vec<Span<'static>> {
    if slots.is_empty() {
        return Vec::new();
    }
    let style = |color: Color| {
        let style = Style::new().fg(color);
        background.map_or(style, |bg| style.bg(bg))
    };
    let mut spans = vec![Span::styled("  ", style(theme::FG))];
    for slot in slots {
        if slot.rule > 0 {
            spans.push(Span::styled("·".repeat(slot.rule), style(theme::FG_DIM)));
        }
        let pad = slot.width.saturating_sub(slot.rule + slot.text.width());
        spans.push(Span::styled(
            format!("{}{}", slot.text, " ".repeat(pad)),
            style(slot.color),
        ));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GitPresentation, MergeQueueView, ReviewBotView};

    /// The one prefix: the glyph, a blank, the ID and one space, a blank ID
    /// the same width, and the glyph with two blanks where a pane draws no
    /// IDs. The cell after the glyph is always a plain space, the one
    /// character after which Ghostty draws a Nerd Font icon full size. Its
    /// glyph keeps its own style apart from the ID's.
    #[test]
    fn a_prefix_is_the_glyph_a_blank_then_the_id() {
        use unicode_width::UnicodeWidthStr;
        let glyph = ratatui::style::Style::new().fg(theme::OK);
        let dim = ratatui::style::Style::new().fg(theme::FG_DIM);
        let id = wt_core::WorktreeId::parse("B4");
        let text = |spans: &[ratatui::text::Span<'_>]| -> String {
            spans.iter().map(|span| span.content.as_ref()).collect()
        };
        for (id, ids, said) in [
            (id, true, format!("{} B4 ", glyphs::DOT)),
            (None, true, format!("{}    ", glyphs::DOT)),
            (id, false, format!("{}  ", glyphs::DOT)),
            (None, false, format!("{}  ", glyphs::DOT)),
        ] {
            let spans = prefix(glyphs::DOT, glyph, id, ids, dim);
            assert_eq!(text(&spans), said);
            assert_eq!(said.width(), prefix_cells(ids));
            assert_eq!(spans[0].content, glyphs::DOT);
            assert_eq!(spans[0].style, glyph);
            assert_eq!(spans[1].style, dim);
        }
    }

    #[test]
    fn a_babysat_rows_marker_is_a_baby_carriage_in_its_status_colour() {
        let policy = DisplayPolicy::default();
        let with_pr = |state: &str, babysat: bool| BoardRow {
            babysat,
            pr: Some(PrPresentation {
                number: Some(7),
                state: Some(state.into()),
                ..Default::default()
            }),
            ..row()
        };
        // The PR slot draws as it would without the record.
        let slot = |row: &BoardRow| {
            cluster(row, &policy)
                .into_iter()
                .find(|slot| slot.kind == 9)
                .map(|slot| (slot.text, slot.color))
        };
        assert_eq!(
            slot(&with_pr("OPEN", true)),
            Some((glyphs::PR_OPEN.into(), theme::ACCENT_ALT))
        );
        assert_eq!(
            slot(&BoardRow {
                babysat: true,
                ..row()
            }),
            None
        );
        // The marker takes the carriage and keeps the colour each status
        // would have given it.
        for state in [
            WorkState::Working,
            WorkState::Review,
            WorkState::Ready,
            WorkState::NeedsHuman,
        ] {
            let status = |babysat: bool| BoardRow {
                work: Some(WorkPresentation {
                    effective_state: Some(state),
                    ..Default::default()
                }),
                ..with_pr("OPEN", babysat)
            };
            let plain = marker(&status(false), &policy);
            let babysat = marker(&status(true), &policy);
            assert_ne!(plain.glyph, glyphs::BABY, "{state:?}");
            assert_eq!(babysat.glyph, glyphs::BABY, "{state:?}");
            assert_eq!(babysat.color, plain.color, "{state:?}");
        }
        // Before the agent opens the PR, too.
        assert_eq!(
            marker(
                &BoardRow {
                    babysat: true,
                    ..row()
                },
                &policy
            )
            .glyph,
            glyphs::BABY
        );
        // Merged, closed or landed, the row draws as before though the
        // record has not been cleared yet.
        for state in ["MERGED", "CLOSED"] {
            assert_eq!(
                marker(&with_pr(state, true), &policy),
                marker(&with_pr(state, false), &policy),
                "{state}"
            );
        }
        let mut landed = with_pr("OPEN", true);
        landed.git.landed_on = Some(LandingKind::Base);
        let mut plain_landed = landed.clone();
        plain_landed.babysat = false;
        assert_eq!(marker(&landed, &policy), marker(&plain_landed, &policy));
        // One cell like every other marker glyph, so the ID column after it
        // stays in line.
        assert_eq!(glyphs::BABY.width(), 1);
        assert_eq!(marker(&row(), &policy).glyph.width(), 1);
    }

    #[test]
    fn a_failed_removal_wears_one_glyph_in_the_list_and_the_git_line() {
        let failed = BoardRow {
            removal: Some(crate::RemovalView {
                error: Some("denied".into()),
                ..Default::default()
            }),
            ..row()
        };
        let (verb, text) = status_verb(&failed);
        assert_eq!(Some(verb), loud_status_badge(&failed));
        assert_eq!(text, "removal failed");
    }

    #[test]
    fn tracker_statuses_map_to_one_badge_per_meaning() {
        let glyph_color = |status: &str| {
            let badge = issue_status_badge(status);
            (badge.glyph, badge.color)
        };
        for status in ["Done", "Released", "Merged", "Closed"] {
            assert_eq!(glyph_color(status), (glyphs::TASK_COMPLETE, theme::OK));
        }
        for status in ["Cancelled", "Duplicate", "Won't do"] {
            assert_eq!(glyph_color(status), (glyphs::TASK_CANCELLED, theme::FG_DIM));
        }
        assert_eq!(glyph_color("In Review"), (glyphs::HALF_CIRCLE, theme::INFO));
        assert_eq!(
            glyph_color("In Progress"),
            (glyphs::DOT_CIRCLE, theme::WARN)
        );
        assert_eq!(glyph_color("Blocked"), (glyphs::SLASH, theme::ERR));
        assert_eq!(glyph_color("Backlog"), (glyphs::DOT_OUTLINE, theme::FG_DIM));
        assert_eq!(glyph_color(""), (glyphs::DOT_OUTLINE, theme::FG_DIM));
    }

    /// Empty cells right of a row's first glyph are dotted, with a blank
    /// before the next glyph; cells left of the first glyph stay empty.
    #[test]
    fn held_columns_right_of_the_first_glyph_are_dotted() {
        let slot = |kind: u8| ClusterSlot {
            kind,
            text: "x".into(),
            color: theme::FG,
            width: 2,
            rule: 0,
        };
        let columns = TailColumns { pr: 4, checks: 2 };
        let shape = |slots: &[ClusterSlot]| -> Vec<(usize, String)> {
            columns
                .align(slots)
                .into_iter()
                .map(|slot| (slot.rule, slot.text))
                .collect()
        };
        let text = |text: &str| text.to_owned();
        assert_eq!(
            shape(&[slot(2)]),
            [(0, text("x")), (4, text("")), (2, text(""))],
            "dotted to the edge"
        );
        assert_eq!(
            shape(&[slot(2), slot(9)]),
            [(0, text("x")), (1, text(" x")), (2, text(""))]
        );
        assert_eq!(
            shape(&[slot(2), slot(10)]),
            [(0, text("x")), (3, text("")), (0, text("x"))],
            "a blank before the checks glyph"
        );
        assert_eq!(
            shape(&[slot(10)]),
            [(0, text("")), (0, text("x"))],
            "nothing left of the first glyph"
        );
        assert_eq!(shape(&[slot(9)]), [(0, text("  x")), (2, text(""))]);
    }

    fn row() -> BoardRow {
        BoardRow {
            key: "one".into(),
            git: GitPresentation {
                tracked_changes: Some(0),
                untracked_files: Some(0),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn work(state: WorkState) -> WorkPresentation {
        WorkPresentation {
            effective_state: Some(state),
            ..Default::default()
        }
    }

    #[test]
    fn physical_codex_slot_shows_glyph_without_attributing_an_old_transcript() {
        let mut row = row();
        let policy = DisplayPolicy {
            primary_harness: "Codex".into(),
            ..Default::default()
        };
        row.live_sessions.push(crate::LiveSlotView {
            harness: "Codex".into(),
            state: "working".into(),
        });
        row.sessions.push(SessionView {
            harness: "Codex".into(),
            id: "old-thread".into(),
            state: "asking".into(),
            live: false,
            ..Default::default()
        });
        assert!(active_session(&row, &policy).is_none());
        let activity = |row: &BoardRow| {
            row_session_activity(row, &policy)
                .map(|(harness, state)| (harness.to_owned(), state.list_state()))
        };
        use wt_core::session_state::ListState;
        assert_eq!(
            activity(&row),
            Some(("Codex".to_owned(), ListState::Working))
        );
        assert!(
            cluster(&row, &policy)
                .iter()
                .any(|slot| slot.text == glyphs::CODEX
                    && slot.color == session_state_color("Codex", "working"))
        );
        row.live_sessions[0].state = "unknown".into();
        row.sessions.push(SessionView {
            harness: "Claude".into(),
            live: true,
            state: "asking".into(),
            ..Default::default()
        });
        assert_eq!(
            activity(&row),
            Some(("Codex".to_owned(), ListState::Unknown)),
            "another harness cannot supply the primary slot's state"
        );
        row.sessions[0].live = true;
        assert_eq!(
            activity(&row),
            Some(("Codex".to_owned(), ListState::AwaitingUser))
        );
    }

    #[test]
    fn work_dot_follows_state_color_staleness_gate_and_overdue() {
        assert_eq!(
            work_status_badge(None),
            badge(glyphs::DOT_OUTLINE, theme::FG_DIM)
        );
        assert_eq!(
            work_status_badge(Some(&work(WorkState::Ready))),
            badge(glyphs::DOT, theme::OK)
        );
        let stale = WorkPresentation {
            stale: Some(true),
            ..work(WorkState::Ready)
        };
        assert_eq!(
            work_status_badge(Some(&stale)),
            badge(glyphs::DOT_OUTLINE, theme::OK)
        );
        let gated = WorkPresentation {
            blocked: true,
            ..work(WorkState::Ready)
        };
        assert_eq!(
            work_status_badge(Some(&gated)),
            badge(glyphs::SLASH, theme::WARN)
        );
        assert_eq!(
            work_status_badge(Some(&work(WorkState::Verified))).glyph,
            glyphs::MERGE
        );
    }

    #[test]
    fn a_stamped_rows_circle_is_a_star_that_goes_hollow_when_the_head_moves() {
        let policy = DisplayPolicy::default();
        let stamped_work = |state: WorkState| {
            let mut work = work(state);
            let mut record = wt_core::WorkStatusRecord::new(state, "t");
            record.extra.insert(
                wt_core::STAMP_KEY.into(),
                serde_json::json!({"skill": "fable-review", "sha": "abc", "at": "t"}),
            );
            work.record = Some(record);
            work
        };
        let mut row = row();
        row.work = Some(stamped_work(WorkState::Ready));
        row.git.head_sha = Some("abc".into());
        let ready = work_state_color(WorkState::Ready);
        assert_eq!(marker(&row, &policy), badge(glyphs::STAR, ready));
        // The stamp stays when the head moves; only its shape changes.
        row.git.head_sha = Some("def".into());
        assert_eq!(marker(&row, &policy), badge(glyphs::STAR_OUTLINE, ready));
        for glyph in [glyphs::STAR, glyphs::STAR_OUTLINE] {
            assert_eq!(glyph.width(), 1, "{glyph}");
        }

        // A gate, the hourglass and a landed row's own marker come first.
        row.work.as_mut().unwrap().blocked = true;
        assert_eq!(marker(&row, &policy).glyph, glyphs::SLASH);
        row.work.as_mut().unwrap().blocked = false;
        row.installing = true;
        assert_eq!(marker(&row, &policy), INITIALIZING);
        row.installing = false;
        row.git.landed_on = Some(LandingKind::Base);
        assert_eq!(marker(&row, &policy), badge(glyphs::MERGE, theme::OK));
        row.git.landed_on = None;
        row.work = Some(stamped_work(WorkState::Dropped));
        assert_eq!(marker(&row, &policy).glyph, glyphs::SLASH);
    }

    /// A landed row that asks for a person says so in red in every phase:
    /// landing answers no question, and cleanup keeps such a row.
    #[test]
    fn a_landed_row_that_asks_for_a_person_is_red_whatever_it_owes() {
        use wt_core::{OwedKind, OwedPhase, OwedState};
        let asks = work_state_color(WorkState::NeedsHuman);
        let production = DisplayPolicy {
            production: true,
            ..Default::default()
        };
        let mut landed = row();
        landed.work = Some(work(WorkState::NeedsHuman));
        for (phase, owes) in [
            (OwedPhase::Done, Vec::new()),
            (
                OwedPhase::Waiting,
                vec![OwedView::new(OwedKind::Check, OwedState::Waiting, "check")],
            ),
            (
                OwedPhase::Due,
                vec![OwedView::new(OwedKind::Step, OwedState::Due, "confirm")],
            ),
        ] {
            landed.owed_phase = Some(phase);
            landed.owes = owes;
            assert_eq!(LandedNeed::of(&landed), Some(LandedNeed::Human));
            // The shape still says where the change is.
            for (on, policy, glyph) in [
                (LandingKind::Base, DisplayPolicy::default(), glyphs::MERGE),
                (LandingKind::Base, production.clone(), glyphs::MERGE),
                (
                    LandingKind::Production,
                    production.clone(),
                    glyphs::PRODUCTION,
                ),
            ] {
                landed.git.landed_on = Some(on);
                assert_eq!(marker(&landed, &policy), badge(glyph, asks), "{phase:?}");
            }
        }
        // A session that waits on a person derives the same state.
        landed.work.as_mut().unwrap().derived = true;
        assert_eq!(marker(&landed, &production).color, asks);
        // Any other asserted state leaves the colour to what the row owes.
        for state in [WorkState::Ready, WorkState::Working, WorkState::Review] {
            landed.work = Some(work(state));
            assert_eq!(marker(&landed, &production).color, theme::WARN, "{state:?}");
        }
        // Outside the Landed block the asserted state speaks for itself.
        landed.owed_phase = None;
        assert_eq!(LandedNeed::of(&landed), None);
        // A row that ended with nothing to land keeps its own shape: quiet
        // when it owes nothing, in the need's colour while it owes.
        let mut ended = row();
        ended.work = Some(work(WorkState::Verified));
        ended.owed_phase = Some(OwedPhase::Done);
        assert_eq!(
            marker(&ended, &production),
            badge(glyphs::MERGE, theme::FG_DIM)
        );
        ended.owed_phase = Some(OwedPhase::Waiting);
        ended.owes = vec![OwedView::new(OwedKind::Step, OwedState::Waiting, "rerun")];
        assert_eq!(
            marker(&ended, &production),
            badge(glyphs::MERGE, LandedNeed::Waiting.color())
        );
        // On its way out a row recedes, whatever it asked.
        landed.owed_phase = Some(OwedPhase::Done);
        landed.work = Some(work(WorkState::NeedsHuman));
        landed.removal = Some(crate::RemovalView::default());
        assert_eq!(marker(&landed, &production).color, theme::FG_DIM);
    }

    #[test]
    fn a_landed_rows_marker_follows_what_it_owes_and_loud_git_state_otherwise() {
        use wt_core::{OwedKind, OwedPhase, OwedState};
        let policy = DisplayPolicy::default();
        let mut landed = row();
        landed.git.landed_on = Some(LandingKind::Base);
        landed.work = Some(work(WorkState::Ready));
        landed.owed_phase = Some(OwedPhase::Done);
        assert_eq!(marker(&landed, &policy), badge(glyphs::MERGE, theme::OK));
        // Something due keeps the landing's shape, in warn, whatever state
        // was asserted.
        landed.owes = vec![OwedView::new(OwedKind::Step, OwedState::Due, "confirm")];
        landed.owed_phase = Some(OwedPhase::Due);
        assert_eq!(marker(&landed, &policy), badge(glyphs::MERGE, theme::WARN));
        let production = DisplayPolicy {
            production: true,
            ..Default::default()
        };
        landed.git.landed_on = Some(LandingKind::Production);
        assert_eq!(
            marker(&landed, &production),
            badge(glyphs::PRODUCTION, theme::WARN)
        );
        // Everything it owes still waits: a calm hue of its own, not the
        // gray of a row with nothing to say.
        landed.owes = vec![OwedView::new(OwedKind::Check, OwedState::Waiting, "check")];
        landed.owed_phase = Some(OwedPhase::Waiting);
        let waits = LandedNeed::Waiting.color();
        assert_eq!(marker(&landed, &policy), badge(glyphs::MERGE, waits));
        assert_eq!(
            marker(&landed, &production),
            badge(glyphs::PRODUCTION, waits)
        );
        // Told apart from done at a glance, and from a row with no state.
        assert!(![theme::OK, theme::FG_DIM, WAITING].contains(&waits));
        // Overdue is one state: red, even while its deploy is awaited.
        landed.owes[0].overdue = true;
        landed.owes[0].awaiting_deploy = true;
        assert_eq!(marker(&landed, &policy), badge(glyphs::MERGE, theme::ERR));
        let mut busy = row();
        busy.busy = Some(crate::BusyView {
            op: "remove".into(),
            ..Default::default()
        });
        assert_eq!(marker(&busy, &policy), badge(glyphs::TRASH, theme::ERR));
        busy.removal = Some(crate::RemovalView::default());
        assert_eq!(marker(&busy, &policy).color, theme::FG_DIM);
        // A removal outranks a leftover install; other lock holders keep the rocket.
        let mut installing = row();
        installing.installing = true;
        assert_eq!(marker(&installing, &policy), INITIALIZING);
        assert_eq!(status_verb(&installing).1, "installing dependencies");
        installing.install_queued = true;
        assert_eq!(marker(&installing, &policy), INITIALIZING);
        assert_eq!(status_verb(&installing).1, "waiting to install");
        installing.install_queued = false;
        installing.busy = Some(crate::BusyView {
            op: "remove".into(),
            ..Default::default()
        });
        assert_eq!(
            marker(&installing, &policy),
            badge(glyphs::TRASH, theme::ERR)
        );
        installing.busy.as_mut().unwrap().op = "init".into();
        assert_eq!(
            marker(&installing, &policy),
            badge(glyphs::ROCKET, theme::ACCENT)
        );
    }

    #[test]
    fn cluster_keeps_slot_order_and_absence_as_signal() {
        let policy = DisplayPolicy {
            reviewers: true,
            primary_harness: "Claude".into(),
            ..Default::default()
        };
        let quiet = row();
        assert!(cluster(&quiet, &policy).is_empty());
        assert_eq!(cluster_width(&cluster(&quiet, &policy)), 0);

        let mut busy = row();
        busy.git.tracked_changes = Some(2);
        busy.git.base_conflicts = Some(vec!["a.rs".into()]);
        busy.environment_live = true;
        busy.sessions = vec![SessionView {
            harness: "Claude".into(),
            state: "idle".into(),
            live: true,
            ..Default::default()
        }];
        busy.pr = Some(PrPresentation {
            number: Some(7),
            state: Some("OPEN".into()),
            checks: CheckState::Fail,
            review: ReviewState::Approved,
            review_bot: Some(ReviewBotView {
                state: "clean".into(),
                stale: true,
                ..Default::default()
            }),
            merge_queue: Some(MergeQueueView {
                position: 12,
                state: "QUEUED".into(),
            }),
            ..Default::default()
        });
        let slots = cluster(&busy, &policy);
        let glyphs: Vec<_> = slots.iter().map(|slot| slot.text.as_str()).collect();
        assert_eq!(
            glyphs,
            [
                glyphs::PENCIL,
                glyphs::CONFLICT,
                glyphs::BOLT,
                glyphs::CLAUDE,
                glyphs::REVIEW_CHECKLIST,
                glyphs::THUMBS_UP,
                &format!("{} +", glyphs::MERGE_QUEUE),
                glyphs::CHECK_FAIL,
            ]
        );
        assert_eq!(slots[4].color, theme::WARN, "stale clean bot review warns");
        assert_eq!(cluster_width(&slots), 2 * 7 + 4 + 2);

        let hidden = DisplayPolicy {
            hidden_badges: vec!["dirty".into(), "pr".into()],
            ..policy.clone()
        };
        let hidden_glyphs: Vec<_> = cluster(&busy, &hidden)
            .into_iter()
            .map(|slot| slot.text)
            .collect();
        assert!(!hidden_glyphs.iter().any(|glyph| glyph == glyphs::PENCIL));
        assert!(
            !hidden_glyphs
                .iter()
                .any(|glyph| glyph.starts_with(glyphs::MERGE_QUEUE))
        );
    }

    fn waiting(state: WatchTruth, met: bool) -> WatchView {
        WatchView {
            id: "abc234".into(),
            by: "human".into(),
            conditions: vec![crate::WatchConditionView {
                key: "ready".into(),
                text: "ready".into(),
                state,
                ..Default::default()
            }],
            actions: vec![crate::WatchActionKind::Notify],
            met,
            ..Default::default()
        }
    }

    #[test]
    fn the_watch_slot_wears_one_owes_mark_and_the_bell_only_for_notifications() {
        use wt_core::{OwedKind, OwedState};
        let policy = DisplayPolicy::default();
        let shown = |row: &BoardRow| -> Vec<(String, Color)> {
            cluster(row, &policy)
                .iter()
                .map(|slot| (slot.text.clone(), slot.color))
                .collect()
        };
        let mut row = row();
        // A gate only a person clears is the marker's slash already.
        row.owes = vec![OwedView::new(OwedKind::Gate, OwedState::Waiting, "QA")];
        assert!(shown(&row).is_empty());
        // A wake is owed, not a notification: the hollow dot, no bell.
        let mut step = OwedView::new(OwedKind::Step, OwedState::Waiting, "rerun");
        step.id = Some("wake33".into());
        row.owes.push(step.clone());
        row.watches = vec![WatchView {
            id: "wake33".into(),
            actions: vec![crate::WatchActionKind::Wake],
            ..Default::default()
        }];
        assert_eq!(
            shown(&row),
            [(glyphs::DOT_OUTLINE.to_owned(), theme::FG_DIM)]
        );
        // What it waits for cannot be read: it may never come due.
        row.owes[1].conditions = vec![crate::WatchConditionView {
            state: WatchTruth::Unknown,
            ..Default::default()
        }];
        assert_eq!(shown(&row)[0].1, theme::WARN);
        // One thing due is a dot; several are counted; overdue is red.
        row.owes = vec![OwedView::new(OwedKind::Step, OwedState::Due, "confirm")];
        assert_eq!(shown(&row), [(glyphs::DOT.to_owned(), theme::WARN)]);
        row.owes
            .push(OwedView::new(OwedKind::Check, OwedState::Due, "check"));
        row.owes.push(step);
        assert_eq!(shown(&row), [(format!("{} 2", glyphs::DOT), theme::WARN)]);
        row.owes[1].overdue = true;
        assert_eq!(shown(&row)[0].1, theme::ERR);
        // A notification rides beside the mark, and both hide together.
        row.watches.push(waiting(WatchTruth::NotYet, false));
        assert_eq!(
            shown(&row)[1],
            (glyphs::WATCH.to_owned(), WAITING),
            "{:?}",
            shown(&row)
        );
        let hidden = DisplayPolicy {
            hidden_badges: vec!["watch".into()],
            ..Default::default()
        };
        assert!(cluster(&row, &hidden).is_empty());
        // Once landed the marker on the left carries the phase: the mark
        // stays only as the count of several things due.
        row.watches.clear();
        row.owed_phase = Some(wt_core::OwedPhase::Due);
        assert_eq!(shown(&row), [(format!("{} 2", glyphs::DOT), theme::ERR)]);
        row.owes.truncate(1);
        assert!(shown(&row).is_empty());
        row.owes = vec![OwedView::new(OwedKind::Step, OwedState::Waiting, "rerun")];
        row.owes[0].conditions = vec![crate::WatchConditionView::default()];
        row.owed_phase = Some(wt_core::OwedPhase::Waiting);
        assert!(shown(&row).is_empty());
        row.owed_phase = None;
        assert_eq!(shown(&row).len(), 1);
    }

    #[test]
    fn a_waiting_row_wears_the_bell_first_and_its_color_says_how_it_stands() {
        let policy = DisplayPolicy::default();
        let mut row = row();
        row.git.tracked_changes = Some(1);
        assert_eq!(watch_badge(&row.watches), None);
        row.watches = vec![waiting(WatchTruth::NotYet, false)];
        let slots = cluster(&row, &policy);
        let shown: Vec<_> = slots
            .iter()
            .map(|slot| (slot.text.as_str(), slot.color))
            .collect();
        assert_eq!(
            shown,
            [(glyphs::WATCH, WAITING), (glyphs::PENCIL, theme::WARN)]
        );
        // Not the gate's hue: a gate asks for a person, a watch does not.
        assert_ne!(WAITING, theme::WARN);
        for (watches, color) in [
            (
                vec![
                    waiting(WatchTruth::Holds, false),
                    waiting(WatchTruth::Unknown, false),
                ],
                theme::WARN,
            ),
            (vec![waiting(WatchTruth::Holds, true)], theme::OK),
            // Met, but automations are paused: nothing is being delivered.
            (
                vec![WatchView {
                    held: true,
                    ..waiting(WatchTruth::Holds, true)
                }],
                WAITING,
            ),
            (
                vec![
                    waiting(WatchTruth::Holds, true),
                    waiting(WatchTruth::NotYet, false),
                ],
                WAITING,
            ),
        ] {
            assert_eq!(watch_badge(&watches), Some(badge(glyphs::WATCH, color)));
        }
        row.removal = Some(crate::RemovalView::default());
        assert_eq!(cluster(&row, &policy)[0].color, theme::FG_DIM);
        let hidden = DisplayPolicy {
            hidden_badges: vec!["watch".into()],
            ..Default::default()
        };
        let shown: Vec<_> = cluster(&row, &hidden)
            .into_iter()
            .map(|slot| slot.text)
            .collect();
        assert_eq!(shown, [glyphs::PENCIL]);
    }

    #[test]
    fn a_folded_tally_counts_markers_and_never_the_watch_bell() {
        let policy = DisplayPolicy::default();
        let mut waiting_row = row();
        waiting_row.work = Some(work(WorkState::Ready));
        let plain = waiting_row.clone();
        waiting_row.watches = vec![waiting(WatchTruth::Unknown, false)];
        assert_eq!(
            marker_tally(&[&waiting_row], &policy),
            marker_tally(&[&plain], &policy)
        );
        assert_eq!(marker(&waiting_row, &policy), marker(&plain, &policy));
    }

    #[test]
    fn engaged_session_turns_a_base_conflict_into_resolving() {
        let mut conflicted = row();
        conflicted.git.base_conflicts = Some(vec!["a.rs".into()]);
        assert_eq!(
            rebase_badge(&conflicted, None),
            Some(badge(glyphs::CONFLICT, theme::ERR))
        );
        let state = |word| crate::session_state::legacy(Some(word), true, true, 0);
        assert_eq!(
            rebase_badge(&conflicted, Some(&state("working"))),
            Some(badge(glyphs::RESTACK, theme::WARN))
        );
        // A compaction is the agent at work, as before it had its own word.
        let mut compacting = state("working");
        compacting.activity = wt_core::session_state::Activity::Working {
            work: wt_core::session_state::WorkKind::Compacting,
        };
        assert_eq!(
            rebase_badge(&conflicted, Some(&compacting)),
            Some(badge(glyphs::RESTACK, theme::WARN))
        );
        // A turn that is over, with a background `wt wait` or at a prompt, is
        // not resolving it.
        for quiet in ["waiting", "idle", "polling", "asking"] {
            assert_eq!(
                rebase_badge(&conflicted, Some(&state(quiet))),
                Some(badge(glyphs::CONFLICT, theme::ERR)),
                "{quiet}"
            );
        }
    }

    #[test]
    fn history_events_wear_the_boards_badge_for_the_same_fact() {
        use wt_core::WorktreeEventKind as Event;
        let policy = DisplayPolicy::default();
        let event = |event: Event| event_badge(&event, &policy);
        for state in [WorkState::Ready, WorkState::Review, WorkState::Dropped] {
            assert_eq!(
                asserted_status_badge(state, false),
                work_status_badge(Some(&work(state)))
            );
        }
        let gated = WorkPresentation {
            blocked: true,
            ..work(WorkState::Ready)
        };
        assert_eq!(
            asserted_status_badge(WorkState::Ready, true),
            work_status_badge(Some(&gated))
        );
        assert_eq!(
            event(Event::StatusCleared {
                from: None,
                by: None
            }),
            Some(work_status_badge(None))
        );
        let checks = |state| Event::Checks {
            state,
            failed: Vec::new(),
        };
        assert_eq!(
            event(checks(ChecksChange::Failing)),
            check_badge(CheckState::Fail)
        );
        assert_eq!(
            event(checks(ChecksChange::Passing)),
            check_badge(CheckState::Pass)
        );
        let pr = |state: &str, draft: bool| {
            Some(pr_state_badge(&PrPresentation {
                state: Some(state.into()),
                draft,
                ..Default::default()
            }))
        };
        for (change, expected) in [
            (PrChange::Opened, pr("OPEN", false)),
            (PrChange::OpenedDraft, pr("OPEN", true)),
            (PrChange::Merged, pr("MERGED", false)),
            (PrChange::Closed, pr("CLOSED", false)),
        ] {
            assert_eq!(event(Event::Pr { number: 1, change }), expected);
        }
        let reviewers = DisplayPolicy {
            reviewers: true,
            ..Default::default()
        };
        let review = |change| Event::Review {
            reviewer: None,
            change,
        };
        assert_eq!(
            event(review(ReviewChange::Approved)),
            review_badge(ReviewState::Approved, &reviewers)
        );
        assert_eq!(
            event(review(ReviewChange::ChangesRequested)),
            review_badge(ReviewState::ChangesRequested, &reviewers)
        );
        let bot = |state: &str| {
            review_bot_badge(
                &PrPresentation {
                    state: Some("OPEN".into()),
                    review_bot: Some(ReviewBotView {
                        state: state.into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                &policy,
            )
        };
        assert_eq!(
            event(review(ReviewChange::Findings { count: 2 })),
            bot("unresolved")
        );
        assert_eq!(event(review(ReviewChange::Clean)), bot("clean"));
        let mut conflicted = row();
        conflicted.git.base_conflicts = Some(vec!["a.rs".into()]);
        assert_eq!(
            event(Event::Conflict { resolved: false }),
            rebase_badge(&conflicted, None)
        );
        let mut landed = row();
        landed.git.landed_on = Some(LandingKind::Base);
        assert_eq!(
            event(Event::Landed {
                on: LandedOn::Base,
                head: None,
                landed_at_ms: None,
            }),
            loud_status_badge(&landed)
        );
        assert_eq!(
            event(Event::Landed {
                on: LandedOn::Production,
                head: None,
                landed_at_ms: None,
            }),
            Some(badge(glyphs::PRODUCTION, theme::OK))
        );
        assert_eq!(
            event(Event::Removed {
                landed: true,
                by: None
            })
            .map(|badge| badge.glyph),
            Some(glyphs::TRASH)
        );
        let watch_event = |change, unconfirmed| {
            event(Event::Watch {
                id: None,
                change,
                what: "merged".into(),
                by: None,
                reason: None,
                then: Vec::new(),
                unconfirmed,
            })
        };
        let watch = |change| watch_event(change, false);
        assert_eq!(
            watch_event(wt_core::WatchChange::Woken, true),
            Some(badge(glyphs::WATCH, theme::WARN))
        );
        assert_eq!(
            watch(wt_core::WatchChange::Woken),
            Some(watch_fired_badge(false))
        );
        assert_eq!(
            watch(wt_core::WatchChange::Set),
            watch_badge(&[waiting(WatchTruth::NotYet, false)])
        );
        assert_eq!(
            watch(wt_core::WatchChange::Notified),
            watch_badge(&[waiting(WatchTruth::Holds, true)])
        );
        assert_eq!(
            watch(wt_core::WatchChange::Dropped),
            Some(badge(glyphs::WATCH, theme::WARN))
        );
        assert_eq!(
            watch(wt_core::WatchChange::Cancelled),
            Some(badge(glyphs::WATCH, theme::FG_DIM))
        );
        assert_eq!(event(Event::Unknown), None);
    }

    #[test]
    fn armed_open_pr_takes_the_merge_queue_icon_in_the_list_only() {
        let pr = PrPresentation {
            number: Some(1),
            state: Some("OPEN".into()),
            auto_merge_armed: true,
            ..Default::default()
        };
        assert_eq!(pr_slot_badge(&pr).glyph, glyphs::MERGE_QUEUE);
        assert_eq!(pr_state_badge(&pr).glyph, glyphs::PR_OPEN);
    }

    /// One hue per list state, the decided palette, for every harness: only
    /// working and finished wear the harness's own pair.
    #[test]
    fn each_session_state_wears_its_palette_colour_for_every_harness() {
        use wt_core::session_state::ListState;
        for (harness, active, brand) in [
            ("Claude", theme::ACCENT, theme::CLAUDE),
            ("Codex", theme::CODEX_ALT, theme::CODEX),
            ("Pi", theme::PI_ALT, theme::PI),
            ("OpenCode", theme::OPENCODE_ALT, theme::OPENCODE),
        ] {
            for (state, meaning) in crate::session_state::legend() {
                let expected = match state.list_state() {
                    ListState::Working => active,
                    ListState::Compacting => theme::SESSION_COMPACTING,
                    ListState::Finished => brand,
                    ListState::AwaitingUser => theme::SESSION_NEEDS,
                    ListState::Pending => theme::SESSION_PENDING,
                    ListState::Errored => theme::SESSION_ERRORED,
                    ListState::Starting | ListState::Unknown => theme::SESSION_UNKNOWN,
                    ListState::Exited { mid_turn: true } => theme::ERR,
                    ListState::Exited { mid_turn: false } => theme::SESSION_EXITED,
                };
                assert_eq!(
                    session_color(harness, &state),
                    expected,
                    "{harness}: {meaning}"
                );
            }
        }
        // Claude Code's `shell` is background work after the turn: teal, the
        // colour of what will wake by itself.
        assert_eq!(
            session_state_color("Claude", "polling"),
            theme::SESSION_PENDING
        );
        // Starting reads as not known yet, as unknown does.
        let starting = |activity| wt_core::SessionState {
            activity,
            ..crate::session_state::legacy(Some("waiting"), true, true, 0)
        };
        assert_eq!(
            session_color(
                "Claude",
                &starting(wt_core::session_state::Activity::Starting)
            ),
            theme::SESSION_UNKNOWN
        );
        // A finished turn that may still have work pending is not "your
        // turn": it is not known.
        let hookless = wt_core::SessionState {
            pending: wt_core::session_state::Pending::Unknown {
                why: wt_core::session_state::PendingUnknown::NoHooks,
            },
            ..crate::session_state::legacy(Some("waiting"), true, true, 0)
        };
        assert_eq!(session_color("Claude", &hookless), theme::SESSION_UNKNOWN);
    }

    /// Every pair of session colours, with each harness's working and
    /// finished colours, is at least 25 apart (CIE76 on the theme's
    /// background), so one glyph's colour names its state, and the not-known
    /// colour is as far from body and dim text.
    #[test]
    fn session_colours_are_far_enough_apart() {
        fn lab(color: Color) -> [f64; 3] {
            let Color::Rgb(r, g, b) = color else {
                panic!("{color:?}")
            };
            let lin = |c: u8| {
                let c = f64::from(c) / 255.0;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            let (r, g, b) = (lin(r), lin(g), lin(b));
            let x = (r * 0.4124 + g * 0.3576 + b * 0.1805) / 0.95047;
            let y = r * 0.2126 + g * 0.7152 + b * 0.0722;
            let z = (r * 0.0193 + g * 0.1192 + b * 0.9505) / 1.08883;
            let f = |v: f64| {
                if v > 0.008856 {
                    v.cbrt()
                } else {
                    7.787 * v + 16.0 / 116.0
                }
            };
            [
                116.0 * f(y) - 16.0,
                500.0 * (f(x) - f(y)),
                200.0 * (f(y) - f(z)),
            ]
        }
        let delta = |a: Color, b: Color| {
            let (a, b) = (lab(a), lab(b));
            ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
        };
        for harness in ["Claude", "Codex", "Pi", "OpenCode"] {
            let mut colours: Vec<Color> = crate::session_state::legend()
                .iter()
                .map(|(state, _)| session_color(harness, state))
                .collect();
            colours.dedup();
            for (index, a) in colours.iter().enumerate() {
                for b in &colours[index + 1..] {
                    assert!(
                        delta(*a, *b) >= 25.0,
                        "{harness}: {a:?} {b:?} {}",
                        delta(*a, *b)
                    );
                }
                assert!(
                    delta(*a, theme::BG) >= 34.5,
                    "{harness}: {a:?} on the background"
                );
            }
        }
        // An unknown glyph must not read as plain body or dim text.
        for text in [theme::FG, theme::FG_DIM] {
            let distance = delta(theme::SESSION_UNKNOWN, text);
            assert!(distance >= 25.0, "unknown vs {text:?}: {distance}");
        }
    }

    /// A session that went away abnormally keeps a glyph in the list: dim
    /// when its slot keeps a dead pane, red when it went away mid-turn. One
    /// that is simply gone draws nothing.
    #[test]
    fn an_abnormally_gone_session_still_draws_its_glyph() {
        use wt_core::session_state::{Activity, Pending, StateSource};
        let exited = |mid_turn, retained| SessionView {
            harness: "Claude".into(),
            live: false,
            slot_retained: retained,
            session_state: Some(wt_core::SessionState {
                activity: Activity::Exited { mid_turn },
                pending: Pending::NONE,
                attention: Default::default(),
                source: StateSource::Process,
                as_of: None,
            }),
            ..Default::default()
        };
        let policy = DisplayPolicy::default();
        let glyph = |session: SessionView| {
            let mut row = row();
            row.sessions = vec![session];
            cluster(&row, &policy)
                .into_iter()
                .find(|slot| slot.text == glyphs::CLAUDE)
                .map(|slot| slot.color)
        };
        assert_eq!(glyph(exited(false, true)), Some(theme::SESSION_EXITED));
        assert_eq!(glyph(exited(true, false)), Some(theme::ERR));
        assert_eq!(glyph(exited(false, false)), None, "closed cleanly");
    }
}
