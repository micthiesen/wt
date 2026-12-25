use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

/// Requests cross the input boundary as data. The controller owns execution,
/// persistence and refresh; the terminal never waits for an action to finish.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiAction {
    /// Captured by a host chooser or a host-owned modal. Selection changes
    /// cannot redirect its later confirmation to a different machine.
    OnHost {
        host: Option<String>,
        action: Box<UiAction>,
    },
    PrepareCreate {
        initial: String,
        #[serde(default)]
        placement: Option<CreatePlacement>,
    },
    ResolveCreation {
        input: String,
    },
    CreateResolved {
        plan: CreatePlan,
    },
    PrepareHardRefresh,
    HardRefresh,
    SetAttentionSeen {
        at_ms: u64,
    },
    ToggleAutomations {
        key: Option<String>,
        /// Whether the board showed automations paused (for the row, or
        /// globally without a key). A mismatch with the stored state refuses
        /// the toggle instead of flipping it the other way.
        #[serde(default)]
        seen: Option<Seen<bool>>,
    },
    CancelAutomations,
    /// The automations overlay's `r`: what to do with a routine.
    PrepareRoutines,
    SetRoutine {
        id: String,
        change: RoutineChange,
        seen: Option<Seen<RoutineSeen>>,
    },
    SetHistoryActive {
        active: bool,
    },
    SetPerf {
        active: bool,
        continuous: bool,
        refresh: bool,
    },
    PrepareRestoreRemoved {
        key: String,
    },
    RestoreRemoved {
        key: String,
        removed_at: String,
        branch: String,
    },
    ToggleRemovedAutomations {
        key: String,
        /// Whether the history row showed automations paused; a mismatch
        /// refuses the toggle instead of flipping it the other way.
        #[serde(default)]
        seen: Option<Seen<bool>>,
    },
    OpenLink {
        url: String,
    },
    /// Open a special slot's checkout (`O` = main clone, slot palette `z`)
    /// in the editor. Always on this machine.
    OpenSlotEditor {
        target: SessionTarget,
    },
    /// Perf overlay `i`: send the shown snapshot to the wt-source session
    /// as an investigation prompt, then enter that session.
    PerfInvestigate {
        report: Vec<String>,
    },
    Restack {
        key: String,
    },
    PrepareGithub {
        key: String,
        ship: bool,
    },
    GithubMarkReady {
        key: String,
        #[serde(default)]
        pin: Option<PrPin>,
    },
    GithubSetAutoMerge {
        key: String,
        enable: bool,
        #[serde(default)]
        pin: Option<PrPin>,
    },
    GithubShip {
        key: String,
        #[serde(default)]
        pin: Option<PrPin>,
    },
    GithubFailedChecks {
        key: String,
    },
    KillAction {
        action_key: String,
        run_id: String,
    },
    /// Open a palette. Built from the board for every surface.
    PrepareActions {
        surface: ActionSurface,
    },
    /// The row palette's dev-server log: live terminal output only the
    /// owning host can read.
    PrepareDevLogs {
        key: String,
    },
    /// Run wt's own CLI with `args` (the program name left out) in the
    /// checkout of `key`, or the main clone without one. Its output fills
    /// the panel the board opened for it.
    RunCommand {
        #[serde(default)]
        key: Option<String>,
        args: Vec<String>,
    },
    RunAction {
        surface: ActionSurface,
        id: String,
        arg: Option<String>,
        extras: String,
        /// What the palette showed for the surface's row. A commit without
        /// one (an internal send) asserts nothing about the view.
        #[serde(default)]
        seen: Option<Seen<crate::ActionSeen>>,
    },
    FoldSection {
        key: String,
        folded: bool,
    },
    /// `w` on the board: how long to set these rows aside for.
    PrepareSetAside {
        keys: Vec<String>,
    },
    /// Set rows aside for later, or bring them back (`None`). The menu
    /// showed rows on the board, so a host that finds one of them set aside
    /// already refuses the request.
    SetLater {
        keys: Vec<String>,
        aside: Option<wt_core::SetAside>,
    },
    PrepareSection {
        key: String,
    },
    MoveSection {
        key: String,
        section: Option<String>,
        /// The section the row showed (`None` = Inbox). A mismatch with the
        /// stored placement refuses the move.
        #[serde(default)]
        seen: Option<Seen<Option<String>>>,
    },
    /// J or K: move the row's unit, or the section when `key` is `None`,
    /// one place. `step` is the move resolved against the board the person
    /// saw; the host stores exactly that, or refuses it as stale.
    Reorder {
        key: Option<String>,
        section: String,
        down: bool,
        step: crate::ReorderStep,
    },
    RenameSection {
        old: String,
        new: String,
    },
    /// Open the confirmation for deleting a section that still has rows.
    PrepareDeleteSection {
        section: String,
    },
    /// Delete a named section, moving its rows to the Inbox. `seen` is the
    /// live rows the user saw in it; the host refuses a section that changed.
    DeleteSection {
        section: String,
        seen: Seen<Vec<String>>,
    },
    CyclePrimary,
    SetTitle {
        key: String,
        title: String,
    },
    Copy {
        value: String,
        label: String,
    },
    Create {
        input: String,
        #[serde(default)]
        placement: Option<CreatePlacement>,
    },
    OpenEditor {
        key: String,
    },
    PrepareRemove {
        key: String,
    },
    Remove {
        key: String,
        force: bool,
        /// The reviewed hazards. `None` for a board menu showing cached facts;
        /// the host then needs `seen` and plans the review itself.
        #[serde(default)]
        revision: Option<RemovalRevision>,
        /// The checkout a board menu showed. `None` with no `revision` is
        /// refused: a removal always names what its menu reviewed.
        #[serde(default)]
        seen: Option<Box<Seen<RemovalSeen>>>,
    },
    /// Forget a failed removal whose checkout Git no longer lists. Deletes
    /// its leftover directory only when empty, and no branch; the host
    /// refuses unless the record is still the failed job the menu showed.
    DismissFailedRemoval {
        key: String,
        seen: Seen<FailedRemovalSeen>,
    },
    CleanupTargets {
        targets: Vec<CleanupTarget>,
    },
    PrepareStatus {
        key: String,
    },
    SetStatus {
        key: String,
        state: Option<String>,
        note: Option<String>,
        /// `None` preserves the current obligation; `Some("")` clears it.
        verify_after_merge: Option<String>,
        /// Where the new steps are checked; required with non-empty steps.
        #[serde(default)]
        verify_in: Option<wt_core::VerifyStage>,
        /// The claim state the status menu showed.
        #[serde(default)]
        seen: Option<Seen<Option<StatusClaim>>>,
    },
    PrepareBase {
        key: String,
    },
    SetBase {
        key: String,
        base: Option<String>,
        /// The recorded base the fork base menu showed.
        #[serde(default)]
        seen: Option<Seen<Option<String>>>,
    },
    SetIssueOverride {
        key: String,
        issue_id: Option<String>,
    },
    /// Leave a note for the row's agent, handed over with its next prompt.
    AddNote {
        key: String,
        text: String,
    },
    /// The person's answer to the prompt they saw open in a session
    /// ([`Board::prompts`]). Only a key pressed on a board makes one: no
    /// command, automation or page may.
    AnswerPrompt {
        key: Option<String>,
        target: SessionTarget,
        seen: Seen<wt_core::prompt::PromptSeen>,
        answer: wt_core::prompt::PromptAnswer,
    },
    /// The person's answer to the ask of a needs-human status, sent to the
    /// row's agent as their message. `seen` is the ask they answered.
    AnswerAsk {
        key: String,
        seen: Seen<StatusClaim>,
        text: String,
    },
    /// Delete a waiting note, named by its id.
    DeleteNote {
        key: String,
        id: String,
    },
    OpenUrl {
        key: String,
        kind: UrlKind,
    },
    Session {
        key: Option<String>,
        target: SessionTarget,
    },
    PrepareSessions {
        key: Option<String>,
        target: SessionTarget,
    },
    /// Background read behind an open session picker: refresh tmux and saved
    /// conversation history so the picker rebuilds when discovery finishes.
    /// Shows no feedback and changes nothing.
    DiscoverSessions {
        key: Option<String>,
        target: SessionTarget,
    },
    /// Background read behind a pull-request key the board answered with
    /// "no PR": ask the row's host to read that branch from GitHub again,
    /// and nothing else. Shows no feedback and changes nothing.
    ReadPullRequest {
        key: String,
    },
    SelectSession {
        selection: SessionSelection,
    },
    /// `; x`: kill a live session directly, or forget a dead Claude
    /// session's stored name. No confirmation, as in the TS picker.
    KillSession {
        selection: SessionSelection,
    },
    /// Shift+F12: list the visible harnesses for a worktree.
    PrepareHarnesses {
        key: String,
    },
    /// Harness picker commit: Claude spawns a new auto-named session; other
    /// harnesses attach their live slot or start it.
    EnterHarness {
        key: String,
        harness: wt_core::HarnessId,
    },
    PrepareStopTerminal {
        key: String,
        target: SessionTarget,
    },
    StopTerminal {
        key: String,
        target: SessionTarget,
        session_id: String,
        created_at: i64,
    },
    /// `; d`: close a live session gracefully (Claude: kill the tmux
    /// session; others: Ctrl+D twice). The reply says when nothing was live.
    StopSession {
        selection: SessionSelection,
    },
    /// `; n`: close the slot's session gracefully, as `; d` does, and start
    /// its harness again on a new conversation. `selection` names the slot
    /// and carries what the palette showed: the live session's identity, or
    /// the live slots it listed when none ran.
    FreshSession {
        selection: SessionSelection,
    },
    /// `; r`: close the slot's current conversation and resume the one it
    /// had before the last fresh start, with the same witness as
    /// [`UiAction::FreshSession`].
    BackSession {
        selection: SessionSelection,
    },
    /// `; p`: start the target's agent sessions with (`on`) or without
    /// permission prompts from now on, recorded durably by the owning host.
    /// `on` is the state the palette offered, never a toggle. A live slot
    /// restarts on the same conversation, with the witness of
    /// [`UiAction::FreshSession`]; one that is not live is only recorded.
    SetFullPermissions {
        selection: SessionSelection,
        on: bool,
    },
    /// `; Tab`: the harness a row's (or slot's) `F12`, palette and messages
    /// use from now on. Recorded durably by the owning host.
    SetSessionHarness {
        key: Option<String>,
        target: SessionTarget,
        harness: wt_core::HarnessId,
    },
    /// `C`: where to close idle agent sessions, the section under the
    /// cursor (its board key) or the whole board.
    PrepareIdleSessions {
        section: Option<String>,
    },
    /// What `C` says about a scope it closes no sessions in.
    PrepareCloseIdleSessions {
        scope: IdleScope,
    },
    /// Close the live agent sessions the board showed idle in a picked scope,
    /// gracefully as `; d` does. The owning host closes only a session that
    /// is still the one shown and still idle, and reports the others.
    CloseIdleSessions {
        sessions: Vec<IdleSession>,
    },
    /// `S`: where to restack every stack whose agents are idle, the
    /// section under the cursor (its board key) or the whole board.
    PrepareRestackIdle {
        section: Option<String>,
    },
    /// The confirmation that lists what restacking idle stacks in one scope
    /// restacks and skips.
    PrepareRestackIdleConfirm {
        scope: IdleScope,
    },
    /// Restack the stacks a confirmation listed, one restack per stack from
    /// its first worktree. The owning host rechecks each under the stack's
    /// locks and skips one that changed.
    RestackIdle {
        units: Vec<RestackUnit>,
    },
}

