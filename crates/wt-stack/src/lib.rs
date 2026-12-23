//! Restacking: replaying a stack's branches onto their new bases and pushing
//! them. Stacks are inferred from each worktree's fork-base record, whose
//! `baseSha` must survive every rewrite of the record: once a parent is
//! squash-merged, it is what still tells the child's commits from the
//! parent's. A restack holds every member's lifecycle lock, backs a branch up
//! before rewriting it, and never pushes over commits the checkout never had.

mod backup;
mod chain;
mod git;
mod replay;
mod service;

pub use backup::PruneBackupsResult;
pub use chain::{RestackChain, StackStep};
pub use service::{
    GuardHolds, RestackGuard, RestackOptions, RestackOutcome, StackConfig, StackError, StackEvent,
    StackService, StateConfig, StuckReason,
};
