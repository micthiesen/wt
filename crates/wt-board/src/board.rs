//! Prepared presentation data the host publishes: the board, its rows and
//! sections, and the facts each pane draws.

/// Prepared, immutable presentation data. Service code sanitizes terminal
/// controls and computes labels once when the underlying source changes.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Board {
    pub name: String,
    /// The global automation pause as stored.
    #[serde(default)]
    pub automations_pause: wt_core::GlobalPause,
    /// Whether that pause held when the board was prepared, which is again
    /// at its end time.
    #[serde(default)]
    pub automations_paused: bool,
    /// Its end time in words, while it holds.
    #[serde(default)]
    pub automations_paused_until: Option<String>,
    #[serde(default)]
    pub full_width_activity: bool,
    pub rows: Vec<BoardRow>,
    #[serde(default)]
    pub attention: Vec<AttentionLine>,
    #[serde(default)]
    pub attention_seen_ms: u64,
    /// Controller-local display labels prepared off the input/render thread.
    /// The source timestamps remain UTC epoch milliseconds.
    #[serde(default)]
    pub local_times: std::collections::BTreeMap<u64, String>,
    #[serde(default)]
    pub removed_history: RemovedHistorySnapshot,
    #[serde(default)]
    pub perf: Vec<String>,
    /// Typed local perf sample for the `P` overlay; `perf` stays the plain
    /// report that `i` hands to an agent and remote hosts forward.
    #[serde(default)]
    pub perf_view: Option<Box<PerfView>>,
    pub sections: Vec<BoardSection>,
    /// Rows set aside for later, grouped by the section each is filed in.
    /// None of them is in `sections`, so nothing that walks the board's
    /// sections meets them: only the later view lists them. A row set aside
    /// that has landed is drawn in the Landed block instead.
    #[serde(default)]
    pub later: Vec<BoardSection>,
    /// Today in the person's local time, which menus count days from.
    #[serde(default)]
    pub today: Option<wt_core::Day>,
    pub hosts: Vec<HostChoice>,
    /// Prepared host failures. Retained rows are not current host observations.
    #[serde(default)]
    pub host_errors: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub usage: Vec<UsageItem>,
    #[serde(default)]
    pub slot_sessions: std::collections::BTreeMap<String, Vec<SessionView>>,
    /// Physical managed terminals, independent of historical conversation IDs.
    /// Presentation only: never authorizes session routing or idle automation.
    #[serde(default)]
    pub live_slots: std::collections::BTreeMap<String, Vec<LiveSlotView>>,
    #[serde(default)]
    pub display: DisplayPolicy,
    /// Queued automation fires waiting to dispatch.
    #[serde(default)]
    pub automations_pending: usize,
    /// What the automations overlay lists: running, queued and recent fires.
    #[serde(default)]
    pub automations_view: AutomationsView,
    /// A newer wt release ("v0.1.40 available", "restart for v0.1.40").
    #[serde(default)]
    pub update_notice: Option<String>,
    /// Running wt and events daemon versions, shown in the help title
    /// ("wt v0.1.66 · events v0.1.66").
    #[serde(default)]
    pub versions: String,
    /// The releases "What's new" (`U`) marks.
    #[serde(default)]
    pub release: ReleaseView,
    /// Provenance and observation stamps of each remote host's domains, keyed
    /// by `BoardRow::host`. The local host's come with the snapshot itself.
    #[serde(default)]
    pub host_domains: std::collections::BTreeMap<String, wt_runtime::DomainMap>,
    /// Changes shown before a fetch confirms them: host-side projections
    /// (e.g. an issue status an action is setting) and, in the model's
    /// presented board, the user's own pending requests.
    #[serde(default, rename = "pending")]
    pub pending_views: Vec<wt_runtime::PendingView>,
    /// Each row's recorded history, oldest first, keyed by `BoardRow::key`.
    /// Only the newest events of a row are carried; a row with none is absent.
    #[serde(default)]
    pub row_history: std::collections::BTreeMap<String, Vec<wt_core::WorktreeEvent>>,
    /// Controller-local day and clock labels for `row_history` timestamps,
    /// prepared off the render thread like `local_times`. A history whose
    /// timestamps are not all labelled is shown with relative ages instead.
    #[serde(default)]
    pub history_times: std::collections::BTreeMap<u64, LocalStamp>,
    /// Manually ordered section names (`sectionsOrder`), shown or not.
    #[serde(default)]
    pub section_order: Vec<String>,
    /// Sections remembered but not on screen, most recently used first,
    /// for the move picker. Bounded and aged by the source.
    #[serde(default)]
    pub recent_sections: Vec<RecentSection>,
    /// Prepared session-picker entries keyed by [`crate::session_menu_key`]:
    /// cached conversation history joined with one live tmux inventory.
    /// Entries only nominate choices; attachment revalidates live identity.
    #[serde(default)]
    pub session_menus: std::collections::BTreeMap<String, Vec<SessionMenuEntry>>,
    /// The prompts open in each target's sessions, keyed like
    /// `session_menus`, oldest first: what a person answers from the board.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub prompts: std::collections::BTreeMap<String, Vec<wt_core::prompt::OpenPrompt>>,
    /// The harness `F12` and the session palette use for each target, keyed
    /// like `session_menus`: the configured pin, else the harness last used
    /// there, else a live one, else the primary. Absent until its host has
    /// read the target's sessions.
    #[serde(default)]
    pub session_harness: std::collections::BTreeMap<String, wt_core::HarnessId>,
    /// The targets, keyed like `session_menus`, whose agent sessions start
    /// without permission prompts. Read with `session_harness`, so a target
    /// its host has not read is absent.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub session_full_permissions: std::collections::BTreeSet<String>,
    /// Shell and diff terminals keyed by row key, with the tmux identity a
    /// stop request must match. A row its host's inventory covers has an
    /// entry even with no terminal, so a missing one means not read yet.
    #[serde(default)]
    pub terminals: std::collections::BTreeMap<String, Vec<TerminalSlotView>>,
    /// What this host's action source publishes for its palettes: recent
    /// argument values, active runs and unavailable slots.
    #[serde(default)]
    pub actions: crate::ActionState,
    /// Each remote host's display policy, keyed by `BoardRow::host`. A menu
    /// about a remote row reads that host's configuration, not this one's.
    #[serde(default)]
    pub host_display: std::collections::BTreeMap<String, DisplayPolicy>,
    /// Each remote host's palette state, keyed like `host_display`.
    #[serde(default)]
    pub host_actions: std::collections::BTreeMap<String, crate::ActionState>,
}

impl Board {
    /// Whether any host's action source lists the run as active.
    pub fn run_active(&self, run_id: &str) -> bool {
        let listed =
            |actions: &crate::ActionState| actions.runs.values().any(|run| run.run_id == run_id);
        listed(&self.actions)
            || self.host_actions.values().any(listed)
            || self.rows.iter().any(|row| {
                row.action_facts
                    .active_run
                    .as_ref()
                    .is_some_and(|run| run.run_id == run_id)
            })
    }