impl UiAction {
    /// Requests that acquire the interactive terminal. They serialize with
    /// each other, independently of unrelated background work.
    pub fn is_terminal_handoff(&self) -> bool {
        match self {
            Self::OnHost { action, .. } => action.is_terminal_handoff(),
            Self::Session { .. }
            | Self::SelectSession { .. }
            | Self::EnterHarness { .. }
            | Self::PerfInvestigate { .. } => true,
            _ => false,
        }
    }

    /// Menu reads and session entry can stop when the user leaves them.
    /// Session entry stops only before the terminal accepts its handoff.
    pub fn is_cancellable(&self) -> bool {
        match self {
            Self::OnHost { action, .. } => action.is_cancellable(),
            Self::Session { .. } | Self::SelectSession { .. } | Self::EnterHarness { .. } => true,
            _ => self.is_preparation(),
        }
    }

    /// Whether this request prepares a prompt, picker, or other presentation
    /// from read-only data. Controllers may cancel these requests during
    /// shutdown without cancelling an accepted mutation. Derived from
    /// [`UiAction::menu`], the single declaration of menu requests.
    pub fn is_preparation(&self) -> bool {
        !matches!(self.menu(&crate::Board::default()), crate::Menu::NotMenu)
    }
}

/// A wt command as the person would type it in a shell: `wt`, then each
/// argument, quoted where a shell would need it.
pub fn command_line(args: &[String]) -> String {
    std::iter::once("wt".to_owned())
        .chain(args.iter().map(|arg| {
            shlex::try_quote(arg).map_or_else(|_| arg.clone(), |quoted| quoted.into_owned())
        }))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Captured when opening a palette; moving the board later cannot retarget it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionSurface {
    Row { key: String },
    Manager { key: Option<String> },
    Slot { target: SessionTarget },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UrlKind {
    PullRequest,
    Issue,
    PrimaryIssue,
    DevServer,
    /// The change guide recorded with `wt guide`.
    Guide,
    /// The verification provider's page for the row's pull request.
    Verification,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionTarget {
    Harness,
    Shell,
    Diff,
    Manager,
    WtSource,
    Dotfiles,
}

/// The status claim a status menu showed: everything it displays or carries
/// into the new claim. `None` inside the witness means no claim was shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusClaim {
    pub state: String,
    pub note: Option<String>,
    pub verify_after_merge: Option<String>,
    #[serde(default)]
    pub verify_in: Option<wt_core::VerifyStage>,
}

/// What a board menu showed for a value its commit depends on. The owning
/// host refuses the commit with a stale reply when its current value differs.
/// A commit without one (CLI, automation) asserts nothing about the view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen<T>(pub T);

/// The pull request the user saw when asking for a GitHub write. The host
/// refuses the write when its confirmed data names a different PR or head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrPin {
    pub number: u64,
    pub head_sha: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalRevision {
    pub key: String,
    pub path: String,
    pub branch: String,
    pub head: String,
    pub digest: String,
    pub hazards: Vec<String>,
    #[serde(default)]
    pub published_base: Option<Box<(String, String)>>,
}

/// The checkout identity a board removal menu showed. The
/// host compares it with its own plan before it removes anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalSeen {
    pub path: String,
    pub branch: String,
    pub head: String,
}

/// The failed removal record a dismissal menu showed: its job and the
/// checkout identity it was accepted for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedRemovalSeen {
    pub job_id: String,
    pub path: String,
    pub branch: String,
}

