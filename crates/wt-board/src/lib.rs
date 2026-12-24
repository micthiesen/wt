//! The board model and the action protocol: the snapshot the engine prepares
//! for a board, the requests a board sends its host and their witnesses, and
//! the menus and optimistic changes built from the board alone. Data only, no
//! I/O and no Ratatui or Crossterm: the crates that prepare the board use
//! this one and never `wt-tui`, which draws it.

pub mod actions;
pub mod board;
pub mod cleanup;
pub mod glyphs;
pub mod menus;
pub mod mutations;
mod os_text;
pub mod repos;
pub mod session_state;
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing;

pub use actions::{
    ActionController, ActionSurface, CleanupTarget, ConfirmAction, ControllerClock,
    CreatePlacement, CreatePlan, CreationPlacementAccepted, CreationPrepared, CreationTitle,
    FailedRemovalSeen, HandoffCommand, HandoffExit, HandoffStep, IdleKind, IdleScope, IdleSession,
    LiveSessionIdentity, PickerAction, PickerOption, PrPin, RemovalRevision, RemovalSeen,
    ReplyOutcome, RestackHandoff, RestackMember, RestackUnit, RoutineChange, RoutineSeen, Seen,
    SelectedRow, SessionMode, SessionSelection, SessionTarget, StatusClaim, TextAction, UiAction,
    UiActions, UiEvent, UiEventKind, UiModal, UiReply, UiRequest, UrlKind, ViewState,
    action_channel, action_channel_with_replies, command_line,
};
pub use board::{
    AttentionLine, AutomationQueueView, AutomationRecordView, AutomationRunView, AutomationsView,
    Board, BoardRow, BoardSection, BusyView, CheckState, DiffStat, DisplayPolicy, GitPresentation,
    GuideView, HostChoice, LANDED_SECTION, LANDED_TITLE, LATER_PREFIX, LATER_TITLE, LandingKind,
    LiveSlotView, LocalStamp, MergeQueueView, NoteView, OWED_BLOCK_PREFIX, OtherPrView, OwedBlock,
    OwedView, PairConflictView, PerfGroupView, PerfProcessView, PerfTone, PerfView, PrCommentView,
    PrPresentation, PreparedDetailGroup, ProvidedView, RecentSection, ReleaseView, RemovalView,
    RemovedHistoryRow, RemovedHistorySnapshot, ReviewBotView, ReviewState, RoutineLastView,
    RoutineView, SectionRollup, SessionMenuEntry, SessionView, TerminalSlotView, TitleSource,
    UsageItem, WatchActionKind, WatchConditionView, WatchTruth, WatchView, WorkPresentation,
    WorkRiskCount, WorkStateCount, owed_block_refusal,
};
pub use glyphs::harness_glyph;
pub use menus::idle::{MANAGER_NAME as IDLE_MANAGER_NAME, idle_sessions};
pub use menus::palette::{
    ActionCatalog, ActionDelivery, ActionEntry, ActionFacts, ActionRequirement, ActionRowSeen,
    ActionSeen, ActionState, ActiveRunView, ArgValue, Blocker, CUSTOM_ACTION_ID,
    DEV_LOGS_ACTION_ID, DEV_STOP_ACTION_ID, OPEN_EDITOR_ACTION_ID, PrFact, blocker,
    reserved_keys as reserved_action_keys, slot_name,
};
pub use menus::sessions::{harness_label, offers_full_permissions, session_value, terminal_label};
pub use menus::{LoadingOverlay, LocalMenu, Menu, session_menu_key};
pub use mutations::{
    AUTO_MERGE_ACTION_ID, Burst, Effect, GithubChange, LayoutChange, LifecycleChange, MutationKind,
    ReorderStep, RowChange, SETTLING_DOMAINS, STATUS_SORT_PINS, StackMeeting, UiMutation,
    plan_reorder, reorder_refusal, stack_meeting, unit_at_creation_position, unit_rank,
};
pub use session_state::{with_input_word, words as session_words};
