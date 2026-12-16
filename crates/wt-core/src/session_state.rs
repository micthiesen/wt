//! One live agent session's state, harness-blind: what it is doing now
//! (`activity`), what will start a turn by itself later (`pending`), what a
//! person has put in front of it (`attention`), and how the state was
//! learned (`source`). Every harness adapter produces it, and every decider
//! (`C` close, `S` restack, delivery, automation quiescence) reads it through
//! the predicates here, on the board and again on the host, so the two can
//! never disagree about the same evidence.
//!
//! Unknown is always safe: a state that is not known, or that rests on a
//! transcript or a restored snapshot instead of the live process, keeps the
//! session, blocks its restack, holds delivery and counts as busy.
//!
//! The serialized names are stable: they reach snapshots and `wt` JSON.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    pub activity: Activity,
    pub pending: Pending,
    #[serde(default)]
    pub attention: Attention,
    pub source: StateSource,
    /// When the evidence for `activity` last changed, epoch ms (Claude
    /// Code's `statusUpdatedAt`, a hook snapshot's time, a transcript
    /// record's time). Display only: a long turn is legitimate, so an old
    /// `as_of` never decides anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<i64>,
}

/// What the session's process is doing now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Activity {
    /// Launched but not yet at its prompt (a trust dialog, a login).
    Starting,
    /// A turn or a compaction is in progress.
    Working { work: WorkKind },
    /// Stopped on a person: its turn is open and resumes once answered.
    AwaitingUser { ask: AskKind },
    /// The turn is over. Whether something will start another by itself is
    /// `pending`.
    Finished,
    /// The last turn ended on an error instead of finishing.
    Errored { error: ErrorKind },
    /// Cannot tell.
    Unknown { why: UnknownWhy },
    /// No live process: `mid_turn` when it went away during a turn.
    #[serde(rename_all = "camelCase")]
    Exited { mid_turn: bool },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum WorkKind {
    /// A turn, with nothing more specific known.
    Turn,
    /// A tool call in the foreground of the turn, named when known.
    Command {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
    },
    /// A subagent runs after the main turn stopped.
    Subagent,
    Compacting,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum AskKind {
    /// Approval to use a tool, named when known.
    Permission {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
    },
    Question,
    /// Approval of a plan.
    Plan,
    /// Some other prompt, or one whose kind is not known.
    Dialog,
}

/// What a prompt waits on a person for, as a kept session's reason names
/// it: [`AskKind`] without the tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ask {
    Approval,
    Question,
    Plan,
    Prompt,
}

impl Ask {
    pub fn waiting(self) -> &'static str {
        match self {
            Self::Approval => "waiting on an approval",
            Self::Question => "waiting on a question",
            Self::Plan => "waiting on a plan approval",
            Self::Prompt => "waiting on a prompt",
        }
    }
}

impl AskKind {
    pub fn ask(&self) -> Ask {
        match self {
            Self::Permission { .. } => Ask::Approval,
            Self::Question => Ask::Question,
            Self::Plan => Ask::Plan,
            Self::Dialog => Ask::Prompt,
        }
    }
}

/// Why a turn stopped on an error. Unrecognized values read as `Other`, so
/// a harness adding a new one does not fail a snapshot read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorKind {
    RateLimit,
    Authentication,
    Billing,
    Server,
    ModelNotFound,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnknownWhy {
    /// The inputs (inventory, discovery) are not loaded or not current.
    NotRead,
    /// Nothing proves the status read belongs to this process and
    /// conversation.
    Unproven,
    /// The harness reported a status wt does not know.
    Unrecognized,
    /// The harness reports no status at all.
    Unsupported,
    /// The evidence contradicts itself.
    Ambiguous,
}

/// Work that will start a turn without anyone typing. Only `Known` with
/// nothing in it lets a session count as quiet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Pending {
    Known(PendingWork),
    Unknown { why: PendingUnknown },
}

impl Pending {
    /// Known to hold nothing.
    pub const NONE: Self = Self::Known(PendingWork::NONE);