/// A row selected from prepared facts. The host must check its current hazards
/// and capture a removal revision before it can queue removal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupTarget {
    pub key: String,
    pub path: String,
    pub branch: String,
    pub head: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfirmAction {
    /// What the confirmation named has ended while it was open (a run that
    /// finished). Nothing is left to confirm: any answer closes it.
    Finished,
    /// A local failure dialog. Copying its details performs no host command.
    CopyDetails {
        details: String,
    },
    HardRefresh,
    StopTerminal {
        key: String,
        target: SessionTarget,
        session_id: String,
        created_at: i64,
    },
    RestoreRemoved {
        key: String,
        removed_at: String,
        branch: String,
    },
    Github {
        key: String,
        ship: bool,
        #[serde(default)]
        pin: Option<PrPin>,
    },
    KillAction {
        action_key: String,
        run_id: String,
    },
    Remove {
        key: String,
        force: bool,
        #[serde(default)]
        revision: Option<RemovalRevision>,
        /// The checkout the board menu showed for a clean row.
        #[serde(default)]
        seen: Option<Box<Seen<RemovalSeen>>>,
    },
    DismissFailedRemoval {
        key: String,
        seen: Seen<FailedRemovalSeen>,
    },
    DeleteSection {
        section: String,
        seen: Seen<Vec<String>>,
    },
    CleanupTargets {
        targets: Vec<CleanupTarget>,
    },
    RestackIdle {
        units: Vec<RestackUnit>,
    },
}

