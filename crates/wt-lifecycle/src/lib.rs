//! Creating, removing, restoring and cleaning up local worktrees, each under
//! its slug's lock. What a removal was confirmed against is checked again
//! under that lock, because the checkout may have changed since. Cleanup never
//! forces, and a fact that could not be read is a reason to keep a worktree.
//! Agent sessions are above this crate: callers install the checks and
//! teardown that need them.

mod copy_globs;
mod creation_trace;
mod removal_trace;
mod seed;
mod service;
pub mod slots;

pub use service::{
    CleanupCandidate, CreateOptions, CreateResult, LifecycleError, LifecycleService,
    MISSING_CHECKOUT_HAZARD, PreparedInstall, QuarantineSweep, QuarantinedCheckout,
    REMOVED_CHANGED, RemovalHandover, RemovalRevision, RemoveOptions, RemoveResult, ServiceConfig,
    StoreLocation, UNCOMMITTED_HAZARD, checkout_missing, is_lost_work_hazard, unpushed_hazard,
};