    pub fn is_known_empty(&self) -> bool {
        matches!(self, Self::Known(work) if work.is_empty())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingWork {
    /// Background shell commands still running.
    #[serde(default)]
    pub shells: u32,
    /// Background subagents still running.
    #[serde(default)]
    pub agents: u32,
    /// Monitors and other background tasks still running.
    #[serde(default)]
    pub monitors: u32,
    /// Scheduled wakes and loops.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wakes: Vec<Wake>,
    /// When a rate-limited turn continues by itself, epoch ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_at: Option<i64>,
}

impl PendingWork {
    pub const NONE: Self = Self {
        shells: 0,
        agents: 0,
        monitors: 0,
        wakes: Vec::new(),
        resume_at: None,
    };

    pub fn is_empty(&self) -> bool {
        self.running() == 0 && !self.scheduled()
    }

    /// Background tasks running now.
    pub fn running(&self) -> u32 {
        self.shells
            .saturating_add(self.agents)
            .saturating_add(self.monitors)
    }

    /// Something will start a turn at a later time: a wake, a loop, an
    /// auto-resume.
    pub fn scheduled(&self) -> bool {
        !self.wakes.is_empty() || self.resume_at.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Wake {
    /// The next fire, epoch ms, when known. Display only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at: Option<i64>,
    pub recurring: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PendingUnknown {
    /// Launched without wt's hooks, and nothing rules out a scheduled wake.
    NoHooks,
    /// wt's hooks are installed, but no turn has stopped since the
    /// conversation began, was cleared or was resumed.
    NotObserved,
    /// The evidence is not loaded, or was restored from a snapshot.
    NotRead,
    /// The harness reports no background or scheduled work.
    Unsupported,
    /// The turn stopped on an error that may be retried by itself (a rate
    /// limit that auto-continues when it resets), and nothing proves it
    /// will not.
    AutoResume,
}

impl PendingUnknown {
    /// The one wording of each, wherever a session's pending work shows.
    pub fn words(self) -> &'static str {
        match self {
            Self::NoHooks => "may have a scheduled wake (launched without wt's hooks)",
            Self::NotObserved => "background work not known yet",
            Self::NotRead => "background work not read yet",
            Self::Unsupported => "background work not reported",
            Self::AutoResume => "may continue by itself after a rate limit",
        }
    }
}

/// What a person has put in front of the session. Never part of
/// `activity`: a session can be finished and attached at once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attention {
    /// A terminal is attached to its tmux session.
    #[serde(default)]
    pub attached: bool,
    /// Messages typed or sent while it worked, not yet taken.
    #[serde(default)]
    pub queued: u32,
    /// Text in its composer: `None` when not probed. Only a host can probe,
    /// at the decision, so the board leaves it `None` and the host's
    /// recheck decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<bool>,
    /// A close waits for its compaction (`compact_close`): wt closes it
    /// once the harness has compacted it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closing: bool,
}

/// How `activity` was learned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StateSource {
    /// The live process's own current status for this very conversation:
    /// Claude Code's registry entry and wt's hook snapshot.
    Live,
    /// tmux or the process table alone: it is starting, or it is gone.
    Process,
    /// A transcript or rollout file alone.
    Transcript,
    /// A saved snapshot from before this process started.
    Restored,
}

impl StateSource {
    /// Whether this evidence may decide `activity`. Only the live
    /// process's status may call a running session quiet; tmux or the pid
    /// probe proves only that a process is starting or gone.
    pub fn decides(self, activity: &Activity) -> bool {
        match self {
            Self::Live => true,
            Self::Process => matches!(activity, Activity::Starting | Activity::Exited { .. }),
            Self::Transcript | Self::Restored => false,
        }
    }
}

/// Why a decider keeps a session (`C`) or a stack (`S`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeptReason {
    Attached,
    Working,
    AwaitingUser(Ask),
    Errored,
    Starting,
    /// Background tasks run now.
    Background,
    /// A wake, a loop or an auto-resume will start a turn later.
    Scheduled,
    /// Whether anything is pending is not known.
    PendingUnknown(PendingUnknown),
    Queued,
    Draft,
    /// A close waits for its compaction.
    Closing,
    /// The state is not known, or rests on a transcript or a saved
    /// snapshot rather than the live process.
    Unknown,
    Exited,
}

/// Why an automation waits for a session (`SessionState::automation_hold`,
/// `SessionState::input_hold`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutomationHold {
    pub reason: KeptReason,
    /// Nothing wt can see will end it: an unknown state, a session that
    /// does not finish starting, a loop, a queue that does not drain. Such
    /// a hold is told once after an hour; a turn, a prompt (which the row
    /// already shows) or background tasks that end are not.
    pub unresolved: bool,
}

impl KeptReason {
    pub fn text(self) -> &'static str {
        match self {
            Self::Attached => "a terminal is attached",
            Self::Working => "working",
            Self::AwaitingUser(ask) => ask.waiting(),
            Self::Errored => "stopped on an error",
            Self::Starting => "still starting",
            Self::Background => "running background work",
            Self::Scheduled => "has a scheduled wake",
            Self::PendingUnknown(why) => why.words(),
            Self::Queued => "has a queued message",
            Self::Draft => "has an unsent draft",
            Self::Closing => "closing after compaction",
            Self::Unknown => "state unknown",
            Self::Exited => "not running",
        }
    }
}

impl SessionState {
    /// Evidence that may decide.
    fn decisive(&self) -> bool {
        self.source.decides(&self.activity)
    }

    /// Why pending work keeps it, if it does.
    fn pending_blocks(&self) -> Option<KeptReason> {
        match &self.pending {
            Pending::Unknown { why } => Some(KeptReason::PendingUnknown(*why)),
            Pending::Known(work) if work.running() > 0 => Some(KeptReason::Background),
            Pending::Known(work) if work.scheduled() => Some(KeptReason::Scheduled),
            Pending::Known(_) => None,
        }
    }

    /// Why `activity` keeps a running session, if it does: anything but a
    /// finished turn. `errored_quiet` lets an errored turn pass too.
    fn activity_blocks(&self, errored_quiet: bool) -> Option<KeptReason> {
        if !self.decisive() {
            return Some(KeptReason::Unknown);
        }
        match &self.activity {
            Activity::Finished => None,
            Activity::Errored { .. } if errored_quiet => None,
            Activity::Errored { .. } => Some(KeptReason::Errored),
            Activity::Starting => Some(KeptReason::Starting),
            Activity::Working { .. } => Some(KeptReason::Working),
            Activity::AwaitingUser { ask } => Some(KeptReason::AwaitingUser(ask.ask())),
            Activity::Unknown { .. } => Some(KeptReason::Unknown),
            Activity::Exited { .. } => Some(KeptReason::Exited),
        }
    }

    /// Why `C` keeps this session, or `None` when it may close it. Only a
    /// finished turn with nothing pending, on the live process's own
    /// status, with no terminal attached, nothing queued and no draft
    /// found. A question, approval or plan prompt and an error are kept.
    pub fn close_kept(&self) -> Option<KeptReason> {
        if self.attention.attached && !matches!(self.activity, Activity::Exited { .. }) {
            return Some(KeptReason::Attached);
        }
        if self.attention.closing && !matches!(self.activity, Activity::Exited { .. }) {
            return Some(KeptReason::Closing);
        }
        self.activity_blocks(false)
            .or_else(|| self.pending_blocks())
            .or_else(|| (self.attention.queued > 0).then_some(KeptReason::Queued))
            .or_else(|| (self.attention.draft == Some(true)).then_some(KeptReason::Draft))
    }