/// One stack an idle-restack confirmation showed: its rows as the board
/// drew them, first the root the restack starts at. The host compares the
/// members and their heads with what it finds before it starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestackUnit {
    pub members: Vec<RestackMember>,
}

impl RestackUnit {
    pub fn root(&self) -> Option<&RestackMember> {
        self.members.first()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestackMember {
    pub key: String,
    pub branch: String,
    pub head: Option<String>,
}

/// A stop an idle restack handed to the agent of the row it stopped at:
/// which row, at which head, why, and when the note was delivered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestackHandoff {
    pub slug: String,
    pub head: String,
    /// What was found there, as the note said it.
    pub reason: String,
    pub at_ms: i64,
}

impl RestackHandoff {
    /// The handoff to `row` that is still unanswered on this board: the
    /// row is at the head it was handed at and none of its agent sessions
    /// was active since. Its stack would stop at the same place again, so
    /// it is not restacked, and the note is not sent again.
    pub fn unanswered<'a>(board: &'a crate::Board, row: &crate::BoardRow) -> Option<&'a Self> {
        let head = row.git.head_sha.as_deref()?;
        let active = board
            .session_menus
            .get(&row.key)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.last_active_ms)
            .max();
        board
            .rows
            .iter()
            .flat_map(|root| &root.restack_handoffs)
            .filter(|handoff| handoff.slug == row.slug && handoff.head == head)
            .max_by_key(|handoff| handoff.at_ms)
            .filter(|handoff| active.is_none_or(|active| active <= handoff.at_ms))
    }
}

/// Where `C` closes idle agent sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdleScope {
    Board,
    /// One section as the board draws it, by its board key.
    Section {
        key: String,
    },
}

impl IdleScope {
    /// The picker option value of this scope.
    pub fn value(&self) -> String {
        match self {
            Self::Board => "board".into(),
            Self::Section { key } => format!("section:{key}"),
        }
    }

    pub fn from_value(value: &str) -> Option<Self> {
        match value.split_once(':') {
            None if value == "board" => Some(Self::Board),
            Some(("section", key)) => Some(Self::Section { key: key.into() }),
            _ => None,
        }
    }
}

/// Why a live agent session counts as idle: no turn is in progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum IdleKind {
    /// It finished its turn and waits for the next message.
    Finished,
    /// It shows a question or an approval and waits for an answer.
    Asking,
}

impl IdleKind {
    /// Whether a session idle in this way is truly idle: its turn is over.
    /// One rule for `C` (close) and `S` (restack): a session at a question
    /// or approval prompt is mid-turn, resumes once answered, and is kept.
    pub fn is_idle(self) -> bool {
        self == Self::Finished
    }

    /// Why a session idle in a way that is not truly idle is kept.
    pub fn kept_reason(self) -> &'static str {
        "waiting on a question or approval"
    }

    /// The idle kind of a typed state, during the migration to
    /// `SessionState`: `Finished` exactly when its activity and pending
    /// work let `C` close it (`SessionState::closable`, attention aside),
    /// `Asking` at a prompt on live status, else not idle.
    pub fn of(state: &wt_core::SessionState) -> Option<Self> {
        use wt_core::session_state::{Activity, StateSource};
        if state.source != StateSource::Live {
            return None;
        }
        match state.activity {
            Activity::Finished if state.pending.is_known_empty() => Some(Self::Finished),
            Activity::AwaitingUser { .. } => Some(Self::Asking),
            _ => None,
        }
    }
}

/// One session an idle close names. The selection carries the row key,
/// conversation and tmux identity the host compares; `seen` is the state
/// the board showed it in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleSession {
    pub selection: SessionSelection,
    pub seen: Seen<IdleKind>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionMode {
    New,
    Resume,
}

/// Physical session captured by the picker. This is not a conversation UUID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSessionIdentity {
    pub id: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSelection {
    pub key: Option<String>,
    pub target: SessionTarget,
    pub harness: wt_core::HarnessId,
    pub session_id: Option<String>,
    #[serde(default)]
    pub live_slot: Option<LiveSessionIdentity>,
    /// A Claude `New` selection with no name gets the next automatic name.
    pub managed_name: Option<String>,
    pub mode: SessionMode,
    /// The session was live when the picker was prepared. Execution still
    /// revalidates the exact identity.
    #[serde(default)]
    pub live: bool,
    /// For a `New` choice from the picker: the tmux ids of the live slots it
    /// showed for this target. A live slot the user never saw makes the host
    /// refuse the new session as stale, so a picker opened from an older
    /// board cannot start a duplicate beside a session that just started.
    #[serde(default)]
    pub seen_live: Option<Seen<Vec<String>>>,
}

