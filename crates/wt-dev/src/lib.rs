//! Supervised per-worktree development servers and fleet slot management.
//!
//! A worktree's server runs in its own tmux session, `<slug>-dev`, so it
//! outlives the agent's terminal. Those sessions are also what fills the
//! slots: `max_concurrent` is counted from the ones that exist, with no
//! ledger beside them that a crash could leave wrong. A port, by contrast,
//! is reserved in the state database and stays the worktree's while its
//! server is stopped.

mod queue;
mod service;
mod supervisor;

pub use queue::{DevWaiter, QueueReport};
pub use service::{
    DevHealth, DevServerConfig, DevServerError, DevServerService, DevServerStatus, DevSlotDecision,
    DevSlotHolder, DevSlotReport, DevStartOptions, DevStartOutcome, DevStatusRow,
    DevStatusSnapshot, DevWorktree, ReadyOutcome, RestartStatus, StateConfig, WaitOutcome,
    WaitingStatus, describe_args,
};
pub use supervisor::{SupervisorConfig, SupervisorError, SupervisorExit, run_supervisor};