    /// Why wt does not ask this session to compact while it sits idle, or
    /// `None`: `C`'s rule, except that an attached terminal does not keep
    /// it. A compaction ends nothing a person is reading, and Claude Code
    /// compacts an idle conversation with a terminal attached too.
    pub fn compact_kept(&self) -> Option<KeptReason> {
        match self.close_kept() {
            Some(KeptReason::Attached) => {
                let mut unattached = self.clone();
                unattached.attention.attached = false;
                unattached.close_kept()
            }
            kept => kept,
        }
    }

    /// `C` may close it.
    pub fn closable(&self) -> bool {
        self.close_kept().is_none()
    }

    /// Why this session blocks an `S` restack of its stack, or `None`.
    /// A process that is gone never blocks. A running one passes only when
    /// its turn is over (finished, or stopped on an error) with nothing
    /// pending or queued, on the live process's own status. An attached
    /// terminal or a draft does not block: neither starts a turn.
    pub fn restack_blocks(&self) -> Option<KeptReason> {
        if matches!(self.activity, Activity::Exited { .. }) && self.decisive() {
            return None;
        }
        self.activity_blocks(true)
            .or_else(|| self.pending_blocks())
            .or_else(|| (self.attention.queued > 0).then_some(KeptReason::Queued))
    }

    /// Why this session keeps its worktree from cleanup, or `None`.
    /// Cleanup removes a landed worktree only when its agent is closed (the
    /// process is gone) or idle on the restack rule: its turn is over with
    /// nothing pending, queued or scheduled, on the live process's own
    /// status. Unlike `S` an attached terminal keeps it: removal kills the
    /// session someone may be reading. The owning host checks the same rule
    /// again under the remove lock.
    pub fn cleanup_kept(&self) -> Option<KeptReason> {
        if matches!(self.activity, Activity::Exited { .. }) && self.decisive() {
            return None;
        }
        if self.attention.attached {
            return Some(KeptReason::Attached);
        }
        self.restack_blocks()
    }

    /// `S` may restack under it.
    pub fn restackable(&self) -> bool {
        self.restack_blocks().is_none()
    }

    /// A message may be typed into it now (`wt send`, wakes, manager
    /// nudges). A working or finished session takes it: the harness queues
    /// typed input, and a scheduled wake does not change that. A prompt
    /// waiting on a person would take the text as its answer, and a
    /// starting one may be at a trust dialog, so both hold; so does an
    /// unknown state, which could be either, and a process that is gone.
    pub fn deliverable(&self) -> bool {
        self.decisive()
            && matches!(
                self.activity,
                Activity::Working { .. } | Activity::Finished | Activity::Errored { .. }
            )
    }

    /// Something is happening or will happen without anyone typing, for
    /// automation quiescence and `wt fleet`'s `busy`. Quiet means its
    /// turn is over (finished or errored) with nothing pending or queued,
    /// or its process is gone, on evidence that may decide. A session at a
    /// prompt counts as busy, as before: its turn is open.
    /// One rule with `S`: what may run under a restack is exactly what is
    /// quiet.
    pub fn busy(&self) -> bool {
        self.restack_blocks().is_some()
    }

    /// Why an automation that touches the worktree or needs the agent
    /// quiet (a rule action, a restack, a cleanup) waits for this session,
    /// or `None` when it may run. Strict on positive evidence of work: a
    /// turn in progress, a prompt waiting on a person, a session still
    /// starting, background tasks or a scheduled wake, a queued message,
    /// and an unknown state all hold. Unlike `busy` it accepts the
    /// harness's best reading where live status cannot be had (a finished
    /// turn read from the OpenCode database, a finished
    /// Claude turn whose pending work is not known): those were quiet for
    /// automations before the typed state, and holding on them would hold
    /// forever on evidence that never improves. `C` and `S` stay strict.
    pub fn automation_hold(&self) -> Option<AutomationHold> {
        let hold = |reason, unresolved| Some(AutomationHold { reason, unresolved });
        match &self.activity {
            Activity::Exited { .. } => None,
            Activity::Working { .. } => hold(KeptReason::Working, false),
            Activity::AwaitingUser { ask } => hold(KeptReason::AwaitingUser(ask.ask()), false),
            Activity::Starting => hold(KeptReason::Starting, true),
            Activity::Unknown { .. } => hold(KeptReason::Unknown, true),
            // A saved snapshot from before this process says nothing now.
            Activity::Finished | Activity::Errored { .. }
                if self.source == StateSource::Restored =>
            {
                hold(KeptReason::Unknown, true)
            }
            Activity::Finished | Activity::Errored { .. } => match &self.pending {
                Pending::Known(work) if work.running() > 0 => hold(KeptReason::Background, false),
                // A one-off wake fires and ends; a loop may never.
                Pending::Known(work) if work.scheduled() => hold(
                    KeptReason::Scheduled,
                    work.wakes.iter().any(|wake| wake.recurring),
                ),
                // Live status said it will continue by itself once a rate
                // limit resets: work to come, whenever that is.
                Pending::Unknown {
                    why: PendingUnknown::AutoResume,
                } => hold(KeptReason::PendingUnknown(PendingUnknown::AutoResume), true),
                _ if self.attention.queued > 0 => hold(KeptReason::Queued, true),
                _ => None,
            },
        }
    }

    /// Why a restack waits for this session: `restack_blocks`, the check
    /// the restack worker makes, so a fire the gate lets through is not
    /// refused after its pre-clean. Unresolved when nothing wt sees will end
    /// it (an unknown state or pending work, a start, a loop, a queue).
    pub fn restack_hold(&self) -> Option<AutomationHold> {
        let reason = self.restack_blocks()?;
        let unresolved = match reason {
            KeptReason::Working
            | KeptReason::AwaitingUser(_)
            | KeptReason::Background
            | KeptReason::Errored => false,
            KeptReason::Scheduled => matches!(
                &self.pending,
                Pending::Known(work) if work.wakes.iter().any(|wake| wake.recurring)
            ),
            _ => true,
        };
        Some(AutomationHold { reason, unresolved })
    }