/// What a session palette's ops commit, prepared from the board it showed.
/// Each op sends one of these selections unchanged, so its witness (the
/// live slot's identity, or the live slots shown when none ran) is what the
/// person saw.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOps {
    pub key: Option<String>,
    pub target: SessionTarget,
    /// The harness the ops act on.
    pub harness: wt_core::HarnessId,
    /// The harness `Tab` switches to; `None` with one visible harness.
    pub next: Option<wt_core::HarnessId>,
    /// Whether the target's sessions start without permission prompts, as
    /// the board showed it; `p` asks for the other state.
    #[serde(default)]
    pub full_permissions: bool,
    /// The target's own slot for `harness`, when it is live.
    pub own: Option<SessionSelection>,
    /// Starts (or attaches) the slot when none was live: a `New`
    /// selection carrying the live slots shown for `harness`.
    pub start: SessionSelection,
    /// Other live sessions on the target (named ones from before one
    /// session per harness), listed until closed.
    pub others: Vec<SessionSelection>,
}

/// What a person asks of a routine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoutineChange {
    Run,
    Pause,
    Resume,
}

impl RoutineChange {
    pub const ALL: [Self; 3] = [Self::Run, Self::Pause, Self::Resume];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Pause => "pause",
            Self::Resume => "resume",
        }
    }

    /// The change and routine a picker's value names.
    pub fn parse_choice(value: &str) -> Option<(Self, &str)> {
        let (name, id) = value.split_once(':')?;
        let change = Self::ALL.into_iter().find(|one| one.as_str() == name)?;
        Some((change, id))
    }
}

/// What a routine menu showed of one routine, which its commit must still
/// find.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineSeen {
    pub paused: bool,
    pub stopped: bool,
    /// The run that is not over, by its worktree.
    pub open: Option<String>,
}

