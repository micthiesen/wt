//! Owned operating-system resources shared by the CLI and background services:
//! subprocesses and their budget, advisory locks, long blocking jobs. It
//! depends on no other wt crate and knows nothing of worktrees or
//! configuration. Commands are argument vectors: pass a user's value as an
//! argument, never inside a shell line.

mod admission;
pub mod blocking;
pub mod idle_sleep;
pub mod install;
pub mod lock;
pub mod process;