    /// A turn runs or may: working, waiting on a person, starting, or not
    /// known. A finished turn with a loop, a wake or background work
    /// pending is not one; a prompt typed into it now is taken.
    pub fn turn_open(&self) -> bool {
        self.source == StateSource::Restored
            || matches!(
                self.activity,
                Activity::Working { .. }
                    | Activity::AwaitingUser { .. }
                    | Activity::Starting
                    | Activity::Unknown { .. }
            )
    }

    /// A state from a legacy word (`working`, `asking`, `polling`,
    /// `waiting`, `idle`, `abandoned`, any case), as older hosts and
    /// the harness's `DerivedState` send it; any other word is unknown.
    /// `live_status`: the word came from the live process's own status.
    /// Attention is left empty.
    pub fn from_legacy_word(word: &str, live_status: bool) -> Self {
        let source = if live_status {
            StateSource::Live
        } else {
            StateSource::Transcript
        };
        let unread = Pending::Unknown {
            why: PendingUnknown::NotRead,
        };
        let (activity, pending, source) = match word.to_ascii_lowercase().as_str() {
            "working" => (
                Activity::Working {
                    work: WorkKind::Turn,
                },
                unread,
                source,
            ),
            "asking" => (
                Activity::AwaitingUser {
                    ask: AskKind::Dialog,
                },
                unread,
                source,
            ),
            // Claude Code's `shell`: the turn is over and a background
            // shell task still runs.
            "polling" => (
                Activity::Finished,
                Pending::Known(PendingWork {
                    shells: 1,
                    ..PendingWork::NONE
                }),
                source,
            ),
            "waiting" if live_status => (Activity::Finished, Pending::NONE, source),
            "waiting" => (Activity::Finished, unread, source),
            "abandoned" => (
                Activity::Exited { mid_turn: true },
                Pending::NONE,
                StateSource::Process,
            ),
            "idle" => (
                Activity::Exited { mid_turn: false },
                Pending::NONE,
                StateSource::Process,
            ),
            _ => (
                Activity::Unknown {
                    why: UnknownWhy::Unproven,
                },
                unread,
                source,
            ),
        };
        SessionState {
            activity,
            pending,
            attention: Attention::default(),
            source,
            as_of: None,
        }
    }

    /// No automation that needs the agent quiet waits for it.
    pub fn quiet_for_automations(&self) -> bool {
        self.automation_hold().is_none()
    }

    /// Why an automation that only types into the session (a wake, a due
    /// check's wake, a prompt a rule sends) waits for it, or `None` when
    /// it may be typed now. The harness queues typed input during a turn,
    /// with background work running and with a loop or wake scheduled, so
    /// none of those hold. A prompt waiting on a person would take the text
    /// as its answer, a starting session may be at a trust dialog, and an
    /// unknown state could be either. A reading from a transcript or a
    /// rollout is taken as it is, for the reason `automation_hold` gives;
    /// a process that is gone is left to the delivery path.
    pub fn input_hold(&self) -> Option<AutomationHold> {
        let hold = |reason, unresolved| Some(AutomationHold { reason, unresolved });
        match &self.activity {
            Activity::AwaitingUser { ask } => hold(KeptReason::AwaitingUser(ask.ask()), false),
            Activity::Starting => hold(KeptReason::Starting, true),
            Activity::Unknown { .. } => hold(KeptReason::Unknown, true),
            _ if self.source == StateSource::Restored => hold(KeptReason::Unknown, true),
            _ => None,
        }
    }

    /// The state the session list shows, one hue each.
    pub fn list_state(&self) -> ListState {
        match &self.activity {
            Activity::Starting => ListState::Starting,
            Activity::Working {
                work: WorkKind::Compacting,
            } => ListState::Compacting,
            // Its close waits for the compaction that just ended. A person
            // with a terminal on it takes it back from that close.
            Activity::Working { .. } | Activity::Finished
                if self.attention.closing && !self.attention.attached =>
            {
                ListState::Compacting
            }
            Activity::Working { .. } => ListState::Working,
            Activity::AwaitingUser { .. } => ListState::AwaitingUser,
            Activity::Errored { .. } => ListState::Errored,
            Activity::Unknown { .. } => ListState::Unknown,
            Activity::Exited { mid_turn } => ListState::Exited {
                mid_turn: *mid_turn,
            },
            Activity::Finished => match &self.pending {
                Pending::Known(work) if !work.is_empty() => ListState::Pending,
                // Pending work not known still shows the finished turn:
                // the reason `C` keeps it is in the details.
                Pending::Known(_) | Pending::Unknown { .. } => ListState::Finished,
            },
        }
    }
}

/// The session list's states. An error wins over pending work: a
/// rate-limited turn that will auto-resume shows as stopped, and its
/// details give the resume time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum ListState {
    Working,
    /// Its harness compacts its conversation, however that started.
    Compacting,
    AwaitingUser,
    /// Its turn is over, and background work runs or a wake is scheduled.
    Pending,
    Finished,
    Errored,
    Starting,
    Unknown,
    #[serde(rename_all = "camelCase")]
    Exited {
        mid_turn: bool,
    },
}

impl ListState {
    /// Its serialized name (`awaiting-user`, `exited`, ...), for text.
    pub fn word(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Compacting => "compacting",
            Self::AwaitingUser => "awaiting-user",
            Self::Pending => "pending",
            Self::Finished => "finished",
            Self::Errored => "errored",
            Self::Starting => "starting",
            Self::Unknown => "unknown",
            Self::Exited { .. } => "exited",
        }
    }
}