impl RoutineSeen {
    pub fn of(record: &wt_core::routine::RoutineRecord) -> Self {
        Self {
            paused: record.paused,
            stopped: record.stopped(),
            open: record.open_run().map(|run| run.slug.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PickerAction {
    /// Option values are `<change>:<routine id>`; `seen` is each routine as
    /// the menu showed it.
    Routines {
        seen: BTreeMap<String, RoutineSeen>,
    },
    Host {
        action: Box<UiAction>,
    },
    /// A palette of the surface's actions. `sessions` carries the session
    /// ops `;`, the slot palettes and `M` offer beside them (`None` on
    /// `a`, and where the session list is not read yet); its option values
    /// are `op:*` and `session:<session_value>`.
    Actions {
        surface: ActionSurface,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sessions: Option<Box<SessionOps>>,
    },
    ActionArg {
        surface: ActionSurface,
        id: String,
        #[serde(default)]
        seen: Option<Seen<crate::ActionSeen>>,
    },
    Status {
        key: String,
        #[serde(default)]
        seen: Option<Seen<Option<StatusClaim>>>,
    },
    Base {
        key: String,
        #[serde(default)]
        seen: Option<Seen<Option<String>>>,
    },
    Section {
        key: String,
        /// The row's section shown when the picker opened (`None` = Inbox).
        #[serde(default)]
        seen: Option<Seen<Option<String>>>,
    },
    /// `w` picker. Option values are the day a row is back on, and none for
    /// a row that stays until it is brought back.
    SetAside {
        keys: Vec<String>,
    },
    /// Shift+F12 harness picker. Option values are `HarnessId::as_str`.
    Harness {
        key: String,
    },
    /// `C` scope picker. Option values are [`IdleScope::value`].
    IdleSessions,
    /// `S` scope picker. Option values are [`IdleScope::value`].
    RestackIdle,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextAction {
    ActionArg {
        surface: ActionSurface,
        id: String,
        #[serde(default)]
        seen: Option<Seen<crate::ActionSeen>>,
    },
    ActionExtras {
        surface: ActionSurface,
        id: String,
        arg: Option<String>,
        #[serde(default)]
        seen: Option<Seen<crate::ActionSeen>>,
    },
    Create {
        placement: Option<CreatePlacement>,
    },
    RenameSection {
        old: String,
    },
    IssueOverride {
        key: String,
    },
    /// A note for the row's agent (`F a`).
    Note {
        key: String,
    },
    /// The person's own words for a prompt: those of the choice they go with,
    /// or of the question being asked.
    AnswerPrompt {
        key: Option<String>,
        target: SessionTarget,
        seen: Seen<wt_core::prompt::PromptSeen>,
        choice: Option<usize>,
    },
    /// The person's own words for the ask of a needs-human status.
    AnswerAsk {
        key: String,
        seen: Seen<StatusClaim>,
    },
    StatusNote {
        key: String,
        state: String,
        #[serde(default)]
        seen: Option<Seen<Option<StatusClaim>>>,
    },
    VerifyAfterMerge {
        key: String,
        state: String,
        stage: wt_core::VerifyStage,
        #[serde(default)]
        seen: Option<Seen<Option<StatusClaim>>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickerOption {
    pub value: Option<String>,
    pub label: String,
    pub chord: Option<char>,
    /// Current note used to prefill the `m` status-note prompt. Direct picker
    /// selection starts a fresh status assertion and does not carry this note.
    pub note: Option<String>,
    pub verify_after_merge: Option<String>,
    #[serde(default)]
    pub verify_in: Option<wt_core::VerifyStage>,
    /// Dim right-aligned text: an action's kind and id, or why it is
    /// unavailable.
    #[serde(default)]
    pub detail: Option<String>,
    /// The quiet label of the group this option is listed under, for
    /// pickers that group their options without a label prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiModal {
    Log {
        title: String,
        lines: Vec<String>,
        /// An extra key that closes the overlay, such as `l` for `a l`.
        #[serde(default)]
        close_key: Option<char>,
        /// Re-sent about once a second while the overlay stays open; the
        /// reply's Log replaces the lines and keeps the scroll position.
        #[serde(default)]
        refresh: Option<Box<UiAction>>,
    },
    Confirm {
        action: ConfirmAction,
        title: String,
        lines: Vec<String>,
        cancel_key: Option<char>,
    },
    Picker {
        action: PickerAction,
        title: String,
        options: Vec<PickerOption>,
        selected: usize,
    },
    Text {
        action: TextAction,
        prompt: String,
        initial: String,
        allow_empty: bool,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UiReply {
    /// Controller-only nonterminal feedback. Never settles a pending write,
    /// consumes menu typeahead, or crosses the worker protocol.
    #[serde(skip)]
    pub progress: Option<String>,
    /// Read-only host preparation; never starts a checkout by itself.
    #[serde(default)]
    pub creation_plan: Option<CreatePlan>,
    /// A concurrent or repeated request used an existing checkout.
    #[serde(default)]
    pub creation_reused: bool,
    /// The controller waits for presentation to bind the optimistic row to
    /// its exact host-owned key before a checkout can enter inventory. The
    /// terminal answers with [`UiEventKind::CreationBound`] or
    /// [`UiEventKind::CreationDeclined`] for the reply's operation.
    #[serde(skip)]
    pub creation_prepared: Option<CreationPrepared>,
    /// The controller accepted the new row's layout on its own clock.
    #[serde(skip)]
    pub creation_placement: Option<CreationPlacementAccepted>,
    #[serde(skip)]
    pub operation_id: Option<u64>,
    #[serde(skip)]
    pub ui_generation: Option<u64>,
    /// The toast. A result is one sentence-case line in the past tense that
    /// names what it acted on (`Moved B4 eng-12-fix to Fan`); empty when the
    /// board already shows the success.
    pub message: String,
    pub failed: bool,
    /// The key had nothing to act on; the toast reads as a notice.
    #[serde(default)]
    pub notice: bool,
    /// Creation can finish before the source publishes the new row. The model
    /// consumes this selection only once the actual row is visible.
    pub select_when_visible: Option<String>,
    /// Optional controller-prepared modal data. It never contains callbacks.
    pub modal: Option<UiModal>,
    /// Host-local keys in a returned modal remain host-local. The model wraps
    /// every resulting action in the captured host, including nested prompts.
    pub modal_host: Option<String>,
    /// A step of a terminal handoff for the reply's operation. The terminal
    /// runs each command on its own stdin and stdout and reports how it
    /// ended as a [`UiEvent`]; the controller decides what comes next.
    #[serde(skip)]
    pub handoff: Option<HandoffStep>,
    /// A primary harness the controller just persisted. The model shows it
    /// until the board's own value catches up.
    #[serde(default)]
    pub primary_harness: Option<String>,
    /// What happened to a write. `None` on a reply that the host has not
    /// classified; the host service fills it for every executed action.
    #[serde(default)]
    pub outcome: Option<ReplyOutcome>,
    /// The host refused the commit because what its menu showed changed.
    /// Nothing was written; the model reopens that menu from its board.
    #[serde(default)]
    pub stale: bool,
}

/// Where a new worktree's row goes: the Inbox for `n`, the section and row
/// where the prompt opened for `N`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePlacement {
    pub section: Option<String>,
    pub after: Option<String>,
    /// Made with `n`: left in the Inbox to be filed later, which
    /// `[manager] organize_new` asks the manager to do.
    #[serde(default)]
    pub unfiled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePlan {
    #[serde(default)]
    pub already_exists: bool,
    pub key: String,
    pub branch: String,
    pub base: Option<String>,
    pub install: bool,
    pub open: bool,
    pub github_issue: Option<u64>,
    /// The title the request carries, saved once the worktree exists.
    #[serde(default)]
    pub title: CreationTitle,
}

/// The title a creation request carries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreationTitle {
    /// A branch or slug: nobody titled it, so it reads as its PR or commit.
    #[default]
    None,
    /// Title words typed after the issue id, or a multi-word name.
    Given(String),
    /// A bare issue id: seed from the tracker, else the id itself.
    Issue(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreationPlacementAccepted {
    pub key: String,
    pub placement: CreatePlacement,
    pub accepted_at: wt_runtime::Stamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreationPrepared {
    pub key: String,
    pub already_exists: bool,
}

impl UiReply {
    /// Plain feedback; for a write the host fills in `Accepted`.
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    /// The request failed; any pending change is rolled back.
    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            failed: true,
            ..Self::message(message)
        }
    }

    /// The commit was refused because the state its menu showed changed.
    pub fn stale(message: impl Into<String>) -> Self {
        Self {
            stale: true,
            ..Self::failure(message)
        }
    }

    /// The write happened at `at` on the executing host's clock.
    pub fn accepted(message: impl Into<String>, at: wt_runtime::Stamp) -> Self {
        Self {
            outcome: Some(ReplyOutcome::Accepted(at)),
            ..Self::message(message)
        }
    }

    /// Nothing needed to change.
    pub fn no_change(message: impl Into<String>) -> Self {
        Self {
            outcome: Some(ReplyOutcome::NoChange),
            ..Self::message(message)
        }
    }

    /// The host will act later; the board shows it through its own data.
    pub fn deferred(message: impl Into<String>) -> Self {
        Self {
            outcome: Some(ReplyOutcome::Deferred),
            ..Self::message(message)
        }
    }

    /// The write may or may not have happened and is never resent.
    pub fn uncertain(message: impl Into<String>) -> Self {
        Self {
            notice: true,
            outcome: Some(ReplyOutcome::Uncertain),
            ..Self::message(message)
        }
    }
}

/// How a pending mutation ends or continues after the host answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplyOutcome {
    /// The write happened at this moment on the executing host's clock. Only
    /// a fetch that started at or after it can confirm the change.
    Accepted(wt_runtime::Stamp),
    /// Nothing needed to change; stop showing the request.
    NoChange,
    /// The host will act later (e.g. arm once checks report); the board shows
    /// that through its own data, not this request.
    Deferred,
    /// The write may or may not have happened. Shown until its deadline and
    /// never resent automatically.
    Uncertain,
}

/// One step of handing the terminal to a session. The first `Run` of an
/// operation suspends the board; the board stays suspended through every
/// further `Run` of that operation (F10/F11/F12 switches) until its `End`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStep {
    Run(HandoffCommand),
    /// Resume the board; `error` is shown as the reason the session failed.
    End {
        error: Option<String>,
    },
}

/// A command the terminal runs on its own stdin and stdout. It runs in the
/// terminal's process, whose environment can differ from the controller's
/// that prepared it: everything it depends on beyond the terminal's own
/// terminal (`TERM`, locale) is in its arguments or in `env`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffCommand {
    #[serde(with = "crate::os_text")]
    pub program: std::ffi::OsString,
    #[serde(with = "crate::os_text::list")]
    pub args: Vec<std::ffi::OsString>,
    #[serde(with = "crate::os_text::path")]
    pub cwd: std::path::PathBuf,
    /// Variables the controller pins for this command: set to its value, or
    /// removed for `None`. The rest of the environment is the terminal's.
    #[serde(default, with = "crate::os_text::env")]
    pub env: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
}

/// How a handoff command ended, as the terminal that ran it saw it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffExit {
    pub code: Option<i32>,
    /// The exit status as the terminal's platform words it.
    pub status: String,
    /// The end of what the command wrote to stderr, bounded and sanitized.
    pub stderr: String,
    /// The terminal's `TERM`: tmux reads it from the terminal's environment,
    /// which the controller may not share.
    pub term: Option<String>,
}

/// What the terminal tells the controller about an operation it was handed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiEvent {
    pub operation_id: u64,
    pub kind: UiEventKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiEventKind {
    /// Newer input owns the screen, or a session already holds the terminal:
    /// the handoff's command was not run.
    HandoffDeclined,
    HandoffExited(HandoffExit),
    HandoffNotStarted {
        message: String,
    },
    /// The optimistic row now carries the creation's key; the host may
    /// create the checkout.
    CreationBound,
    /// The row could not be bound; nothing may be created.
    CreationDeclined,
}

impl UiEventKind {
    /// A name for logs, which never carry what the event reported.
    pub fn name(&self) -> &'static str {
        match self {
            Self::HandoffDeclined => "handoff declined",
            Self::HandoffExited(_) => "handoff exited",
            Self::HandoffNotStarted { .. } => "handoff not started",
            Self::CreationBound => "creation bound",
            Self::CreationDeclined => "creation declined",
        }
    }
}

/// Which read-only views the terminal has open. This is state, not a request:
/// the terminal publishes the whole value and the controller applies the
/// newest, so a view change is never queued behind, or lost among, actions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewState {
    pub history: bool,
    pub perf: bool,
    pub perf_continuous: bool,
    /// Incremented to ask for a fresh performance sample.
    pub perf_revision: u64,
    /// The row the terminal is showing; `None` while it shows none or has
    /// handed the terminal to a session. Its host rereads that one checkout
    /// on a short period (`local_source::SELECTED_REREAD`).
    pub selected: Option<SelectedRow>,
}

/// A row on screen: its host (`None` for this machine), its board key, and
/// its slug, which is the key its own host's Git leaf reads it under.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedRow {
    pub host: Option<String>,
    pub key: String,
    pub slug: String,
    /// Keys the terminal has taken so far: a newer count means the user is
    /// there, which resets the reread's back-off.
    pub input: u64,
}

impl ViewState {
    /// Fold in a view request the model produced. Returns false for any
    /// other action, which is a request and goes through the request channel.
    pub fn apply(&mut self, action: &UiAction) -> bool {
        match action {
            UiAction::SetHistoryActive { active } => self.history = *active,
            UiAction::SetPerf {
                active,
                continuous,
                refresh,
            } => {
                self.perf = *active;
                self.perf_continuous = *continuous;
                if *refresh {
                    self.perf_revision = self.perf_revision.wrapping_add(1);
                }
            }
            _ => return false,
        }
        true
    }
}

/// Which process clock the controller's stamps are on: the controller's
/// accept stamps and the board's own domain stamps share it. For a board in
/// the controller's process it is this process's; a board that talks to a
/// service learns the service's from its hello. Shared so a reconnect can
/// change it under a running board.
#[derive(Clone, Debug)]
pub struct ControllerClock(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl Default for ControllerClock {
    fn default() -> Self {
        Self::this_process()
    }
}

impl ControllerClock {
    pub fn this_process() -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
            wt_runtime::Stamp::process_epoch(),
        )))
    }

    pub fn set(&self, epoch: u64) {
        self.0.store(epoch, std::sync::atomic::Ordering::Release);
    }

    pub fn epoch(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether `stamp` was taken on the controller's clock.
    pub fn owns(&self, stamp: &wt_runtime::Stamp) -> bool {
        stamp.is_ordered() && stamp.epoch() == self.epoch()
    }
}

