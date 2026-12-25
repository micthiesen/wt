//! Worktree and fleet operations that both the CLI and the host run: removal
//! and its background worker, creation, fork bases, landing evidence,
//! restacking, the GitHub events daemon, release updates, and the command
//! implementations those reuse. The second application layer: of those crates
//! it uses only wt-app-core, so an operation takes the facts it needs as
//! arguments and never reads the board's sources.

pub mod action_dispatch;
pub mod automation_builtins;
pub mod catch_up;
pub mod commands;
pub mod deploys;
pub mod events;
pub mod fork_base;
pub mod host_cleanup;
pub mod host_facts;
pub mod install;
pub mod lifecycle_ops;
pub mod maintenance;
pub mod merge_arm;
pub mod origin;
pub mod other_branches;
pub mod pr_comments;
pub mod provider;
pub mod restack_action;
pub mod routine_merge;
pub mod routines;
pub mod status_checks;
pub mod updates;
pub mod watch_actions;
pub mod watch_probe;
pub mod worktree_facts;