/// The theme role each list state is drawn in. The TUI theme owns the
/// colours; the roles name its constants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteKey {
    /// Working: `ACCENT` for Claude, the brand's `_ALT` hue for others.
    Active,
    /// Compacting: `SESSION_COMPACTING`.
    Compacting,
    /// Waiting on you: `INFO`.
    Info,
    /// Background or scheduled work: `TEAL`.
    Teal,
    /// Finished, your turn: the harness brand colour.
    Brand,
    /// Stopped on an error or a rate limit: `WARN`.
    Warn,
    /// Starting: `FG_MID`.
    FgMid,
    /// Unknown: `ACCENT_ALT`.
    AccentAlt,
    /// Exited mid-turn: `ERR`.
    Err,
    /// Exited: `FG_DIM`.
    FgDim,
}

impl ListState {
    pub fn palette(self) -> PaletteKey {
        match self {
            Self::Working => PaletteKey::Active,
            Self::Compacting => PaletteKey::Compacting,
            Self::AwaitingUser => PaletteKey::Info,
            Self::Pending => PaletteKey::Teal,
            Self::Finished => PaletteKey::Brand,
            Self::Errored => PaletteKey::Warn,
            Self::Starting => PaletteKey::FgMid,
            Self::Unknown => PaletteKey::AccentAlt,
            Self::Exited { mid_turn: true } => PaletteKey::Err,
            Self::Exited { mid_turn: false } => PaletteKey::FgDim,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automations_hold_on_work_and_take_the_best_reading_a_harness_has() {
        let state = |activity, pending, source| SessionState {
            activity,
            pending,
            attention: Attention::default(),
            source,
            as_of: None,
        };
        let wake = |recurring| PendingWork {
            wakes: vec![Wake {
                next_at: None,
                recurring,
            }],
            ..PendingWork::NONE
        };
        let held = |state: &SessionState| {
            state
                .automation_hold()
                .map(|hold| (hold.reason, hold.unresolved))
        };
        let typed = |state: &SessionState| {
            state
                .input_hold()
                .map(|hold| (hold.reason, hold.unresolved))
        };
        // OpenCode: a finished turn from its database is
        // quiet for automations, though S and busy() stay strict.
        for quiet in [
            state(Activity::Finished, Pending::NONE, StateSource::Transcript),
            state(
                Activity::Finished,
                Pending::Unknown {
                    why: PendingUnknown::Unsupported,
                },
                StateSource::Transcript,
            ),
            state(
                Activity::Finished,
                Pending::Unknown {
                    why: PendingUnknown::NoHooks,
                },
                StateSource::Live,
            ),
            state(
                Activity::Errored {
                    error: ErrorKind::Server,
                },
                Pending::NONE,
                StateSource::Live,
            ),
            state(
                Activity::Exited { mid_turn: false },
                Pending::NONE,
                StateSource::Process,
            ),
        ] {
            assert_eq!(held(&quiet), None, "{quiet:?}");
            assert!(quiet.quiet_for_automations());
        }
        assert!(state(Activity::Finished, Pending::NONE, StateSource::Transcript).busy());
        for (busy, reason) in [
            (
                state(
                    Activity::Working {
                        work: WorkKind::Turn,
                    },
                    Pending::NONE,
                    StateSource::Live,
                ),
                (KeptReason::Working, false),
            ),
            (
                state(
                    Activity::AwaitingUser { ask: AskKind::Plan },
                    Pending::NONE,
                    StateSource::Live,
                ),
                (KeptReason::AwaitingUser(Ask::Plan), false),
            ),
            (
                state(Activity::Starting, Pending::NONE, StateSource::Process),
                (KeptReason::Starting, true),
            ),
            (
                state(
                    Activity::Unknown {
                        why: UnknownWhy::Unproven,
                    },
                    Pending::NONE,
                    StateSource::Live,
                ),
                (KeptReason::Unknown, true),
            ),
            (
                state(
                    Activity::Finished,
                    Pending::Known(PendingWork {
                        shells: 1,
                        ..PendingWork::NONE
                    }),
                    StateSource::Live,
                ),
                (KeptReason::Background, false),
            ),
            (
                state(
                    Activity::Finished,
                    Pending::Known(wake(false)),
                    StateSource::Live,
                ),
                (KeptReason::Scheduled, false),
            ),
            (
                state(
                    Activity::Finished,
                    Pending::Known(wake(true)),
                    StateSource::Live,
                ),
                (KeptReason::Scheduled, true),
            ),
            (
                state(Activity::Finished, Pending::NONE, StateSource::Restored),
                (KeptReason::Unknown, true),
            ),
            // A rate limit it continues after by itself.
            (
                state(
                    Activity::Errored {
                        error: ErrorKind::RateLimit,
                    },
                    Pending::Unknown {
                        why: PendingUnknown::AutoResume,
                    },
                    StateSource::Live,
                ),
                (KeptReason::PendingUnknown(PendingUnknown::AutoResume), true),
            ),
        ] {
            assert_eq!(held(&busy), Some(reason), "{busy:?}");
        }
        // Typing into it: a loop, a wake, background work and a turn all
        // take queued input; only a person's prompt, a start and an unknown
        // state hold.
        for takes in [
            state(
                Activity::Finished,
                Pending::Known(wake(true)),
                StateSource::Live,
            ),
            state(
                Activity::Working {
                    work: WorkKind::Turn,
                },
                Pending::NONE,
                StateSource::Live,
            ),
            state(
                Activity::Finished,
                Pending::Unknown {
                    why: PendingUnknown::NoHooks,
                },
                StateSource::Live,
            ),
            state(Activity::Finished, Pending::NONE, StateSource::Transcript),
        ] {
            assert_eq!(typed(&takes), None, "{takes:?}");
        }
        assert_eq!(
            typed(&state(
                Activity::AwaitingUser {
                    ask: AskKind::Question
                },
                Pending::NONE,
                StateSource::Live
            )),
            Some((KeptReason::AwaitingUser(Ask::Question), false))
        );
        assert_eq!(
            typed(&state(
                Activity::Unknown {
                    why: UnknownWhy::NotRead
                },
                Pending::NONE,
                StateSource::Live
            )),
            Some((KeptReason::Unknown, true))
        );
    }

    fn activities() -> Vec<Activity> {
        let mut all = vec![
            Activity::Starting,
            Activity::Finished,
            Activity::Exited { mid_turn: false },
            Activity::Exited { mid_turn: true },
        ];
        all.extend(
            [
                WorkKind::Turn,
                WorkKind::Command { tool: None },
                WorkKind::Command {
                    tool: Some("Bash".into()),
                },
                WorkKind::Subagent,
                WorkKind::Compacting,
            ]
            .map(|work| Activity::Working { work }),
        );
        all.extend(
            [
                AskKind::Permission { tool: None },
                AskKind::Permission {
                    tool: Some("Write".into()),
                },
                AskKind::Question,
                AskKind::Plan,
                AskKind::Dialog,
            ]
            .map(|ask| Activity::AwaitingUser { ask }),
        );
        all.extend(
            [
                ErrorKind::RateLimit,
                ErrorKind::Authentication,
                ErrorKind::Billing,
                ErrorKind::Server,
                ErrorKind::ModelNotFound,
                ErrorKind::Other,
            ]
            .map(|error| Activity::Errored { error }),
        );
        all.extend(
            [
                UnknownWhy::NotRead,
                UnknownWhy::Unproven,
                UnknownWhy::Unrecognized,
                UnknownWhy::Unsupported,
                UnknownWhy::Ambiguous,
            ]
            .map(|why| Activity::Unknown { why }),
        );
        all
    }

    fn pendings() -> Vec<Pending> {
        let wake = |recurring| Wake {
            next_at: Some(1),
            recurring,
        };
        let mut all = vec![
            Pending::NONE,
            Pending::Known(PendingWork {
                shells: 1,
                ..PendingWork::NONE
            }),
            Pending::Known(PendingWork {
                agents: 2,
                ..PendingWork::NONE
            }),
            Pending::Known(PendingWork {
                monitors: 1,
                ..PendingWork::NONE
            }),
            Pending::Known(PendingWork {
                wakes: vec![wake(false)],
                ..PendingWork::NONE
            }),
            Pending::Known(PendingWork {
                wakes: vec![wake(true), wake(false)],
                ..PendingWork::NONE
            }),
            Pending::Known(PendingWork {
                resume_at: Some(5),
                ..PendingWork::NONE
            }),
        ];
        all.extend(
            [
                PendingUnknown::NoHooks,
                PendingUnknown::NotObserved,
                PendingUnknown::NotRead,
                PendingUnknown::Unsupported,
            ]
            .map(|why| Pending::Unknown { why }),
        );
        all
    }

    fn attentions() -> Vec<Attention> {
        let mut all = Vec::new();
        for attached in [false, true] {
            for queued in [0, 1] {
                for draft in [None, Some(false), Some(true)] {
                    all.push(Attention {
                        attached,
                        queued,
                        draft,
                        closing: false,
                    });
                }
            }
        }
        all
    }

    const SOURCES: [StateSource; 4] = [
        StateSource::Live,
        StateSource::Process,
        StateSource::Transcript,
        StateSource::Restored,
    ];

    /// Every combination of the four axes.
    fn every_state() -> Vec<SessionState> {
        let mut all = Vec::new();
        for activity in activities() {
            for pending in pendings() {
                for attention in attentions() {
                    for source in SOURCES {
                        all.push(SessionState {
                            activity: activity.clone(),
                            pending: pending.clone(),
                            attention: attention.clone(),
                            source,
                            as_of: Some(0),
                        });
                    }
                }
            }
        }
        all
    }

    fn exited_proven(state: &SessionState) -> bool {
        matches!(state.activity, Activity::Exited { .. })
            && matches!(state.source, StateSource::Live | StateSource::Process)
    }

    fn turn_over_live(state: &SessionState) -> bool {
        state.source == StateSource::Live
            && matches!(
                state.activity,
                Activity::Finished | Activity::Errored { .. }
            )
            && state.pending == Pending::NONE
            && state.attention.queued == 0
    }

    #[test]
    fn closable_is_only_a_quiet_finished_turn_on_live_status() {
        for state in every_state() {
            let expected = state.source == StateSource::Live
                && state.activity == Activity::Finished
                && state.pending == Pending::NONE
                && !state.attention.attached
                && state.attention.queued == 0
                && state.attention.draft != Some(true);
            assert_eq!(state.closable(), expected, "{state:?}");
            assert_eq!(state.close_kept().is_none(), expected, "{state:?}");
        }
    }

    #[test]
    fn restackable_is_a_gone_process_or_a_quiet_ended_turn_on_live_status() {
        for state in every_state() {
            let expected = exited_proven(&state) || turn_over_live(&state);
            assert_eq!(state.restackable(), expected, "{state:?}");
            assert_eq!(state.restack_blocks().is_none(), expected, "{state:?}");
        }
    }

    #[test]
    fn cleanup_takes_a_gone_process_or_a_quiet_ended_turn_with_no_terminal() {
        for state in every_state() {
            let expected =
                exited_proven(&state) || (turn_over_live(&state) && !state.attention.attached);
            assert_eq!(state.cleanup_kept().is_none(), expected, "{state:?}");
        }
    }

    #[test]
    fn busy_is_everything_that_is_not_quiet() {
        for state in every_state() {
            let quiet = exited_proven(&state) || turn_over_live(&state);
            assert_eq!(state.busy(), !quiet, "{state:?}");
        }
    }

    #[test]
    fn deliverable_is_a_live_session_that_is_not_at_a_prompt() {
        for state in every_state() {
            let expected = state.source == StateSource::Live
                && matches!(
                    state.activity,
                    Activity::Working { .. } | Activity::Finished | Activity::Errored { .. }
                );
            assert_eq!(state.deliverable(), expected, "{state:?}");
        }
    }

    #[test]
    fn unknown_is_always_safe() {
        for state in every_state() {
            let unknown_activity = matches!(state.activity, Activity::Unknown { .. });
            let unproven = matches!(
                state.source,
                StateSource::Transcript | StateSource::Restored
            );
            let unknown_pending = matches!(state.pending, Pending::Unknown { .. })
                && !matches!(state.activity, Activity::Exited { .. });
            if unknown_activity || unproven || unknown_pending {
                assert!(!state.closable(), "{state:?}");
                assert!(!state.restackable(), "{state:?}");
                assert!(state.busy(), "{state:?}");
            }
            if unknown_activity || unproven {
                assert!(!state.deliverable(), "{state:?}");
            }
        }
    }

    #[test]
    fn a_prompt_an_error_or_pending_work_keeps_the_session_from_c() {
        let live = |activity, pending| SessionState {
            activity,
            pending,
            attention: Attention::default(),
            source: StateSource::Live,
            as_of: None,
        };
        let finished = |pending| live(Activity::Finished, pending);
        assert_eq!(
            live(Activity::AwaitingUser { ask: AskKind::Plan }, Pending::NONE).close_kept(),
            Some(KeptReason::AwaitingUser(Ask::Plan))
        );
        let errored = live(
            Activity::Errored {
                error: ErrorKind::RateLimit,
            },
            Pending::NONE,
        );
        assert_eq!(errored.close_kept(), Some(KeptReason::Errored));
        assert!(errored.restackable());
        let shell = Pending::Known(PendingWork {
            shells: 1,
            wakes: vec![Wake {
                next_at: None,
                recurring: true,
            }],
            ..PendingWork::NONE
        });
        assert_eq!(finished(shell).close_kept(), Some(KeptReason::Background));
        let wake = Pending::Known(PendingWork {
            wakes: vec![Wake {
                next_at: None,
                recurring: false,
            }],
            ..PendingWork::NONE
        });
        let scheduled = finished(wake);
        assert_eq!(scheduled.close_kept(), Some(KeptReason::Scheduled));
        assert_eq!(scheduled.restack_blocks(), Some(KeptReason::Scheduled));
        assert!(scheduled.busy());
        assert!(scheduled.deliverable());
        let hookless = finished(Pending::Unknown {
            why: PendingUnknown::NoHooks,
        });
        assert_eq!(
            hookless.close_kept().map(KeptReason::text),
            Some("may have a scheduled wake (launched without wt's hooks)")
        );
        let mut attached = finished(Pending::NONE);
        attached.attention.attached = true;
        assert_eq!(attached.close_kept(), Some(KeptReason::Attached));
        assert!(attached.restackable());
        let mut transcript = finished(Pending::NONE);
        transcript.source = StateSource::Transcript;
        assert_eq!(transcript.close_kept(), Some(KeptReason::Unknown));
        let starting = SessionState {
            source: StateSource::Process,
            ..live(Activity::Starting, Pending::NONE)
        };
        assert_eq!(starting.close_kept(), Some(KeptReason::Starting));
    }

    /// A session whose close waits for its compaction is never offered for
    /// closing again, and reads as compacting until it closes, the gap
    /// after the compaction ends included.
    #[test]
    fn a_session_closing_after_compaction_is_kept_and_reads_as_compacting() {
        let closing = |activity| SessionState {
            activity,
            pending: Pending::NONE,
            attention: Attention {
                closing: true,
                ..Attention::default()
            },
            source: StateSource::Live,
            as_of: None,
        };
        let compacting = closing(Activity::Working {
            work: WorkKind::Compacting,
        });
        assert_eq!(compacting.close_kept(), Some(KeptReason::Closing));
        assert_eq!(compacting.list_state(), ListState::Compacting);
        let compacted = closing(Activity::Finished);
        assert_eq!(compacted.close_kept(), Some(KeptReason::Closing));
        assert_eq!(compacted.list_state(), ListState::Compacting);
        assert_eq!(KeptReason::Closing.text(), "closing after compaction");
        // Restack and delivery read the activity alone.
        assert!(compacted.restackable());
        assert!(compacted.deliverable());
        let gone = closing(Activity::Exited { mid_turn: false });
        assert_eq!(gone.close_kept(), Some(KeptReason::Exited));
        // An attached terminal cancels the close: it never reads as closing.
        let mut attached = closing(Activity::Finished);
        attached.attention.attached = true;
        assert_eq!(attached.close_kept(), Some(KeptReason::Attached));
        assert_eq!(attached.list_state(), ListState::Finished);
    }

    #[test]
    fn list_state_and_palette() {
        let state = |activity, pending| {
            SessionState {
                activity,
                pending,
                attention: Attention::default(),
                source: StateSource::Live,
                as_of: None,
            }
            .list_state()
        };
        let shells = Pending::Known(PendingWork {
            shells: 1,
            ..PendingWork::NONE
        });
        let resume = Pending::Known(PendingWork {
            resume_at: Some(9),
            ..PendingWork::NONE
        });
        let no_hooks = Pending::Unknown {
            why: PendingUnknown::NoHooks,
        };
        let cases = [
            (Activity::Starting, Pending::NONE, ListState::Starting),
            (
                Activity::Working {
                    work: WorkKind::Compacting,
                },
                shells.clone(),
                ListState::Compacting,
            ),
            (
                Activity::Working {
                    work: WorkKind::Turn,
                },
                Pending::NONE,
                ListState::Working,
            ),
            (
                Activity::AwaitingUser {
                    ask: AskKind::Question,
                },
                shells.clone(),
                ListState::AwaitingUser,
            ),
            (Activity::Finished, Pending::NONE, ListState::Finished),
            (Activity::Finished, no_hooks, ListState::Finished),
            (Activity::Finished, shells, ListState::Pending),
            (Activity::Finished, resume.clone(), ListState::Pending),
            (
                Activity::Errored {
                    error: ErrorKind::RateLimit,
                },
                resume,
                ListState::Errored,
            ),
            (
                Activity::Unknown {
                    why: UnknownWhy::Unproven,
                },
                Pending::NONE,
                ListState::Unknown,
            ),
            (
                Activity::Exited { mid_turn: true },
                Pending::NONE,
                ListState::Exited { mid_turn: true },
            ),
        ];
        for (activity, pending, expected) in cases {
            assert_eq!(
                state(activity.clone(), pending.clone()),
                expected,
                "{activity:?} {pending:?}"
            );
        }
        let palette = [
            (ListState::Working, PaletteKey::Active),
            (ListState::Compacting, PaletteKey::Compacting),
            (ListState::AwaitingUser, PaletteKey::Info),
            (ListState::Pending, PaletteKey::Teal),
            (ListState::Finished, PaletteKey::Brand),
            (ListState::Errored, PaletteKey::Warn),
            (ListState::Starting, PaletteKey::FgMid),
            (ListState::Unknown, PaletteKey::AccentAlt),
            (ListState::Exited { mid_turn: true }, PaletteKey::Err),
            (ListState::Exited { mid_turn: false }, PaletteKey::FgDim),
        ];
        for (list, key) in palette {
            assert_eq!(list.palette(), key, "{list:?}");
        }
    }

    #[test]
    fn serialized_names_are_stable() {
        let state = SessionState {
            activity: Activity::Working {
                work: WorkKind::Command {
                    tool: Some("Bash".into()),
                },
            },
            pending: Pending::Known(PendingWork {
                shells: 1,
                wakes: vec![Wake {
                    next_at: Some(7),
                    recurring: true,
                }],
                resume_at: Some(8),
                ..PendingWork::NONE
            }),
            attention: Attention {
                attached: true,
                queued: 2,
                draft: None,
                closing: false,
            },
            source: StateSource::Live,
            as_of: Some(3),
        };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "activity": {"state": "working", "work": {"kind": "command", "tool": "Bash"}},
                "pending": {
                    "state": "known", "shells": 1, "agents": 0, "monitors": 0,
                    "wakes": [{"nextAt": 7, "recurring": true}], "resumeAt": 8
                },
                "attention": {"attached": true, "queued": 2},
                "source": "live",
                "asOf": 3
            })
        );
        assert_eq!(serde_json::from_value::<SessionState>(json).unwrap(), state);
        let names = [
            (Activity::Starting, r#"{"state":"starting"}"#),
            (Activity::Finished, r#"{"state":"finished"}"#),
            (
                Activity::AwaitingUser {
                    ask: AskKind::Permission { tool: None },
                },
                r#"{"state":"awaiting-user","ask":{"kind":"permission"}}"#,
            ),
            (
                Activity::Errored {
                    error: ErrorKind::ModelNotFound,
                },
                r#"{"state":"errored","error":"model-not-found"}"#,
            ),
            (
                Activity::Unknown {
                    why: UnknownWhy::NotRead,
                },
                r#"{"state":"unknown","why":"not-read"}"#,
            ),
            (
                Activity::Exited { mid_turn: true },
                r#"{"state":"exited","midTurn":true}"#,
            ),
        ];
        for (activity, text) in names {
            assert_eq!(serde_json::to_string(&activity).unwrap(), text);
            assert_eq!(serde_json::from_str::<Activity>(text).unwrap(), activity);
        }
        assert_eq!(
            serde_json::to_string(&Pending::Unknown {
                why: PendingUnknown::NoHooks
            })
            .unwrap(),
            r#"{"state":"unknown","why":"no-hooks"}"#
        );
        assert_eq!(
            serde_json::to_string(&ListState::AwaitingUser).unwrap(),
            r#"{"state":"awaiting-user"}"#
        );
        assert_eq!(
            serde_json::from_str::<Activity>(r#"{"state":"errored","error":"quota-gone"}"#)
                .unwrap(),
            Activity::Errored {
                error: ErrorKind::Other
            }
        );
    }

    #[test]
    fn a_restack_waits_on_what_the_restack_worker_refuses() {
        let state = |activity, pending| SessionState {
            activity,
            pending,
            attention: Attention::default(),
            source: StateSource::Live,
            as_of: None,
        };
        let hookless = state(
            Activity::Finished,
            Pending::Unknown {
                why: PendingUnknown::NoHooks,
            },
        );
        // Quiet for a shell action, not for a restack.
        assert!(hookless.quiet_for_automations());
        assert_eq!(
            hookless.restack_hold(),
            Some(AutomationHold {
                reason: KeptReason::PendingUnknown(PendingUnknown::NoHooks),
                unresolved: true,
            })
        );
        assert_eq!(
            state(
                Activity::Working {
                    work: WorkKind::Turn
                },
                Pending::NONE
            )
            .restack_hold()
            .map(|hold| hold.unresolved),
            Some(false)
        );
        assert_eq!(
            state(Activity::Finished, Pending::NONE).restack_hold(),
            None
        );
    }

    #[test]
    fn a_loop_between_turns_has_no_turn_open() {
        let looping = SessionState {
            activity: Activity::Finished,
            pending: Pending::Known(PendingWork {
                wakes: vec![Wake {
                    next_at: None,
                    recurring: true,
                }],
                ..PendingWork::NONE
            }),
            attention: Attention::default(),
            source: StateSource::Live,
            as_of: None,
        };
        assert!(!looping.turn_open());
        assert!(looping.busy());
        assert!(SessionState::from_legacy_word("working", true).turn_open());
        assert_eq!(
            SessionState::from_legacy_word("Polling", true).list_state(),
            ListState::Pending
        );
        assert!(SessionState::from_legacy_word("waiting", true).closable());
        assert!(!SessionState::from_legacy_word("waiting", false).closable());
        assert_eq!(
            SessionState::from_legacy_word("sleeping", true).activity,
            Activity::Unknown {
                why: UnknownWhy::Unproven
            }
        );
    }
}