pub struct UiActions {
    /// What the user asked for. Nothing else is sent here, so only the
    /// user's own backlog can fill it.
    pub requests: mpsc::Sender<UiRequest>,
    /// Reads the terminal starts on its own: prefetches and overlay
    /// refreshes. A full queue skips one; it is asked for again later.
    pub background: mpsc::Sender<UiRequest>,
    pub views: watch::Sender<ViewState>,
    pub replies: mpsc::Receiver<UiReply>,
    /// Answers to replies that handed the terminal something (a session, a
    /// creation to bind). Unbounded so the terminal never waits to send
    /// one; each answers a step the controller is waiting on.
    pub events: mpsc::UnboundedSender<UiEvent>,
    /// The clock the controller's stamps are on.
    pub clock: ControllerClock,
}

pub struct ActionController {
    pub requests: mpsc::Receiver<UiRequest>,
    pub background: mpsc::Receiver<UiRequest>,
    pub views: watch::Receiver<ViewState>,
    pub replies: mpsc::Sender<UiReply>,
    pub events: mpsc::UnboundedReceiver<UiEvent>,
}

#[derive(Clone, Debug)]
pub struct UiRequest {
    pub id: u64,
    pub generation: u64,
    pub action: UiAction,
    /// Cancels menu reads or session entry before the terminal handoff.
    pub cancellation: Option<tokio_util::sync::CancellationToken>,
}

