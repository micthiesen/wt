//! Platform watcher policy for wt's filesystem invalidation sources.
//!
//! macOS kqueue reacts to directory link-count changes by tearing down and
//! rebuilding descendant watches. That can close watched SQLite WAL/SHM files;
//! closing a SHM descriptor releases SQLite's process-wide POSIX locks and can
//! corrupt a concurrent writer. FSEvents, notify's default there, blocks each
//! stream start and stop on an RPC to `fseventsd`, which takes seconds while
//! that daemon is overloaded. Use metadata-only polling there, and keep
//! `compare_contents(false)` so polling never opens those files. Other platforms
//! keep notify's native backend.
//!
//! The Git and state watch set (`wt-sources::freshness`) does not use this
//! poller on macOS: it already samples the same paths' metadata itself, and a
//! second poller would walk the tree twice a second for nothing.

#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
pub type WtWatcher = notify::PollWatcher;
#[cfg(not(target_os = "macos"))]
pub type WtWatcher = notify::RecommendedWatcher;

pub fn new<F>(handler: F) -> notify::Result<WtWatcher>
where
    F: notify::EventHandler,
{
    #[cfg(target_os = "macos")]
    {
        notify::PollWatcher::new(
            handler,
            notify::Config::default()
                .with_poll_interval(Duration::from_secs(1))
                .with_compare_contents(false),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        notify::recommended_watcher(handler)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::Watcher;

    #[test]
    fn platform_watcher_uses_bounded_polling_on_macos() {
        #[cfg(target_os = "macos")]
        assert_eq!(WtWatcher::kind(), notify::WatcherKind::PollWatcher);

        #[cfg(not(target_os = "macos"))]
        assert_eq!(WtWatcher::kind(), notify::RecommendedWatcher::kind());
    }
}
