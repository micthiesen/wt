//! Owned operating-system resources shared by the CLI and background services.

mod admission;
pub mod blocking;
pub mod idle_sleep;
pub mod install;
pub mod lock;
pub mod process;
pub mod resources;
