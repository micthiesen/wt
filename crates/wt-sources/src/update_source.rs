//! A quiet "newer wt release" notice for the title bar, and the running wt and
//! events daemon versions for the help title. Read-only: it never stamps the
//! install state, so the startup prompt keeps its own daily cadence, and it
//! never downloads anything.

use std::{sync::Arc, time::Duration};

use wt_board::Board;
use wt_core::Domain;
use wt_runtime::{
    Persistence, SourceHandle, SourceSpec, Stamp, TaskScope, derived_channel, leaf_channel,
};
use wt_update::{ReleaseSource, StateStore};

use wt_app_core::context::AppContext;

const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// The daemon restarts on `wt update`; a stale version shows for at most this.
const DAEMON_EVERY: Duration = Duration::from_secs(15);

/// `None` when this build is current, the check is disabled, or it failed;
/// a failed check shows nothing rather than a stale or alarming notice.
pub type UpdateNotice = Option<String>;

pub fn overlay(
    scope: &TaskScope,
    checks_enabled: bool,
    events: Option<Arc<wt_config::Config>>,
    board: SourceHandle<Board>,
) -> SourceHandle<Board> {
    let (notice, publisher) = leaf_channel(
        scope,
        SourceSpec {
            name: "update-check",
            // Perf is the domain the refresh motion ignores: a background
            // release check must never animate the title bar.
            domain: Domain::Perf,
            persistence: Persistence::Never("network release check; repeats every 6 hours"),
            policy: Default::default(),
        },
    );
    publisher.publish_live(None, Stamp::now());
    // The checker owns the publisher for the scope's whole life, even when
    // checks are disabled: a dropped publisher closes the channel, and the
    // overlay below would read that as shutdown and stop forwarding boards.
    let enabled = checks_enabled;
    let cancellation = scope.token();
    scope.spawn(async move {
        if !enabled {
            cancellation.cancelled().await;
            drop(publisher);
            return;
        }
        {
            let mut wait = FIRST_CHECK;
            loop {
                tokio::select! {
                    _ = cancellation.cancelled() => break,
                    _ = tokio::time::sleep(wait) => {}
                }
                let checked = tokio::select! {
                    _ = cancellation.cancelled() => break,
                    result = tokio::time::timeout(CHECK_TIMEOUT, check()) => result,
                };
                match checked {
                    Ok(Ok(notice)) => publisher.publish_live(notice, Stamp::now()),
                    Ok(Err(error)) => tracing::debug!(%error, "update check unavailable"),
                    Err(_) => tracing::debug!("update check timed out"),
                }
                wait = CHECK_EVERY;
            }
        }
    });
    let (versions, versions_publisher) = leaf_channel(
        scope,
        SourceSpec {
            name: "versions",
            domain: Domain::Perf,
            persistence: Persistence::Never("live daemon state"),
            policy: Default::default(),
        },
    );
    versions_publisher.publish_live(versions_line(None), Stamp::now());
    let cancellation = scope.token();
    scope.spawn(async move {
        let Some(config) = events else {
            cancellation.cancelled().await;
            drop(versions_publisher);
            return;
        };
        loop {
            let summary = wt_ops::events::daemon_summary(&config).await;
            versions_publisher.publish_live(versions_line(summary.as_ref()), Stamp::now());
            tokio::select! {
                _ = cancellation.cancelled() => break,
                _ = tokio::time::sleep(DAEMON_EVERY) => {}
            }
        }
    });
    let (output, mut board_publisher) = derived_channel(scope, "update-board");
    let cancellation = scope.token();
    let notice_view = notice.view();
    let versions_view = versions.view();
    scope.spawn(async move {
        let mut boards = board.subscribe();
        let mut notices = notice_view.subscribe();
        let mut lines = versions_view.subscribe();
        boards.mark_changed();
        notices.mark_changed();
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                request = board_publisher.requested() => {
                    if request.is_none() { break; }
                    board.forward(&board_publisher.take_demand());
                    continue;
                }
                changed = boards.changed() => if changed.is_err() { break; },
                changed = notices.changed() => if changed.is_err() { break; },
                changed = lines.changed() => if changed.is_err() { break; },
            }
            let base = boards.borrow_and_update().clone();
            let latest = notices.borrow_and_update().clone();
            let line = lines.borrow_and_update().clone();
            let data = base.data().map(|board| {
                let mut board = board.as_ref().clone();
                board.update_notice = latest.data().and_then(|notice| (**notice).clone());
                board.versions = line.data().map(|line| (**line).clone()).unwrap_or_default();
                Arc::new(board)
            });
            board_publisher
                .publish_if_changed(base.with_data(data).with_input(&latest).with_input(&line));
        }
    });
    output
}