    /// Whether the automation engine has anything to show or to pause:
    /// configured rules, fires it holds or ran, or a row that waits for
    /// something. Watches run under an implicit rule, so a repository with no
    /// `[[automations]]` still queues their fires.
    pub fn automations_shown(&self) -> bool {
        let view = &self.automations_view;
        self.display.automations
            || self.automations_pending > 0
            || !(view.running.is_empty() && view.queued.is_empty() && view.recent.is_empty())
            || self.rows.iter().any(|row| !row.watches.is_empty())
    }
}

/// One session-picker entry prepared by the owning host.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionMenuEntry {
    pub selection: crate::SessionSelection,
    pub display_name: String,
    pub state: Option<String>,
    pub is_live: bool,
    pub last_active_ms: Option<i64>,
    /// A terminal client is attached to the live session, so someone may
    /// be reading or typing in it.
    #[serde(default)]
    pub attached: bool,
    /// `state` came from the live process's own current status, not from a
    /// transcript (`wt_harness::HarnessExtras::live_status`). Only such a
    /// state counts a session as idle.
    #[serde(default)]
    pub live_status: bool,
    /// The typed state. A host on an older build sends only `state` and
    /// `live_status`, which [`SessionMenuEntry::session`] reads instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_state: Option<wt_core::SessionState>,
    /// This is the target's own slot for its harness (the one `F12`
    /// enters), not a named or leftover session beside it.
    #[serde(default)]
    pub slot: bool,
}

impl SessionMenuEntry {
    /// The session's state, with this entry's attached terminal folded in.
    pub fn session(&self) -> wt_core::SessionState {
        let mut state = self.session_state.clone().unwrap_or_else(|| {
            crate::session_state::legacy(self.state.as_deref(), self.live_status, self.is_live, 0)
        });
        state.attention.attached |= self.attached;
        state
    }
}

/// A shell or diff terminal and its exact tmux identity.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TerminalSlotView {
    pub target: crate::SessionTarget,
    pub name: String,
    pub id: String,
    pub created_at: i64,
    /// Its process has exited and tmux keeps the pane for inspection.
    #[serde(default)]
    pub retained: bool,
}

/// One prepared perf sample. CPU values are `ps` percentages (100 per core);
/// memory values are KiB of RSS unless named otherwise.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PerfView {
    /// Controller-local clock label of the sample, e.g. `02:03:22PM`.
    pub sampled_at: String,
    pub verdict: String,
    pub verdict_tone: PerfTone,
    pub cores: u32,
    pub system_cpu: f64,
    pub wt_cpu: f64,
    pub wt_rss_kb: u64,
    pub downstream_count: usize,
    pub load_average: Option<[f64; 3]>,
    pub memory_used_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub categories: Vec<PerfGroupView>,
    pub sessions: Vec<PerfGroupView>,
    pub top_downstream: Vec<PerfProcessView>,
    pub top_other: Vec<PerfProcessView>,
    pub orphans: Vec<PerfProcessView>,
    pub orphan_probe_available: bool,
    pub tmux_probe_available: bool,
    /// The latest resample failure while this older sample stays shown.
    pub error: Option<String>,
}

