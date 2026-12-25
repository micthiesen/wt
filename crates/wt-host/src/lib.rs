//! The host: the controller that schedules UI requests onto lanes, the host
//! service and dispatch that execute them, action palettes, the terminal
//! palette loop, and the hub, server and client that connect boards to the
//! controller. A write checks what its menu showed against current state here,
//! before anything is written. The fourth application layer: it uses
//! wt-app-core, wt-ops and wt-sources, never wt-cli.

pub mod action_palette;
mod answers;
pub mod attach_client;
pub mod controller;
pub mod controller_actions;
pub mod creation_placement;
pub mod fleet_cleanup;
pub mod history_actions;
pub mod host_dispatch;
pub mod host_service;
pub mod repo_boards;
pub mod section_actions;
pub mod session_ui;
pub mod terminal_client;
pub mod terminal_hub;
pub mod terminal_palette;
pub mod terminal_server;
pub mod wt_command;