/// Workers run the build their controller installs, and `WT_UPDATE=off`
/// disables release checks entirely.
pub fn enabled(context: &AppContext) -> bool {
    context.config.instance.role != wt_config::InstanceRole::Worker
        && std::env::var("WT_UPDATE").as_deref() != Ok("off")
}

async fn check() -> anyhow::Result<UpdateNotice> {
    let options = wt_config::LoadOptions::default();
    let paths = wt_ops::updates::install_paths(&options)?;
    let store = StateStore::new(paths);
    let state = tokio::task::spawn_blocking(move || store.load()).await??;
    // Not a native install (a source build run directly): nothing to offer.
    let Some(current) = state.current else {
        return Ok(None);
    };
    let release = ReleaseSource::new(wt_ops::updates::repository(&options)?)?
        .latest(state.channel)
        .await?;
    release.require_target(wt_app_core::build_info::target())?;
    let latest = release.version_id(wt_app_core::build_info::target())?;
    Ok(notice(
        &latest,
        &current,
        wt_app_core::build_info::build_id(),
    ))
}

/// `wt v0.1.66 · events v0.1.66`; the daemon part is absent when the
/// integration is not configured, and marked when it runs another build.
fn versions_line(daemon: Option<&wt_ops::events::DaemonSummary>) -> String {
    use wt_ops::events::DaemonSummary;
    let wt = format!("wt v{}", wt_app_core::build_info::version());
    match daemon {
        None => wt,
        Some(DaemonSummary::NotRunning) => format!("{wt} · events not running"),
        Some(DaemonSummary::Running { version, current }) => {
            let version = if version == "unknown" {
                version.clone()
            } else {
                format!("v{}", version.trim_start_matches('v'))
            };
            let stale = if *current { "" } else { " (stale build)" };
            format!("{wt} · events {version}{stale}")
        }
    }
}

/// The running build may be older than the installed one: an update already
/// installed takes effect when wt restarts.
fn notice(
    latest: &wt_update::VersionId,
    installed: &wt_update::VersionId,
    running_build: &str,
) -> UpdateNotice {
    if latest.build_id() == running_build {
        None
    } else if latest == installed {
        Some(format!("restart for {}", latest.release_version()))
    } else {
        Some(format!("{} available", latest.release_version()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(release: &str, build: &str) -> wt_update::VersionId {
        wt_update::VersionId::new(release, build, "aarch64-apple-darwin").unwrap()
    }

    /// With checks disabled (`WT_UPDATE=off`, remote workers) the overlay
    /// must keep forwarding boards; it once stopped at the first one.
    #[tokio::test]
    async fn disabled_checks_still_forward_every_board() {
        let scope = TaskScope::new();
        let (base, base_publisher) = leaf_channel(
            &scope,
            SourceSpec {
                name: "test-board",
                domain: Domain::Git,
                persistence: Persistence::Never("test fixture"),
                policy: Default::default(),
            },
        );
        let board = overlay(&scope, false, None, base.view());
        let mut updates = board.subscribe();
        for name in ["first", "second", "third"] {
            base_publisher.publish_live(
                Board {
                    name: name.into(),
                    ..Board::default()
                },
                Stamp::now(),
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if updates
                        .borrow_and_update()
                        .data()
                        .is_some_and(|board| board.name == name && board.update_notice.is_none())
                    {
                        return;
                    }
                    updates.changed().await.unwrap();
                }
            })
            .await
            .unwrap_or_else(|_| panic!("board {name} was not forwarded"));
        }
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[test]
    fn versions_name_the_daemon_and_flag_a_stale_build() {
        use wt_ops::events::DaemonSummary;
        let wt = format!("wt v{}", wt_app_core::build_info::version());
        assert_eq!(versions_line(None), wt);
        assert_eq!(
            versions_line(Some(&DaemonSummary::NotRunning)),
            format!("{wt} · events not running")
        );
        assert_eq!(
            versions_line(Some(&DaemonSummary::Running {
                version: "0.1.64".into(),
                current: false,
            })),
            format!("{wt} · events v0.1.64 (stale build)")
        );
        assert_eq!(
            versions_line(Some(&DaemonSummary::Running {
                version: "v0.1.66".into(),
                current: true,
            })),
            format!("{wt} · events v0.1.66")
        );
    }

    #[test]
    fn notice_names_a_newer_release_or_a_pending_restart() {
        let old = version("v0.1.30", "aaa");
        let new = version("v0.1.31", "bbb");
        // Running the latest build: nothing to say.
        assert_eq!(notice(&new, &new, "bbb"), None);
        // A newer release that is not installed yet.
        assert_eq!(
            notice(&new, &old, "aaa").as_deref(),
            Some("v0.1.31 available")
        );
        // Installed by `wt update` but this process still runs the old build.
        assert_eq!(
            notice(&new, &new, "aaa").as_deref(),
            Some("restart for v0.1.31")
        );
    }
}