/// How many of the user's requests wait here for the controller, beyond the
/// ones it has taken. A key whose request finds this full is refused aloud,
/// so the bound sits above what held-down keys produce while a write stalls.
const QUEUED_REQUESTS: usize = 64;

/// How many replies wait for the in-process terminal before the controller
/// waits for it.
const QUEUED_REPLIES: usize = 16;

pub fn action_channel() -> (UiActions, ActionController) {
    action_channel_with_replies(QUEUED_REPLIES)
}

/// [`action_channel`] holding up to `replies` replies the terminal has not
/// read yet. A controller that must not wait for a terminal gives it room
/// for a burst, and treats a full queue as a terminal that stopped reading.
pub fn action_channel_with_replies(replies: usize) -> (UiActions, ActionController) {
    let (requests, incoming) = mpsc::channel(QUEUED_REQUESTS);
    let (background, incoming_background) = mpsc::channel(8);
    #[expect(
        clippy::disallowed_methods,
        reason = "which views are open is a control signal from the terminal, not board data"
    )]
    let (views, incoming_views) = watch::channel(ViewState::default());
    let (replies, outgoing) = mpsc::channel(replies);
    let (events, incoming_events) = mpsc::unbounded_channel();
    (
        UiActions {
            requests,
            background,
            views,
            replies: outgoing,
            events,
            clock: ControllerClock::this_process(),
        },
        ActionController {
            requests: incoming,
            background: incoming_background,
            views: incoming_views,
            replies,
            events: incoming_events,
        },
    )
}

#[cfg(test)]
mod idle_kind_tests {
    use super::IdleKind;
    use wt_core::SessionState;
    use wt_core::session_state::{
        Activity, AskKind, Attention, ErrorKind, Pending, PendingUnknown, PendingWork, StateSource,
        UnknownWhy, WorkKind,
    };

    /// `IdleKind::is_idle` and `SessionState::closable` are one rule, so
    /// a menu still on idle kinds closes exactly what the typed state does.
    #[test]
    fn idle_kind_agrees_with_closable() {
        let activities = [
            Activity::Starting,
            Activity::Working {
                work: WorkKind::Turn,
            },
            Activity::AwaitingUser {
                ask: AskKind::Question,
            },
            Activity::Finished,
            Activity::Errored {
                error: ErrorKind::Server,
            },
            Activity::Unknown {
                why: UnknownWhy::Unproven,
            },
            Activity::Exited { mid_turn: false },
        ];
        let pendings = [
            Pending::NONE,
            Pending::Known(PendingWork {
                shells: 1,
                ..PendingWork::NONE
            }),
            Pending::Unknown {
                why: PendingUnknown::NoHooks,
            },
        ];
        let sources = [
            StateSource::Live,
            StateSource::Process,
            StateSource::Transcript,
            StateSource::Restored,
        ];
        for activity in &activities {
            for pending in &pendings {
                for source in sources {
                    let state = SessionState {
                        activity: activity.clone(),
                        pending: pending.clone(),
                        attention: Attention::default(),
                        source,
                        as_of: None,
                    };
                    assert_eq!(
                        IdleKind::of(&state).is_some_and(IdleKind::is_idle),
                        state.closable(),
                        "{state:?}"
                    );
                }
            }
        }
        let asking = SessionState {
            activity: Activity::AwaitingUser { ask: AskKind::Plan },
            pending: Pending::NONE,
            attention: Attention::default(),
            source: StateSource::Live,
            as_of: None,
        };
        assert_eq!(IdleKind::of(&asking), Some(IdleKind::Asking));
    }
}