// Sampled values come from parsed `ps` decimals and sums of them, never NaN,
// so equality is total for the snapshot deduplication `Board` relies on.
impl Eq for PerfView {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerfTone {
    /// The machine is not busy.
    #[default]
    Calm,
    /// wt is most of the load.
    Ours,
    /// The machine is busy, mostly outside wt.
    Elsewhere,
}

/// A category or session total.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PerfGroupView {
    pub label: String,
    pub cpu: f64,
    pub rss_kb: u64,
    pub count: usize,
    /// Session composition such as `agents + shells×2`; empty for categories.
    pub summary: String,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PerfProcessView {
    pub pid: u32,
    pub cpu: f64,
    pub rss_kb: u64,
    pub elapsed: String,
    /// Command with the directory of argv[0] removed.
    pub command: String,
    pub session: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttentionLine {
    pub at_ms: u64,
    /// Who the line is about: a worktree's ledger label, or a system
    /// source such as `issues` or `deploy probe`.
    pub source: String,
    /// The worktree's ID, as its producer logged it: what names the
    /// worktree once its row is gone.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "number")]
    pub id: Option<wt_core::WorktreeId>,
    /// [`wt_core::feed::FeedEvent::text`] of `event`: what the log says.
    pub text: String,
    pub event: wt_core::feed::FeedEvent,
}

impl AttentionLine {
    /// A line for `event`, its text derived from it.
    pub fn of(at_ms: u64, source: impl Into<String>, event: wt_core::feed::FeedEvent) -> Self {
        Self {
            at_ms,
            source: source.into(),
            id: None,
            text: event.text(),
            event,
        }
    }

    /// A line known only by its words and log level.
    pub fn from_text(
        at_ms: u64,
        source: impl Into<String>,
        level: &str,
        text: impl Into<String>,
    ) -> Self {
        let text = text.into();
        Self {
            at_ms,
            source: source.into(),
            id: None,
            event: wt_core::feed::FeedEvent::classify(level, &text),
            text,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LiveSlotView {
    pub harness: String,
    /// The pane's own activity signal (OpenCode input),
    /// read through [`LiveSlotView::session`].
    pub state: String,
}

impl LiveSlotView {
    /// The slot's signal as a state, for display only: nothing proves it
    /// belongs to a conversation, so it never decides.
    pub fn session(&self) -> wt_core::SessionState {
        let mut state = crate::session_state::legacy(Some(&self.state), false, true, 0);
        state.source = wt_core::session_state::StateSource::Process;
        state
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionView {
    pub id: String,
    pub harness: String,
    pub name: String,
    /// The legacy state word, kept for hosts on an older build; read
    /// [`SessionView::session`].
    pub state: String,
    pub live: bool,
    pub queued: u32,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub context_percent: Option<u8>,
    /// The tokens `context_percent` is a share of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// The typed state, when the host sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_state: Option<wt_core::SessionState>,
    /// Its tmux slot still exists with the pane's process gone (tmux keeps
    /// the dead pane): it was killed or crashed, not closed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub slot_retained: bool,
}

impl SessionView {
    /// The session's state: the typed one, or one read from the legacy
    /// word an older host sends. A transcript view carries no live-status
    /// proof, so a legacy "waiting" reads as finished with background work
    /// not read.
    pub fn session(&self) -> wt_core::SessionState {
        self.session_state.clone().unwrap_or_else(|| {
            crate::session_state::legacy(Some(&self.state), false, self.live, self.queued)
        })
    }
}

/// One thing a worktree waits for, prepared by the host that stores it: a
/// gate that clears itself, a wake for its session, or a notification.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WatchView {
    /// Empty while the watch is only this controller's pending request.
    pub id: String,
    /// Who set it: a worktree slug, `manager` or `human`.
    pub by: String,
    /// All must hold.
    pub conditions: Vec<WatchConditionView>,
    /// What it still owes once they do, in delivery order.
    pub actions: Vec<WatchActionKind>,
    /// The first line of the wake prompt or the notification text.
    pub headline: Option<String>,
    /// Every condition held and its actions are being delivered.
    pub met: bool,
    /// Automations are paused for the row or everywhere, so a met watch is
    /// not delivered until they resume.
    pub held: bool,
}

impl WatchView {
    pub fn does(&self, action: WatchActionKind) -> bool {
        self.actions.contains(&action)
    }

    /// Whether it waits for one instant and nothing else: that reads "at
    /// 05:00PM" where anything else reads "when merged".
    pub fn timed(&self) -> bool {
        matches!(self.conditions.as_slice(), [only] if only.at_ms.is_some())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchActionKind {
    /// Clear the merge gate.
    Unblock,
    /// Send the worktree's session its prompt.
    Wake,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WatchConditionView {
    /// The condition as stored (`ready`, `#3806:production`): its identity
    /// within the watch, never shown.
    pub key: String,
    /// The condition in words, with a time in the host's local clock.
    pub text: String,
    pub state: WatchTruth,
    /// Why it is unknown, or what a holding condition still waits out.
    pub reason: Option<String>,
    /// A time condition's instant, UTC epoch milliseconds. The controller
    /// labels it in `Board::history_times`.
    pub at_ms: Option<u64>,
    /// How long until a time condition comes due, such as `2h10m`.
    pub due_in: Option<String>,
    /// The condition in the fewest words that name it (`production +7d`,
    /// `#3889 merged`), with a time in the host's local clock. Empty from
    /// a host that does not prepare it.
    pub label: String,
}

/// What an owed check shows when a verification provider keeps its result:
/// who names it, and the commands that record one.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProvidedView {
    /// `relay #412 deploy-config`.
    pub label: String,
    pub by: wt_core::provided::ProvidedBy,
    pub broken: bool,
    /// Where it stands when its mark does not already say: `runs by
    /// itself`, `awaiting fix #12`.
    #[serde(default)]
    pub standing: Option<String>,
    /// The provider cannot be read: this is what it last said.
    pub stale: bool,
    /// Each command to give now with what it is for (`pass`, `fail`,
    /// `fix`).
    pub commands: Vec<(String, String)>,
    /// What went wrong, for a check recorded broken.
    pub note: Option<String>,
}

/// One thing a worktree owes, prepared by the host that stores it from
/// `wt_core::owed_items`: the merge gate, a check owed in a stage, or a step
/// the worktree comes back for. Every pane that says what a row owes reads
/// this list.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwedView {
    /// What `wt done` takes for a due step; the watch's id for a waiting
    /// step or a gate something watches.
    #[serde(default)]
    pub id: Option<String>,
    pub kind: wt_core::OwedKind,
    pub state: wt_core::OwedState,
    /// A check's stage, or the stage of the row's own a step waits for.
    #[serde(default)]
    pub stage: Option<wt_core::VerifyStage>,
    /// The gate text, the check's steps or the step's prompt, in full.
    pub what: String,
    /// One line naming it, as `wt owed` prints it.
    pub headline: String,
    /// When it is due or cleared, in words with the host's clock.
    #[serde(default)]
    pub when: String,
    /// The conditions a gate's watch or a waiting step waits for, with each
    /// one's truth as the engine last recorded it.
    #[serde(default)]
    pub conditions: Vec<WatchConditionView>,
    /// When a step came due, UTC epoch milliseconds, and the host's label
    /// for it (`11:36AM`, `Nov 27 06:12PM`).
    #[serde(default)]
    pub due_at_ms: Option<u64>,
    #[serde(default)]
    pub due_at: Option<String>,
    /// How long a check that was put off still waits, such as `1h`.
    #[serde(default)]
    pub not_before_in: Option<String>,
    /// Who set a step.
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub before_release: bool,
    #[serde(default)]
    pub overdue: bool,
    #[serde(default)]
    pub awaiting_deploy: bool,
    /// A due step whose wake was sent without proof it arrived.
    #[serde(default)]
    pub unconfirmed: bool,
    /// Its conditions held and delivery is under way.
    #[serde(default)]
    pub met: bool,
    /// Automations are paused for the row or everywhere, so nothing is
    /// delivered until they resume.
    #[serde(default)]
    pub held: bool,
    /// Its watch also wakes the row's session: a gate set with `--then`.
    #[serde(default)]
    pub wakes: bool,
    /// When a waiting item comes due, where that is a known instant, UTC
    /// epoch milliseconds: a time, a check put off, a delay that is running.
    #[serde(default)]
    pub next_at_ms: Option<u64>,
    /// How long until then while it lies ahead, such as `1d21h`.
    #[serde(default)]
    pub due_in: Option<String>,
    /// What the item waits on, as `wt_core::OwedBlock::of_item` files it
    /// under `wt owed --all`. `None` from a host on an older build.
    #[serde(default)]
    pub block: Option<OwedBlock>,
    /// Set for a verification provider's check.
    #[serde(default)]
    pub provided: Option<ProvidedView>,
}

impl OwedView {
    /// An item with nothing but its kind, state and text.
    pub fn new(kind: wt_core::OwedKind, state: wt_core::OwedState, what: &str) -> Self {
        let line = wt_core::watch::headline(what);
        Self {
            id: None,
            kind,
            state,
            stage: None,
            what: what.to_owned(),
            headline: match kind {
                wt_core::OwedKind::Check => format!("check: {line}"),
                wt_core::OwedKind::Gate | wt_core::OwedKind::Step => line,
            },
            when: String::new(),
            conditions: Vec::new(),
            due_at_ms: None,
            due_at: None,
            not_before_in: None,
            by: None,
            before_release: false,
            overdue: false,
            awaiting_deploy: false,
            unconfirmed: false,
            met: false,
            held: false,
            wakes: false,
            next_at_ms: None,
            due_in: None,
            block: None,
            provided: None,
        }
    }

    pub fn due(&self) -> bool {
        self.state == wt_core::OwedState::Due
    }

    /// Whether removing the worktree would lose it. A merge gate alone holds
    /// nothing once the work has landed; the wake that follows one does.
    pub fn holds_cleanup(&self) -> bool {
        self.kind != wt_core::OwedKind::Gate || self.wakes
    }

    /// A condition it waits for cannot be read, so it may never come due.
    pub fn unreadable(&self) -> bool {
        !self.met
            && self
                .conditions
                .iter()
                .any(|cond| cond.state == WatchTruth::Unknown)
    }
}

/// Key prefix of a block the board derives for landed rows.
pub const OWED_BLOCK_PREFIX: &str = "\0owed:";
/// The one block landed rows are drawn in.
pub const LANDED_SECTION: &str = "\0owed:landed";
pub const LANDED_TITLE: &str = "Landed";

/// Key prefix of a section of the later view: the rows of one stored section
/// that were set aside. The rest of the key is that section's own.
pub const LATER_PREFIX: &str = "\0later:";
/// Where a row set aside is said to be.
pub const LATER_TITLE: &str = "Later";

/// Why the Landed block, or a row in it, cannot be moved. `title` is the
/// block's.
pub fn owed_block_refusal(title: &str) -> String {
    format!("{title} is derived from what landed rows owe; its rows cannot be moved by hand")
}

pub use wt_core::OwedBlock;

/// A condition's truth as the engine last recorded it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchTruth {
    Holds,
    #[default]
    NotYet,
    /// Not known now; never shown as holding or as not holding.
    Unknown,
}

/// One timestamp in the controller's timezone.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct LocalStamp {
    /// The day heading it falls under: `today`, `yesterday`, `tomorrow`,
    /// or a date such as `Mon 23 Nov`.
    pub day: String,
    /// The clock time, `02:32PM`.
    pub clock: String,
    /// The fewest words that place it: `02:32PM` today, `Fri 06:12PM`
    /// within six days either way, else `Dec 2 09:24AM`.
    pub terse: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemovedHistorySnapshot {
    pub rows: Vec<RemovedHistoryRow>,
}

impl RemovedHistoryRow {
    /// `B4 eng-12-fix`, `B4@cachy eng-12-fix` for a remote row, or the
    /// slug alone.
    pub fn name(&self) -> String {
        match &self.hosted_id {
            Some(id) => wt_core::hosted_display_name(Some(id), &self.slug),
            None => wt_core::worktree_display_name(self.id, &self.slug),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemovedHistoryRow {
    pub key: String,
    pub host: Option<String>,
    pub slug: String,
    /// The ID the worktree held when it was removed.
    #[serde(default, rename = "number")]
    pub id: Option<wt_core::WorktreeId>,
    /// The ID a remote worktree held on its host; see [`BoardRow::hosted_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted_id: Option<wt_core::HostedWorktreeId>,
    pub branch: String,
    pub title: String,
    pub removed_at: String,
    #[serde(default)]
    pub day_label: Option<String>,
    #[serde(default)]
    pub age: Option<String>,
    /// The removal's local clock time (`04:12PM`) on the host that
    /// recorded it; the day is `day_label`.
    #[serde(default)]
    pub removed_time: Option<String>,
    pub details: Vec<String>,
    /// The tracker issue it was for, such as `ENG-12`.
    #[serde(default)]
    pub issue_id: Option<String>,
    pub issue_url: Option<String>,
    pub pr_url: Option<String>,
    /// The verification provider's page for its merged pull request.
    #[serde(default)]
    pub verification_url: Option<String>,
    pub issue_status: Option<String>,
    pub production_landed: Option<bool>,
    #[serde(default)]
    pub landed_on: Option<LandingKind>,
    pub automations_paused: bool,
    /// Saved work state at removal, such as `ready`.
    #[serde(default)]
    pub work_state: Option<String>,
    #[serde(default)]
    pub blocked_on: Option<String>,
    /// What the removed row still owes: its checks per stage and the steps
    /// that had come due.
    #[serde(default)]
    pub owes: Vec<OwedView>,
    /// Where its checks stand, the verification provider's included:
    /// `BoardRow::verify` for a worktree that is gone.
    #[serde(default)]
    pub verify: wt_core::VerifySummary,
    /// Git and PR outcome recorded at removal, such as `merged`.
    #[serde(default)]
    pub git_state: Option<String>,
    #[serde(default)]
    pub pr_state: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostChoice {
    pub id: Option<String>,
    pub label: String,
    /// Providers a managed host still needs a sign-in for, by label.
    #[serde(default)]
    pub sign_in_needed: Vec<String>,
}

/// A section no row is drawn in, offered by the move picker.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecentSection {
    pub name: String,
    /// How long ago it was last used, as the picker shows it (`3d ago`).
    pub used: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BoardSection {
    pub key: String,
    pub title: String,
    pub folded: bool,
    /// Indices into the prepared board's rows, already sorted by the source.
    pub rows: Vec<usize>,
}

impl Board {
    /// The rows that belong to a named section, as indices in
    /// board order: those drawn in it, and those filed in it but drawn in a
    /// derived block. What is stored decides, because that is what deleting
    /// or counting the section acts on.
    pub fn section_members(&self, name: &str) -> Vec<usize> {
        let drawn: std::collections::BTreeSet<usize> = self
            .sections
            .iter()
            .filter(|section| section.key == name)
            .flat_map(|section| section.rows.iter().copied())
            .collect();
        self.rows
            .iter()
            .enumerate()
            .filter(|(index, row)| drawn.contains(index) || row.filed_in.as_deref() == Some(name))
            .map(|(index, _)| index)
            .collect()
    }

    /// How many rows the later view lists.
    pub fn later_count(&self) -> usize {
        self.later.iter().map(|section| section.rows.len()).sum()
    }

    /// The rows deleting a section would move: its members that are not
    /// being removed and not a pending creation. Sorted keys, so the TUI's
    /// witness and the host's check of the stored placement compare equal.
    pub fn section_witness(&self, name: &str) -> Vec<String> {
        let mut keys: Vec<String> = self
            .section_members(name)
            .into_iter()
            .map(|row| &self.rows[row])
            .filter(|row| row.removal.is_none() && !row.pending_creation)
            .map(|row| row.key.clone())
            .collect();
        keys.sort();
        keys
    }
}

impl BoardSection {
    /// Whether the list draws this section: only while a row is drawn in
    /// it. A named section with no row on screen is remembered, not shown.
    /// Rendering, cursor stops and row moves all ask this, so a row never
    /// lands somewhere unseen.
    pub fn drawn(&self) -> bool {
        !self.rows.is_empty()
    }

    /// The derived Landed block. Nothing is filed
    /// in it: rows cannot be moved into, out of or inside it.
    pub fn owed_block(&self) -> bool {
        self.key.starts_with(OWED_BLOCK_PREFIX)
    }

    /// A section of the later view. Like a derived block it is no place to
    /// file a row in, fold or reorder.
    pub fn later(&self) -> bool {
        self.key.starts_with(LATER_PREFIX)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SectionRollup {
    pub states: Vec<WorkStateCount>,
    pub risks: Vec<WorkRiskCount>,
    pub blocked_notes: Vec<String>,
    pub stale_statuses: usize,
    /// Landed rows that still owe something.
    pub owed: usize,
    /// Of those, rows with something due now.
    pub owed_due: usize,
    pub owed_overdue: usize,
    pub dirty_worktrees: Option<usize>,
    pub unknown_git: usize,
    pub upstream_ahead: usize,
    pub upstream_behind: usize,
    pub rebasing: usize,
    pub conflicted: usize,
    pub open_prs: usize,
    pub draft_prs: usize,
    pub queued_prs: usize,
    pub failing_checks: usize,
    pub paused_automations: usize,
    pub needs_attention: usize,
}

impl SectionRollup {
    /// Summarize the rows a section draws. Computed where it is drawn, from
    /// the rows on screen, so a summary can never describe an older board
    /// than its members.
    pub fn of(rows: &[&BoardRow]) -> Self {
        let mut states = Vec::new();
        for state in wt_core::WORK_STATES {
            let count = rows
                .iter()
                .filter(|row| {
                    row.work.as_ref().and_then(|work| work.effective_state) == Some(state)
                })
                .count();
            if count > 0 {
                states.push(WorkStateCount {
                    state: Some(state),
                    count,
                });
            }
        }
        let unset = rows
            .iter()
            .filter(|row| {
                row.work
                    .as_ref()
                    .and_then(|work| work.effective_state)
                    .is_none()
            })
            .count();
        if unset > 0 {
            states.push(WorkStateCount {
                state: None,
                count: unset,
            });
        }
        let risks = [
            wt_core::WorkRisk::High,
            wt_core::WorkRisk::Medium,
            wt_core::WorkRisk::Low,
        ]
        .into_iter()
        .filter_map(|risk| {
            let count = rows
                .iter()
                .filter(|row| {
                    row.work.as_ref().is_some_and(|work| {
                        work.record.as_ref().and_then(|record| record.risk) == Some(risk)
                    })
                })
                .count();
            (count > 0).then_some(WorkRiskCount { risk, count })
        })
        .collect();
        let unknown_git = rows
            .iter()
            .filter(|row| row.git.tracked_changes.is_none() || row.git.untracked_files.is_none())
            .count();
        let dirty_worktrees = rows
            .iter()
            .filter(|row| {
                row.git.tracked_changes.unwrap_or_default() > 0
                    || row.git.untracked_files.unwrap_or_default() > 0
            })
            .count();
        let blocked_notes = rows
            .iter()
            .filter_map(|row| {
                row.work
                    .as_ref()
                    .and_then(|work| work.record.as_ref())
                    .and_then(|record| record.blocked_on.as_deref())
                    .map(|note| format!("{}: {}", row.name(), note))
            })
            .collect();
        SectionRollup {
            states,
            risks,
            blocked_notes,
            stale_statuses: rows
                .iter()
                .filter(|row| {
                    row.work
                        .as_ref()
                        .is_some_and(|work| work.stale == Some(true))
                })
                .count(),
            owed: rows
                .iter()
                .filter(|row| {
                    matches!(
                        row.owed_phase,
                        Some(wt_core::OwedPhase::Due | wt_core::OwedPhase::Waiting)
                    )
                })
                .count(),
            owed_due: rows
                .iter()
                .filter(|row| row.owed_phase == Some(wt_core::OwedPhase::Due))
                .count(),
            owed_overdue: rows
                .iter()
                .filter(|row| row.owes.iter().any(|item| item.overdue))
                .count(),
            dirty_worktrees: Some(dirty_worktrees),
            unknown_git,
            upstream_ahead: rows
                .iter()
                .filter(|row| row.git.ahead.is_some_and(|count| count > 0))
                .count(),
            upstream_behind: rows
                .iter()
                .filter(|row| row.git.behind.is_some_and(|count| count > 0))
                .count(),
            rebasing: rows.iter().filter(|row| row.git.rebasing).count(),
            conflicted: rows
                .iter()
                .filter(|row| !row.git.conflict_files.is_empty())
                .count(),
            open_prs: rows
                .iter()
                .filter(|row| row.pr.as_ref().and_then(|pr| pr.state.as_deref()) == Some("OPEN"))
                .count(),
            draft_prs: rows
                .iter()
                .filter(|row| {
                    row.pr
                        .as_ref()
                        .is_some_and(|pr| pr.state.as_deref() == Some("OPEN") && pr.draft)
                })
                .count(),
            queued_prs: rows
                .iter()
                .filter(|row| row.pr.as_ref().is_some_and(|pr| pr.merge_queue.is_some()))
                .count(),
            failing_checks: rows
                .iter()
                .filter(|row| row.pr.as_ref().map(|pr| pr.checks) == Some(CheckState::Fail))
                .count(),
            paused_automations: rows.iter().filter(|row| row.automations_paused).count(),
            needs_attention: rows.iter().filter(|row| row.needs_attention).count(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkStateCount {
    pub state: Option<wt_core::WorkState>,
    pub count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkRiskCount {
    pub risk: wt_core::WorkRisk,
    pub count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandingKind {
    Base,
    Production,
}

/// Git facts prepared by the host source. Missing fields mean unknown, not clean.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GitPresentation {
    pub head_sha: Option<String>,
    pub error: Option<String>,
    pub tracked_changes: Option<u32>,
    pub untracked_files: Option<u32>,
    pub upstream: Option<String>,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
    pub landed_on: Option<LandingKind>,
    /// UTC epoch milliseconds the work landed on its base, where that can
    /// be told: the pull request's merge time, else the committer time of
    /// the base commit that brought the branch in.
    pub landed_at_ms: Option<u64>,
    /// Whether the landing is deployed, for each stage with a deploy probe.
    pub deploys: wt_core::StageDeploys,
    pub rebasing: bool,
    /// Unmerged paths in the working tree (a rebase or merge stopped on them).
    pub conflict_files: Vec<String>,
    /// Pre-flight: files that would conflict if HEAD were rebased onto its
    /// base now. `Some(empty)` when the probe ran clean; `None` when it has
    /// not run or its result is unknown (never render that as clean).
    pub base_conflicts: Option<Vec<String>>,
    pub pr_title: Option<String>,
    pub first_commit_title: Option<String>,
    /// Work since the fork point, committed and uncommitted together.
    pub diff: Option<DiffStat>,
    /// UTC epoch milliseconds of the newest commit on HEAD.
    pub last_commit_ms: Option<u64>,
    /// UTC epoch milliseconds when the checkout was created.
    pub created_ms: Option<u64>,
    /// Commits ahead of and behind the row's base branch.
    pub base_ahead: Option<u32>,
    pub base_behind: Option<u32>,
}

/// Another worktree this row's commits will conflict with, whichever of the
/// two merges second.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PairConflictView {
    pub slug: String,
    pub id: Option<wt_core::WorktreeId>,
    /// The first of the conflicting files; `file_count` counts them all.
    pub files: Vec<String>,
    pub file_count: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DiffStat {
    pub files: u32,
    pub added: u32,
    pub removed: u32,
}

/// The automation engine's queue and recent history, for display only.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AutomationsView {
    /// False only when the process that runs the engine (the wt service, or
    /// an in-process board) started with `WT_AUTOMATIONS=off`.
    pub enabled: bool,
    pub running: Vec<AutomationRunView>,
    pub queued: Vec<AutomationQueueView>,
    /// Newest first.
    pub recent: Vec<AutomationRecordView>,
    /// In the order they are configured.
    pub routines: Vec<RoutineView>,
}

/// One routine (an `[[automations]]` rule with `on = "schedule"`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RoutineView {
    pub id: String,
    /// `None` while it is paused or stopped.
    pub next_ms: Option<i64>,
    pub state: wt_core::routine::RoutineState,
    /// More about `state`: a run's worktree, failures, a mistake in its
    /// configuration. Often empty.
    pub detail: String,
    pub seen: crate::RoutineSeen,
    pub last: Option<RoutineLastView>,
}

/// A routine's newest run that is over.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RoutineLastView {
    pub outcome: String,
    pub failed: bool,
    pub pr: Option<u64>,
    pub ended_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AutomationRunView {
    pub rule: String,
    pub target: String,
    pub detail: String,
    /// UTC epoch milliseconds when a session delivery started.
    pub since_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AutomationQueueView {
    pub rule: String,
    pub target: String,
    pub detail: String,
    pub queued_at_ms: i64,
    /// UTC epoch milliseconds when its settle window (the delay) ends.
    pub settle_at_ms: i64,
    pub waiting_for: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AutomationRecordView {
    pub rule: String,
    pub target: String,
    /// delivered, skipped, cancelled, ambiguous or dispatched.
    pub state: String,
    pub at_ms: i64,
    pub reason: Option<String>,
}

/// Persisted status plus display-time derivations. This never authorizes actions.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WorkPresentation {
    pub record: Option<wt_core::WorkStatusRecord>,
    pub effective_state: Option<wt_core::WorkState>,
    pub derived: bool,
    pub age: Option<String>,
    pub stale: Option<bool>,
    pub blocked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PrPresentation {
    pub head_sha: Option<String>,
    pub number: Option<u64>,
    pub url: Option<String>,
    pub title: Option<String>,
    /// GitHub's PR state, upper case: `OPEN`, `MERGED`, or `CLOSED`.
    pub state: Option<String>,
    pub draft: bool,
    pub base_branch: Option<String>,
    pub checks: CheckState,
    pub failed_checks: Vec<String>,
    pub review: ReviewState,
    pub reviewers: Vec<String>,
    pub review_bot: Option<ReviewBotView>,
    pub unresolved_threads: u32,
    /// GitHub has more threads than were read, so the count is a lower bound.
    pub unresolved_threads_more: bool,
    pub merge_queue: Option<MergeQueueView>,
    /// Why GitHub took the pull request out of the merge queue after wt
    /// armed its merge, while nothing holds the merge now.
    pub queue_removal: Option<String>,
    pub auto_merge_armed: bool,
    pub comments: Vec<PrCommentView>,
    pub error: Option<String>,
}

impl PrPresentation {
    pub fn is_open(&self) -> bool {
        self.state.as_deref() == Some("OPEN")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    #[default]
    None,
    Pass,
    Fail,
    Pending,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    #[default]
    None,
    Approved,
    ChangesRequested,
    Pending,
    Unrequested,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ReviewBotView {
    /// `clean`, `pending`, `unresolved`, or `none`.
    pub state: String,
    pub unresolved: u32,
    /// The review describes an older head commit.
    pub stale: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MergeQueueView {
    pub position: u32,
    /// `MERGEABLE`, `AWAITING_CHECKS`, `QUEUED`, `UNMERGEABLE`, or `LOCKED`.
    pub state: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PrCommentView {
    pub author: String,
    pub body: String,
    /// Prepared relative age, such as `3h`.
    pub age: Option<String>,
}

/// Where the row's title came from. Shown dimly beside the details title.
/// The first four are titles set deliberately and stored (see
/// `wt_store::TitleSource`); the rest are display fallbacks for a worktree
/// nobody titled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    #[serde(alias = "manual")]
    User,
    Agent,
    Issue,
    Fallback,
    Pr,
    Commit,
    /// Also any source an older build sent.
    #[default]
    #[serde(other)]
    Slug,
}

impl TitleSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
            Self::Issue => "issue",
            Self::Fallback => "fallback",
            Self::Pr => "pr",
            Self::Commit => "commit",
            Self::Slug => "slug",
        }
    }

    /// Whether the title was set deliberately rather than read from the PR,
    /// a commit, or the slug.
    pub fn is_stored(self) -> bool {
        matches!(
            self,
            Self::User | Self::Agent | Self::Issue | Self::Fallback
        )
    }
}

/// An operation holding the worktree's lock, as reported by the lock owner.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct BusyView {
    /// Lock operation, such as `remove`, `restack`, or `init`.
    pub op: String,
    /// Human label, such as `removing`.
    pub label: String,
    pub age: Option<String>,
}

/// One harness rate-limit window or spend figure for the title bar.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct UsageItem {
    /// `Claude` or `OpenCode`.
    pub harness: String,
    /// Window label, such as `5h` or `7d`.
    pub period: String,
    /// Utilization percent of the window.
    pub percent: Option<u8>,
    /// UTC epoch milliseconds when the window resets.
    pub resets_at_ms: Option<u64>,
    /// UTC epoch milliseconds of the reading, when an outside fetch supplies
    /// it and may silently stop.
    pub observed_at_ms: Option<u64>,
    /// Spend, already formatted (`$1.20`), for harnesses that report cost.
    pub cost: Option<String>,
}

impl UsageItem {
    /// The `harness` of the item carrying GitHub's GraphQL budget, which the
    /// header shows whatever the primary harness, and only when it is low.
    pub const GITHUB: &'static str = "GitHub";
}

/// The release the engine runs and the one this repository was last
/// updated from: "What's new" marks the releases after `previous` up to
/// `running`. Versions are `X.Y.Z`; `previous` is absent until an update.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ReleaseView {
    pub running: String,
    pub previous: Option<String>,
}

/// Render-time display policy prepared from configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DisplayPolicy {
    /// `[ui].hidden_badges` slot names.
    pub hidden_badges: Vec<String>,
    /// The configured review bot is CodeRabbit (carrot glyph).
    pub review_bot_carrot: bool,
    /// The review bot reports through a checklist and also reviews drafts.
    pub review_bot_checklist: bool,
    /// Human reviewer requests are configured.
    pub reviewers: bool,
    /// A production branch is configured, so release position owns the marker.
    pub production: bool,
    /// Automations are configured at all.
    pub automations: bool,
    /// Primary harness name: `Claude` or `OpenCode`.
    pub primary_harness: String,
    /// The persisted primary harness, for menus that preselect it.
    pub primary: Option<wt_core::HarnessId>,
    /// Harnesses not hidden by `[harness].hidden`, in `HarnessId::ALL` order.
    pub harnesses: Vec<wt_core::HarnessId>,
    /// The configured trunk branch (`[branch].base`).
    pub trunk: String,
    /// `[guides] enabled`: the details pane shows each row's change guide.
    pub guides: bool,
    /// Staging has a deploy probe (`[environments.staging]`): reaching it
    /// means deployed there, not only merged.
    pub staging_probe: bool,
    /// The same for `[environments.production]`.
    pub production_probe: bool,
    /// GitHub reads are switched off on this host (`WT_GITHUB=off`): no
    /// pull request will ever load, so nothing should say one is loading.
    pub github_off: bool,
    /// The action definitions the palettes list.
    pub actions: crate::ActionCatalog,
}

/// A recorded change guide. `current` compares the HEAD it described with
/// the row's HEAD; `None` when either is unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GuideView {
    pub url: String,
    pub current: Option<bool>,
}

/// One explicitly identified detail pane group. `id` is matched against
/// `[ui].rows`; rendering never infers group identity from its text.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PreparedDetailGroup {
    pub id: String,
    pub label: String,
    pub lines: Vec<String>,
    pub error: Option<String>,
}

/// Board key of the inbox section, prepared by the host.
pub const INBOX_SECTION: &str = "\0inbox";

/// An accepted removal, read from durable state on the owning host.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemovalView {
    pub error: Option<String>,
    /// The accepted job this record belongs to.
    #[serde(default)]
    pub job_id: String,
    /// No inventory checkout matched the record, so there is nothing left to
    /// retry. A failed record in this state can only be dismissed.
    #[serde(default)]
    pub checkout_absent: bool,
    /// The row was drawn in the Landed block when the removal began (its
    /// work landed, or ended with nothing to land): it stays there until it
    /// is gone, after the Git facts that put it there are deleted.
    #[serde(default)]
    pub landed: bool,
}

/// A branch other than the row's own that its checkout has been on, with
/// what is known of the pull request on it. Such a pull request has no row.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OtherPrView {
    pub branch: String,
    pub number: Option<u64>,
    pub state: wt_core::OtherPrState,
    pub draft: bool,
}

impl OtherPrView {
    /// Whether the branch holds, or may hold, a pull request nobody sees.
    pub fn unsettled(&self) -> bool {
        matches!(
            self.state,
            wt_core::OtherPrState::Open | wt_core::OtherPrState::Unknown
        )
    }

    pub fn label(&self) -> String {
        match (self.state, self.number) {
            (wt_core::OtherPrState::Open, Some(number)) if self.draft => {
                format!("draft #{number} on {}", self.branch)
            }
            (wt_core::OtherPrState::Open, Some(number)) => format!("#{number} on {}", self.branch),
            (wt_core::OtherPrState::Open, None) => format!("a PR on {}", self.branch),
            _ => format!("{} (PR unknown)", self.branch),
        }
    }
}

impl BoardRow {
    /// How a person reads the row's name in plain text where there is room:
    /// `B4 eng-12-fix`, `B4@cachy eng-12-fix` for a remote row, or the
    /// slug alone when it has no ID. Where a glyph can be drawn,
    /// `badges::prefix` names it instead.
    pub fn name(&self) -> String {
        match &self.hosted_id {
            Some(id) => wt_core::hosted_display_name(Some(id), &self.slug),
            None => wt_core::worktree_display_name(self.id, &self.slug),
        }
    }
}

/// A note the person left for a row's agent, waiting for the agent's next
/// prompt.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NoteView {
    /// Names the note among its row's. Empty while the write is pending.
    pub id: String,
    /// As drawn: see [`NoteView::shown`].
    pub text: String,
    /// When it was written, epoch ms.
    #[serde(default)]
    pub at_ms: i64,
}

impl NoteView {
    /// A note's text as the board draws it: its lines, each made safe for
    /// the terminal.
    pub fn shown(text: &str) -> String {
        text.trim()
            .lines()
            .map(wt_core::sanitize_terminal_text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BoardRow {
    /// The row's other branches (see [`OtherPrView`]).
    #[serde(default)]
    pub other_prs: Vec<OtherPrView>,
    #[serde(default)]
    pub removal: Option<RemovalView>,
    /// Optimistic creation has no actionable inventory identity yet. Only the
    /// pending projection sets this; sources publish real rows with false.
    #[serde(default)]
    pub pending_creation: bool,
    pub key: String,
    pub host: Option<String>,
    pub slug: String,
    /// The worktree's ID (`B4`), an alias of its slug.
    /// `None` for a row being created, one known only from a removal
    /// record, or a remote host's row.
    #[serde(default, rename = "number")]
    pub id: Option<wt_core::WorktreeId>,
    /// A remote row's ID on its own host (`B4@cachy`), which names it in
    /// text but never resolves as one of this host's IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted_id: Option<wt_core::HostedWorktreeId>,
    /// `host` names another repository of this board, whose own service
    /// keeps the row's layout, and not another machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub other_repository: bool,
    /// The title exactly as named. Issue identity, removal progress and
    /// other status belong to the marker, badges and details, never the title.
    pub title: String,
    pub branch: String,
    pub base_branch: Option<String>,
    /// The named section the row is filed in, whatever it is drawn under:
    /// a landed row is drawn in the Landed block
    /// and stays filed where it was. `None` for the Inbox, and for a row
    /// whose placement its host has not prepared here.
    #[serde(default)]
    pub filed_in: Option<String>,
    /// Set aside for later: listed in the later view instead of where it
    /// is filed.
    #[serde(default)]
    pub later: Option<wt_core::SetAside>,
    /// Its day came and it is on the board again: true for the first day
    /// that could be seen.
    #[serde(default)]
    pub back_today: bool,
    /// The notes waiting for the row's agent, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<NoteView>,
    /// The repository's main checkout.
    #[serde(default)]
    pub is_main: bool,
    /// The checkout has a detached HEAD.
    #[serde(default)]
    pub detached: bool,
    pub path: String,
    pub badge: String,
    pub details: Vec<String>,
    /// `Space` stops here. Wider than the work status: each source adds its
    /// own reason (failing checks, review threads, a failed action, a prompt).
    pub needs_attention: bool,
    #[serde(default)]
    pub work_rank: u8,
    /// Stored position of a row created from the board.
    #[serde(default)]
    pub creation_placement: Option<crate::CreatePlacement>,
    pub issue_id: Option<String>,
    pub issue_status: Option<String>,
    pub issue_url: Option<String>,
    pub github_issue_url: Option<String>,
    pub pr_url: Option<String>,
    pub dev_url: Option<String>,
    /// Stack rail, one character per column (`├`, `│└`), empty for a row
    /// that tops its spine or draws no rail.
    pub stack_prefix: String,
    /// The section holding this stacked row's parent when it differs from
    /// the row's own, so a split stack can still be followed.
    #[serde(default)]
    pub split_parent_section: Option<String>,
    /// The row this one is stacked on, as the board draws stacks: `None`
    /// for a root, and for a row whose parent's own work has landed. A
    /// section sorts and moves a row with its parent while both are drawn
    /// in it.
    #[serde(default)]
    pub stack_parent: Option<String>,
    /// The row's place in its stack as the board draws it: a parent before
    /// what is stacked on it. Rows of one stack drawn together are in this
    /// order.
    #[serde(default)]
    pub stack_index: usize,
    #[serde(default)]
    pub title_source: TitleSource,
    #[serde(default)]
    pub busy: Option<BusyView>,
    /// The dependency install started by creation is still running. Unlike
    /// `busy` it holds no worktree lock and blocks no action.
    #[serde(default)]
    pub installing: bool,
    /// That install is waiting for one of the machine's install slots.
    #[serde(default)]
    pub install_queued: bool,
    /// The checkout directory no longer exists.
    #[serde(default)]
    pub path_missing: bool,
    /// The change guide the worktree's agent recorded with `wt guide`.
    #[serde(default)]
    pub guide: Option<GuideView>,
    /// What the worktree's session follows (`wt follow`), one line each:
    /// its name, or its address until an event names it, and its rule.
    #[serde(default)]
    pub follows: Vec<String>,
    /// The verification provider's page for the row's merged pull request,
    /// where the provider gives one.
    #[serde(default)]
    pub verification_url: Option<String>,
    /// The branch was deleted from the remote.
    #[serde(default)]
    pub branch_gone: bool,
    /// A tracked headless action is running for this row.
    #[serde(default)]
    pub action_running: bool,
    /// What the row's palette entries depend on, as its host resolves them.
    #[serde(default)]
    pub action_facts: crate::ActionFacts,
    /// The handoffs this row's latest restack made to agents of its stack,
    /// read from that run's reported outcome.
    #[serde(default)]
    pub restack_handoffs: Vec<crate::RestackHandoff>,
    /// A dev server is running for this row.
    #[serde(default)]
    pub environment_live: bool,
    /// Dev server summary for the details pane, such as `running :8701`.
    #[serde(default)]
    pub dev_status: Option<String>,
    #[serde(default)]
    pub work: Option<WorkPresentation>,
    #[serde(default)]
    pub git: GitPresentation,
    /// The live worktrees whose commits will not merge with this row's.
    /// Empty also when that is not known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pair_conflicts: Vec<PairConflictView>,
    #[serde(default)]
    pub pr: Option<PrPresentation>,
    #[serde(default)]
    pub automations_paused: bool,
    /// The worktree's agent holds the merge of this branch (`wt babysit`).
    #[serde(default)]
    pub babysat: bool,
    #[serde(default)]
    pub detail_groups: Vec<PreparedDetailGroup>,
    #[serde(default)]
    pub sessions: Vec<SessionView>,
    /// Physical harness slots observed on this row's host. Display activity
    /// does not establish a transcript identity or authorize session actions.
    #[serde(default)]
    pub live_sessions: Vec<LiveSlotView>,
    /// What the worktree waits for, as its host stores it.
    #[serde(default)]
    pub watches: Vec<WatchView>,
    /// Everything the worktree owes, most urgent first: what is due, the
    /// merge gate, then what waits.
    #[serde(default)]
    pub owes: Vec<OwedView>,
    /// Where a landed row stands with what it owes; `None` until its own
    /// work has landed or ended with nothing to land
    /// (`wt_core::ended_with_nothing_to_land`).
    #[serde(default)]
    pub owed_phase: Option<wt_core::OwedPhase>,
    /// What a landed row is waiting on, as `wt_core::OwedBlock::of_row`
    /// reads its list: the label it wears in the Landed block.
    #[serde(default)]
    pub owed_block: Option<OwedBlock>,
    /// Where a landed row's checks stand, closed ones included
    /// (`wt_core::verify_summary`). The default from a host on an older
    /// build, and for a row that has not landed.
    #[serde(default)]
    pub verify: wt_core::VerifySummary,
    /// Its work ended with nothing of its own to land
    /// (`wt_core::ended_with_nothing_to_land`) and did not land: cleanup
    /// takes it as it takes a landed row.
    #[serde(default)]
    pub nothing_to_land: bool,
    /// The stored creation stamp of this worktree. A later worktree with the
    /// same slug has another, so a menu commit carries it as its witness.
    #[serde(default)]
    pub created_at: Option<String>,
}

/// The one phrase for work that asks for a person, outside the status
/// name itself: `1 needs you`, `2 need you`.
pub fn needs_you(count: usize) -> &'static str {
    if count == 1 { "needs you" } else { "need you" }
}

#[cfg(test)]
mod rollup_tests {
    use wt_core::{WorkRisk, WorkState, WorkStatusRecord};

    use super::*;

    #[test]
    fn folded_rollups_include_state_risk_mechanical_counts_and_blocker_notes() {
        let board = Board {
            rows: vec![
                BoardRow {
                    slug: "ready-row".into(),
                    needs_attention: true,
                    work: Some(WorkPresentation {
                        effective_state: Some(WorkState::Ready),
                        stale: Some(true),
                        record: Some(WorkStatusRecord {
                            state: WorkState::Ready,
                            risk: Some(WorkRisk::High),
                            blocked_on: Some("release approval".into()),
                            at: "2026-10-09T00:00:00Z".into(),
                            ..WorkStatusRecord::new(WorkState::Ready, "2026-10-09T00:00:00Z")
                        }),
                        ..Default::default()
                    }),
                    git: GitPresentation {
                        tracked_changes: Some(1),
                        untracked_files: Some(0),
                        ahead: Some(2),
                        behind: Some(1),
                        rebasing: true,
                        conflict_files: vec!["Cargo.toml".into()],
                        ..Default::default()
                    },
                    pr: Some(PrPresentation {
                        state: Some("OPEN".into()),
                        draft: true,
                        checks: CheckState::Fail,
                        merge_queue: Some(MergeQueueView {
                            position: 4,
                            state: "AWAITING_CHECKS".into(),
                        }),
                        ..Default::default()
                    }),
                    automations_paused: true,
                    owed_phase: Some(wt_core::OwedPhase::Due),
                    owes: vec![{
                        let mut check = OwedView::new(
                            wt_core::OwedKind::Check,
                            wt_core::OwedState::Due,
                            "check prod",
                        );
                        check.overdue = true;
                        check
                    }],
                    ..Default::default()
                },
                BoardRow {
                    slug: "unknown-row".into(),
                    ..Default::default()
                },
            ],
            sections: vec![BoardSection {
                rows: vec![0, 1],
                ..Default::default()
            }],
            ..Default::default()
        };
        let summary = SectionRollup::of(&board.rows.iter().collect::<Vec<_>>());
        assert_eq!(
            summary
                .states
                .iter()
                .find(|entry| entry.state == Some(WorkState::Ready))
                .unwrap()
                .count,
            1
        );
        assert_eq!(
            summary
                .states
                .iter()
                .find(|entry| entry.state.is_none())
                .unwrap()
                .count,
            1
        );
        assert_eq!(
            summary.risks,
            [WorkRiskCount {
                risk: WorkRisk::High,
                count: 1
            }]
        );
        assert_eq!(summary.blocked_notes, ["ready-row: release approval"]);
        assert_eq!(summary.stale_statuses, 1);
        assert_eq!(
            (summary.owed, summary.owed_due, summary.owed_overdue),
            (1, 1, 1)
        );
        assert_eq!(summary.dirty_worktrees, Some(1));
        assert_eq!(summary.unknown_git, 1);
        assert_eq!(summary.upstream_ahead, 1);
        assert_eq!(summary.upstream_behind, 1);
        assert_eq!(summary.rebasing, 1);
        assert_eq!(summary.conflicted, 1);
        assert_eq!(summary.open_prs, 1);
        assert_eq!(summary.draft_prs, 1);
        assert_eq!(summary.queued_prs, 1);
        assert_eq!(summary.failing_checks, 1);
        assert_eq!(summary.paused_automations, 1);
        assert_eq!(summary.needs_attention, 1);
    }
}
