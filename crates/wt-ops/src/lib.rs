//! Worktree and fleet operations that both the CLI and the host run: removal
//! and its background worker, creation, fork bases, landing evidence,
//! restacking, the GitHub events daemon, release updates, managed workers and
//! remote dispatch, and the command implementations those reuse. Depends only
//! on wt-app-core among the application crates (docs/architecture.md).

pub mod action_dispatch;
pub mod automation_builtins;
pub mod catch_up;
pub mod commands;
pub mod controller_tunnels;
pub mod deploys;
pub mod events;
pub mod fork_base;
pub mod host_cleanup;
pub mod host_facts;
pub mod install;
pub mod lifecycle_ops;
pub mod maintenance;
pub mod managed;
pub mod merge_arm;
pub mod origin;
pub mod other_branches;
pub mod remote;
pub mod restack_action;
pub mod status_checks;
pub mod updates;
pub mod watch_actions;
pub mod watch_probe;
pub mod worktree_facts;
