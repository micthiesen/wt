//! The foundation of the wt application: the process context (configuration,
//! database, repository, process budgets), build identity, harness glue,
//! terminal protocol and request classification, and small helpers every
//! layer above shares.
//!
//! The application is five crates, each using only those before it:
//! wt-app-core, wt-ops, wt-sources, wt-host, wt-cli. What a lower one needs
//! from a higher one moves down to it, not around the boundary in a callback
//! or a copy. The split keeps a rebuild to the layers above an edit, and
//! costs a larger binary, since each crate keeps its own generic code.

pub mod action_builtins;
pub mod actions;
pub mod automation_engine;
pub mod bootstrap;
pub mod build_info;
pub mod context;
pub mod credentials;
pub mod database;
pub mod dev;
pub mod display_time;
pub mod editor;
pub mod feeds;
pub mod follows;
pub mod harness;
pub mod host_errors;
pub mod host_routing;
pub mod instance;
pub mod issue_identity;
pub mod issue_tracker;
pub mod lanes;
pub mod logging;
pub mod notes;
pub mod prompt;
pub mod query_cache;
pub mod service_lifecycle;
pub mod session_discovery;
pub mod session_overrides;
pub mod skills;
pub mod terminal_protocol;
#[cfg(any(test, feature = "testing"))]
pub mod test_support;
pub mod watch_view;
pub mod watcher;
pub mod watcher_cleanup;
pub mod worktree_history;
