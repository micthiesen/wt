//! Durable, repository-scoped state storage for wt: statuses, sections, fork
//! bases, removals, worktree IDs, watches, each worktree's history and what
//! the phone page holds (`web`). It is the authority for these, so nothing
//! rebuildable (a query cache, a source snapshot, an event observation)
//! belongs here, and no refresh clears it.
//!
//! `Store` is synchronous and owns its SQLite connection. Callers that need
//! asynchronous behavior should move it to a dedicated database thread rather
//! than hold an async mutex while SQLite performs I/O.

mod babysat;
mod comments_seen;
mod events;
mod ids;
mod maintenance;
mod migrations;
mod mutations;
mod owed;
mod provided;
mod release_seen;
mod routines;
mod sessions;
mod set_aside;
mod stamps;
mod store;
mod titles;
mod types;
mod watches;
mod web;

pub use babysat::{BabysatRecord, stored_babysat};
pub use comments_seen::{CommentsSeen, stored_comments_seen};
pub use events::{
    WORKTREE_EVENT_CHECKS_MAX, WORKTREE_EVENT_MAX_AGE_MS, WORKTREE_EVENTS_PER_SLUG,
    bound_worktree_event,
};
pub use ids::{last_worktree_id, last_worktree_ids, stored_worktree_id, stored_worktree_ids};
pub use maintenance::{RedatedCheck, SLUG_RECORD_MAX_AGE_MS, prunable_slug_records};
pub use migrations::{
    CURRENT_WT_STATE_VERSION, MigrationOutcome, migrate_wt_state, raw_wt_state_version,
};
pub use mutations::{
    BaseUpdate, ClearFailedRemoval, GATE_ORIGIN, Join, LayoutChanged, RemovedSettle,
    SECTION_MEMORY_MS, SECTIONS_USED, SeenToggle, ShownSection, ShownUnit, is_merged_removal,
    only_checks_left, section_last_used, stored_global_pause, stored_work_status,
    verification_owed_at_removal, work_status_event,
};
pub use owed::{
    CheckTargets, ChecksClosed, DisplacedCheck, LANDING_COMMIT_OID, OwedClosed,
    RemovedChecksClosed, WakeCompletion, kept_checks_lost, removed_due_untold, removed_landing,
    removed_owed_items, stored_owed,
};
pub use provided::{AdoptedCheck, LandedPr, stored_provided};
pub use release_seen::{ReleaseSeen, stored_release_seen};
pub use routines::{stored_routine_run, stored_routines};
pub use sessions::{
    ConversationSwap, SLOT_SLUGS, SlotConversation, TargetSessions, conversation_key,
};
pub use set_aside::{stored_back_today, stored_set_aside};
pub use stamps::{stored_pending_stamp, stored_stamp};
pub use store::{Store, StoreError};
pub use titles::{TitleSource, TitleWrite, sentence_case, stored_title};
pub use types::{
    GuideRecord, MergeEdge, RemovedWorktree, RepositoryIdentity, WorkStatusRecord, WorkStatusWrite,
    WtState,
};
pub use watches::{
    MoveRefusal, NewWatch, UnblockDelivery, WatchRefusal, WatchSelector, cleared_gate,
    stored_watches,
};
pub use web::{
    WEB_DEVICE_IDLE_MS, WEB_PAIRING_TRIES, WebAccept, WebDevice, WebMessage, WebMessageState,
};

#[cfg(test)]
mod events_tests;
#[cfg(test)]
mod owed_tests;
#[cfg(test)]
mod reorder_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod watches_tests;
