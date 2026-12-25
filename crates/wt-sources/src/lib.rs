//! Everything that feeds the board: the host-local source graph (`sources::start`),
//! its leaves (Git, GitHub, sessions, actions, issues, history, activity) and
//! the derived stages that prepare rows, details and layout. GitHub,
//! the tracker and tmux are each read for all rows at once; drawing a row
//! never causes a read. The third application layer: of those crates it uses
//! wt-app-core and wt-ops, never wt-host.

pub mod action_source;
pub mod activity_source;
pub mod attention_source;
pub mod automation_facts;
pub mod automation_source;
pub mod board_layout;
pub mod deploy_source;
pub mod dev_source;
pub mod freshness;
pub mod git_presentation;
pub mod github_actions;
pub mod github_events_source;
pub mod github_source;
pub mod hard_refresh;
pub mod history_source;
mod idle_close;
mod idle_compact;
pub mod inventory;
pub mod issue_source;
pub mod keep_awake;
mod landed_clean;
pub mod late_watches;
pub mod local_source;
pub mod mcp_delivery;
pub mod mcp_events;
pub mod pair_conflicts;
pub mod perf_source;
pub mod pr_facts;
pub mod prompt_source;
mod release_notice;
mod routine_watch;
pub mod session_activity;
pub mod session_board;
pub mod session_source;
mod set_aside;
pub mod sources;
pub mod titles;
mod update_restart;
pub mod update_source;
pub mod verification_source;
pub mod wait_facts;
pub mod watch_board;
pub mod watch_facts;
pub mod work_presentation;
pub mod worktree_history;
