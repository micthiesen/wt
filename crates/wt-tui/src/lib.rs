//! Event-driven terminal presentation of `wt-board`'s model: cursor, panes,
//! modals and keys, and drawing them. The input loop receives prepared
//! snapshots and sends typed requests; repository, service and process work
//! lives outside this crate, sessions included (`SessionRunner`). It
//! re-exports the `wt-board` items its callers use.

mod badges;
#[cfg(test)]
mod cleanup_review_tests;
mod editor;
mod feed_lines;
mod help;
mod history;
mod model;
mod mouse;
mod output;
mod refresh_wave;
mod render;
pub use session_state::{with_input_word, words as session_words};
mod terminal;
mod terminal_probe;
mod theme;

use wt_board::{actions, cleanup, glyphs, menus, mutations, session_state};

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
pub use badges::harness_glyph;
pub use editor::LineEditor;
pub use menus::idle::{MANAGER_NAME as IDLE_MANAGER_NAME, idle_sessions};
pub use menus::palette::{
    ActionCatalog, ActionDelivery, ActionEntry, ActionFacts, ActionRequirement, ActionRowSeen,
    ActionSeen, ActionState, ActiveRunView, ArgValue, Blocker, CUSTOM_ACTION_ID,
    DEV_LOGS_ACTION_ID, DEV_STOP_ACTION_ID, OPEN_EDITOR_ACTION_ID, PrFact, blocker,
    reserved_keys as reserved_action_keys, slot_name,
};
pub use menus::sessions::{harness_label, offers_full_permissions, session_value, terminal_label};
pub use menus::{LoadingOverlay, LocalMenu, Menu, session_menu_key};
pub use model::{
    AttentionLine, AutomationQueueView, AutomationRecordView, AutomationRunView, AutomationsView,
    Board, BoardRow, BoardSection, BusyView, CheckState, DiffStat, DisplayPolicy, GitPresentation,
    GuideView, HostChoice, Interaction, LANDED_SECTION, LANDED_TITLE, LATER_PREFIX, LATER_TITLE,
    LandingKind, LiveSlotView, LocalStamp, MergeQueueView, Model, NoteView, OWED_BLOCK_PREFIX,
    OtherPrView, OwedBlock, OwedView, PairConflictView, PerfGroupView, PerfProcessView, PerfTone,
    PerfView, PrCommentView, PrPresentation, PreparedDetailGroup, RemovalView, RemovedHistoryRow,
    RemovedHistorySnapshot, ReviewBotView, ReviewState, RoutineLastView, RoutineView,
    SectionRollup, SessionMenuEntry, SessionView, TerminalSlotView, TitleSource, UsageItem,
    WatchActionKind, WatchConditionView, WatchTruth, WatchView, WorkPresentation, WorkRiskCount,
    WorkStateCount, owed_block_refusal,
};
pub use mutations::{
    AUTO_MERGE_ACTION_ID, Burst, Effect, GithubChange, LayoutChange, LifecycleChange, MutationKind,
    ReorderStep, RowChange, SETTLING_DOMAINS, STATUS_SORT_PINS, StackMeeting, UiMutation,
    plan_reorder, reorder_refusal, stack_meeting, unit_at_creation_position, unit_rank,
};
pub use terminal::{BoardOptions, Relaunch, SessionRunner, run, run_with_palette_probe};

/// Fixtures for other crates' tests.
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing {
    /// A board with every shape the renderer draws, for `rows` worktrees.
    pub fn busy_board(rows: usize) -> crate::Board {
        wt_board::testing::busy_board(rows)
    }

    /// Begin `action` as request `id`, as a key that sent it would.
    pub fn begin(model: &mut crate::Model, id: u64, action: &crate::UiAction) {
        model.begin_action(id, action);
    }

    /// Use `clock` as the controller's, as the terminal does with its
    /// endpoint's.
    pub fn set_clock(model: &mut crate::Model, clock: crate::ControllerClock) {
        model.controller_clock = clock;
    }

    /// Begin `mutation` as request `id` in `pending`, as the model does.
    pub fn begin_mutation(
        pending: &mut wt_runtime::Pending<crate::Board, crate::UiMutation>,
        id: u64,
        mutation: crate::UiMutation,
        now: tokio::time::Instant,
    ) {
        crate::mutations::begin(pending, id, mutation, now);
    }

    /// Whether request `id`'s change is still shown as pending.
    pub fn is_pending(model: &crate::Model, id: u64) -> bool {
        model.pending.contains(id)
    }
}
#[doc(hidden)]
pub use terminal_probe::{decode_terminal_probe_bytes, decode_terminal_probe_chunks};
