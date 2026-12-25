//! Domain types and the pure rules over them that several crates share:
//! work statuses, what a worktree owes, stacks, worktree identity, feed
//! events, how times read to a person. It depends on no other wt crate and
//! runs no process, file or network I/O, so the board, the CLI and the
//! engine reach the same answer from the same facts.

mod automation_pause;
pub mod cleanup_review;
pub mod compact_close;
mod day;
mod domain;
pub mod feed;
pub mod follow;
mod fork_base;
mod harness;
mod merge_arm;
mod merge_edges;
mod notes;
mod other_branches;
pub mod owed;
pub mod prompt;
pub mod provided;
pub mod releases;
pub mod routine;
pub mod schedule;
pub mod session_state;
mod stack_layout;
mod stamp;
mod time;
mod verification;
mod verify_summary;
pub use time::{age, clock_time, clock_time_seconds, countdown, elapsed, parse_iso_millis};
pub mod watch;
mod work_status;
mod worktree_event;
mod worktree_id;
mod worktree_ref;
mod worktree_target;

pub use automation_pause::GlobalPause;
pub use day::{Day, SetAside};
pub use domain::Domain;
pub use fork_base::*;
pub use harness::{HarnessId, model_family};
pub use merge_arm::*;
pub use merge_edges::*;
pub use notes::*;
pub use other_branches::*;
pub use owed::{
    OWED_HAZARD, OWED_PER_SLUG_MAX, OwedBlock, OwedItem, OwedKind, OwedPhase, OwedRecord,
    OwedState, OwedWhen, OwnerLanding, ended_with_nothing_to_land, owed_hazards, owed_items,
    owed_phase, owes_anything,
};
pub use session_state::SessionState;
pub use stack_layout::*;
pub use stamp::*;
pub use verification::{PROVED, Verification, proved_entry};
pub use verify_summary::{CHECKS_CLOSED, VerifyStanding, VerifySummary, verify_summary};
pub use work_status::*;
pub use worktree_event::*;
pub use worktree_id::*;
pub use worktree_ref::*;
pub use worktree_target::*;
