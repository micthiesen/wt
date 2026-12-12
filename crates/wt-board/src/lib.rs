//! The board model and the action protocol: the snapshot the engine prepares
//! for a board, the requests a board sends its host and their witnesses, and
//! the menus and optimistic changes built from the board alone. Data only;
//! drawing it is `wt-tui`'s.

pub mod actions;
pub mod board;
pub mod cleanup;
pub mod glyphs;
pub mod menus;
pub mod mutations;
mod os_text;
pub mod session_state;
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing;

pub use actions::{
    ActionController, ActionSurface, CleanupTarget, ConfirmAction, ControllerClock,
    CreatePlacement, CreatePlan, CreationPlacementAccepted, CreationPrepared, CreationTitle,
    FailedRemovalSeen, HandoffCommand, HandoffExit, HandoffStep, IdleKind, IdleScope, IdleSession,
    LiveSessionIdentity, NotifyChange, PickerAction, PickerOption, PrPin, RemovalRevision,
    RemovalSeen, ReplyOutcome, RestackHandoff, RestackMember, RestackUnit, ReviewerOption, Seen,
    SelectedRow, SessionMode, SessionSelection, SessionTarget, StatusClaim, TextAction, UiAction,
    UiActions, UiEvent, UiEventKind, UiModal, UiReply, UiRequest, UrlKind, ViewState,
    action_channel, action_channel_with_replies,
};
pub use board::{
    ActivityLine, AttentionLine, AutomationQueueView, AutomationRecordView, AutomationRunView,
    AutomationsView, Board, BoardRow, BoardSection, BusyView, CheckState, ContributorView,
    DiffStat, DisplayPolicy, GitPresentation, GuideView, HostChoice, LANDED_SECTION, LANDED_TITLE,
    LandingKind, LiveSlotView, LocalStamp, MergeQueueView, OWED_BLOCK_PREFIX, OtherPrView,
    OwedBlock, OwedView, PerfGroupView, PerfProcessView, PerfTone, PerfView, PrCommentView,
    PrPresentation, PreparedDetailGroup, RecentSection, ReleaseView, RemovalView,
    RemovedHistoryRow, RemovedHistorySnapshot, ReviewBotView, ReviewRequestRow, ReviewState,
    ReviewerPool, SectionRollup, SessionMenuEntry, SessionView, SuggestedReviewerView,
    TerminalSlotView, TitleSource, UsageItem, WatchActionKind, WatchConditionView, WatchTruth,
    WatchView, WorkPresentation, WorkRiskCount, WorkStateCount, owed_block_refusal,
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
