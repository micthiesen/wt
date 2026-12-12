//! GitHub webhook daemon composition.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;
use wt_config::Config;
use wt_events::{
    EventDaemonConfig, EventFuture, EventGithubData, EventSource, GithubFetchError, RateBudget,
};
use wt_github::{GithubClient, GithubOptions};

use wt_app_core::context::AppContext;

/// Bounded so the engine's shutdown does not wait on a stuck fetch.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct AppEventSource {
    context: AppContext,
}

impl EventSource for AppEventSource {
    fn local_branches<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> EventFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            let inventory = self
                .context
                .repository
                .inventory(cancel)
                .await
                .map_err(|error| error.to_string())?;
            // The board's GitHub leaf asks for the same set, recorded other
            // branches included; a state that cannot be read fails the read
            // rather than writing a snapshot the board would find short.
            let state = self
                .context
                .database
                .call(|store| Ok(store.read_wt_state()?))
                .await
                .map_err(|error| format!("cannot read wt's state: {error:#}"))?;
            Ok(crate::other_branches::github_branches(&inventory, &state))
        })
    }

    fn remote_branches<'a>(
        &'a self,
        _cancel: &'a CancellationToken,
    ) -> EventFuture<'a, Result<Option<Vec<String>>, String>> {
        // Each host owns the complete source pipeline for its own inventory.
        // Reaching through SSH here duplicates that work and makes a slow
        // remote delay webhook updates for otherwise healthy local rows.
        Box::pin(async { Ok(None) })
    }

    fn fetch_origin<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> EventFuture<'a, Result<(), String>> {
        Box::pin(async move {
            crate::origin::refresh_for(&self.context, cancel, "events daemon")
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    }

    fn fetch_github<'a>(
        &'a self,
        branches: Vec<String>,
        cancel: &'a CancellationToken,
    ) -> EventFuture<'a, Result<EventGithubData, GithubFetchError>> {
        Box::pin(async move {
            if branches.is_empty() {
                return Ok(EventGithubData {
                    prs: serde_json::json!({}),
                    merge_queue: serde_json::json!({}),
                    budget: None,
                });
            }
            let has_ci = tokio::fs::read_dir(
                self.context
                    .config
                    .paths
                    .main_clone
                    .join(".github/workflows"),
            )
            .await
            .is_ok();
            let github = GithubClient::new(
                self.context.processes.clone(),
                self.context.config.paths.main_clone.clone(),
                GithubOptions::from_config(&self.context.config, has_ci),
            )
            .with_role("events");
            let data = github
                .fetch_worktrees(&branches, cancel)
                .await
                .map_err(|error| GithubFetchError {
                    rate_limit_reset_ms: error.rate_limit_reset_ms(),
                    message: error.to_string(),
                })?;
            Ok(EventGithubData {
                prs: serde_json::to_value(data.prs).map_err(|error| error.to_string())?,
                merge_queue: serde_json::to_value(data.merge_queue)
                    .map_err(|error| error.to_string())?,
                budget: data.rate_limit.map(rate_budget),
            })
        })
    }
}

/// A read's budget in the form every poller of GitHub paces itself by.
pub fn rate_budget(rate: wt_github::RateLimit) -> RateBudget {
    RateBudget {
        limit: rate.limit,
        remaining: rate.remaining,
        cost: rate.cost,
        reset_at_ms: rate.reset_at_ms,
    }
}

fn daemon_config(config: &Config, secret: String) -> Result<EventDaemonConfig> {
    let events = config
        .github
        .events
        .as_ref()
        .context("[github.events] is not configured")?;
    Ok(EventDaemonConfig::new(
        events.host.clone(),
        events.port,
        secret,
        events_directory(config),
        config.branch.base.clone(),
        Some(wt_app_core::build_info::build_id().to_owned()),
    )
    .with_version(wt_app_core::build_info::version())
    .with_repository(repository_identity(config))
    .with_fetch_branches(
        config
            .branch
            .keep_fresh
            .iter()
            .chain(&config.branch.production)
            .map(|branch| wt_core::logical_base_branch(branch).to_owned()),
    ))
}

/// How often a process that could not bind the listener's port tries
/// again, so the listener comes back once the process holding it leaves.
const BIND_RETRY: Duration = Duration::from_secs(60);

/// Host the GitHub events listener in this process (the wt service, or an
/// in-process board) until `cancel`, when `[github.events]` is configured.
/// While another process holds the port this one says so once, reads that
/// process's snapshot like any reader, and tries again every [`BIND_RETRY`].
pub async fn host_listener(context: AppContext, cancel: CancellationToken) {
    if context.config.github.events.is_none() {
        return;
    }
    let secret = match resolve_secret(&context.config).await {
        Ok(secret) => secret,
        Err(error) => {
            tracing::warn!(%error, event_channel = "attention", "the GitHub events listener did not start: {error:#}");
            return;
        }
    };
    let mut said = false;
    loop {
        let config = match daemon_config(&context.config, secret.clone()) {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(%error, "the GitHub events listener did not start");
                return;
            }
        };
        let source = Arc::new(AppEventSource {
            context: context.clone(),
        });
        match wt_events::start_daemon(config, source, cancel.clone()).await {
            Ok(daemon) => {
                tracing::info!(address = %daemon.local_addr(), "GitHub events listener is listening");
                cancel.cancelled().await;
                stop_daemon(daemon).await;
                return;
            }
            Err(wt_events::EventDaemonError::Bind(error)) => {
                if !said {
                    said = true;
                    tracing::info!(%error, "another process holds the GitHub events port; this one reads its snapshot and tries again every minute");
                }
            }
            Err(error) => {
                tracing::warn!(%error, event_channel = "attention", "the GitHub events listener did not start: {error}");
                return;
            }
        }
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(BIND_RETRY) => {}
        }
    }
}

async fn stop_daemon(daemon: wt_events::EventsDaemon) {
    if tokio::time::timeout(SHUTDOWN_GRACE, daemon.shutdown())
        .await
        .is_err()
    {
        tracing::warn!(
            grace_secs = SHUTDOWN_GRACE.as_secs(),
            "GitHub events listener tasks did not stop within the shutdown grace period"
        );
    }
}

/// `wt events serve`: the listener in the foreground, as a diagnostic.
pub async fn serve(context: &AppContext) -> Result<()> {
    let secret = resolve_secret(&context.config).await?;
    let daemon = wt_events::start_daemon(
        daemon_config(&context.config, secret)?,
        Arc::new(AppEventSource {
            context: context.clone(),
        }),
        context.cancellation.clone(),
    )
    .await?;
    tracing::info!(address = %daemon.local_addr(), "GitHub events daemon is listening");
    context.cancellation.cancelled().await;
    stop_daemon(daemon).await;
    Ok(())
}

/// The build a restarted listener runs: the wt service runs the stable
/// launcher, which can differ from this process's build (a session that
/// just installed an update, or a development binary).
async fn installed_build_of(home: &Path) -> String {
    installed_build(install_root(home)).await
}

async fn installed_build(root: PathBuf) -> String {
    let installed = wt_update::InstallPaths::new(root)
        .ok()
        .map(wt_update::StateStore::new);
    let current = match installed {
        Some(store) => tokio::task::spawn_blocking(move || store.load())
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|state| state.current),
        None => None,
    };
    current.map_or_else(
        || wt_app_core::build_info::build_id().to_owned(),
        |version| version.build_id().to_owned(),
    )
}

fn install_root(home: &Path) -> PathBuf {
    std::env::var_os(wt_launcher::INSTALL_ROOT_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share/wt"))
}

pub fn events_directory(config: &Config) -> PathBuf {
    config.paths.cache_root.join("events")
}

async fn resolve_secret(config: &Config) -> Result<String> {
    let events = config
        .github
        .events
        .as_ref()
        .context("[github.events] is not configured")?;
    if let Some(secret) = &events.secret {
        return Ok(secret.clone());
    }
    if let Some(path) = &events.secret_file {
        let value = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("read GitHub webhook secret file {path}"))?;
        let secret = value.trim();
        if !secret.is_empty() {
            return Ok(secret.to_owned());
        }
    }
    bail!(
        "GitHub events webhook secret is missing; run `wt events secret` and configure [github.events].secret_file"
    )
}

/// Whether the daemon that wrote `state` is still running. `state.json`
/// keeps the daemon's PID after it exits, and the number can later belong to
/// an unrelated process. The daemon records `startedAt` after its own
/// process began, and a process given the PID afterwards began later than
/// that, so the process start time tells the two apart without the daemon
/// having to clean up on the way out (it may be killed, or be an older
/// build). Without a readable start time the PID alone decides, as before.
fn daemon_alive(state: &wt_events::EventDaemonState) -> bool {
    let Some(pid) = state.pid else {
        return false;
    };
    if !pid_alive(pid) {
        return false;
    }
    if let Some(recorded) = state.started_at {
        // Another user's process cannot be read, and it cannot be this
        // user's listener either.
        // The slack absorbs a wall clock stepped back between the fork and
        // the daemon recording its start.
        return process_started_ms(pid).is_some_and(|started| started <= recorded + 5_000);
    }
    true
}

/// Whether `pid` is still the process that recorded `started_at_ms` as its
/// start: alive, and (where the start time can be read) begun no later than
/// that, with the same slack as [`daemon_alive`]. A reused PID began later.
pub fn process_is_recorded(pid: u32, started_at_ms: u64) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    process_started_ms(pid).is_some_and(|started| started <= started_at_ms + 5_000)
}

/// A process's start in wall-clock milliseconds.
fn process_started_ms(pid: u32) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info` and reports
    // how many; the struct is read only when it was filled completely.
    let info = unsafe {
        let written = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        if written != size {
            return None;
        }
        info.assume_init()
    };
    Some(
        info.pbi_start_tvsec
            .saturating_mul(1_000)
            .saturating_add(info.pbi_start_tvusec / 1_000),
    )
}

pub async fn ensure_secret_for_install(context: &AppContext) -> Result<Option<String>> {
    ensure_secret(&context.config).await
}

/// The configured webhook secret, generating and storing one in the
/// configured secret file when there is none.
async fn ensure_secret(config: &Config) -> Result<Option<String>> {
    let events = config
        .github
        .events
        .as_ref()
        .context("[github.events] is not configured")?;
    if let Some(secret) = &events.secret {
        return Ok(Some(secret.clone()));
    }
    if let Some(path) = &events.secret_file {
        match tokio::fs::read_to_string(path).await {
            Ok(value) if !value.trim().is_empty() => return Ok(Some(value.trim().to_owned())),
            Ok(_) => bail!(
                "configured webhook secret file {path} is empty; refusing to replace it automatically"
            ),
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error)
                    .with_context(|| format!("read configured webhook secret file {path}"));
            }
            Err(_) => {}
        }
    }
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).context("generate webhook secret")?;
    let secret = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    if let Some(path) = &events.secret_file {
        if let Some(parent) = Path::new(path).parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        match write_secret(path, format!("{secret}\n").as_bytes()).await {
            Ok(()) => Ok(Some(secret)),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists) =>
            {
                let stored = tokio::fs::read_to_string(path)
                    .await
                    .with_context(|| format!("read concurrently created webhook secret {path}"))?;
                if stored.trim().is_empty() {
                    bail!("configured webhook secret file {path} is empty");
                }
                Ok(Some(stored.trim().to_owned()))
            }
            Err(error) => Err(error),
        }
    } else {
        println!("Add this to [github.events] in your config.toml: secret = \"{secret}\"");
        Ok(Some(secret))
    }
}

pub async fn secret_is_configured(context: &AppContext) -> bool {
    resolve_secret(&context.config).await.is_ok()
}

/// The running daemon as the board shows it: its version, and whether it
/// runs this process's build, without which the board does not use its
/// snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonSummary {
    NotRunning,
    Running { version: String, current: bool },
}

/// The live process that hosts the listener, from its state file.
pub async fn listener_pid(config: &Config) -> Option<u32> {
    wt_events::read_state(&events_directory(config))
        .await
        .ok()
        .flatten()
        .filter(daemon_alive)
        .and_then(|state| state.pid)
}

/// `None` when `[github.events]` is not configured.
pub async fn daemon_summary(config: &Config) -> Option<DaemonSummary> {
    config.github.events.as_ref()?;
    let state = wt_events::read_state(&events_directory(config))
        .await
        .ok()
        .flatten();
    Some(match state {
        Some(state) if daemon_alive(&state) => DaemonSummary::Running {
            version: state
                .writer_version
                .clone()
                .filter(|_| {
                    state.writer_sha.is_some() && state.writer_version_sha == state.writer_sha
                })
                .unwrap_or_else(|| "unknown".into()),
            current: state.writer_sha.as_deref() == Some(wt_app_core::build_info::build_id()),
        },
        _ => DaemonSummary::NotRunning,
    })
}

/// `wt events status`. `hosting` is the status line: who hosts the
/// listener, or why nothing does.
pub async fn status(context: &AppContext, hosting: &str) -> Result<()> {
    let events = context.config.github.events.as_ref();
    let dir = events_directory(&context.config);
    let state = wt_events::read_state(&dir)
        .await
        .context("read GitHub events daemon state")?;
    let snapshot = wt_events::read_snapshot(&dir)
        .await
        .context("read GitHub events snapshot")?;
    if events.is_none() {
        println!("[github.events] not configured");
        return Ok(());
    }
    let config = events.unwrap();
    println!("GitHub events listener");
    println!("  status       {hosting}");
    println!("  bind         {}:{}", config.host, config.port);
    println!(
        "  secret       {}",
        if resolve_secret(&context.config).await.is_ok() {
            "set"
        } else {
            "missing"
        }
    );
    if let Some(state) = state {
        println!(
            "  version      {}",
            state
                .writer_version
                .as_deref()
                .filter(
                    |_| state.writer_sha.is_some() && state.writer_version_sha == state.writer_sha
                )
                .unwrap_or("unknown")
        );
        println!(
            "  build        {}",
            state.writer_sha.as_deref().unwrap_or("unknown")
        );
        println!(
            "  pid          {}",
            state.pid.map_or("unknown".into(), |p| p.to_string())
        );
        println!("  events       {}", state.event_count);
        println!(
            "  started      {}",
            state.started_at.map_or("unknown".into(), ago)
        );
        println!(
            "  last fetch   {}",
            state.last_fetch_at.map_or("never".into(), ago)
        );
        if daemon_alive(&state)
            && state.writer_sha.as_deref() != Some(installed_build_of(&context.home).await.as_str())
        {
            println!("  listener build stale; run `wt events restart`");
        }
        if let Some(error) = state.last_error {
            println!("  last error   {error}");
        }
    }
    match snapshot {
        Some(snapshot) => {
            println!(
                "  snapshot     {} PRs, written {}",
                snapshot.prs.as_object().map_or(0, serde_json::Map::len),
                ago(snapshot.updated_at)
            );
            if !snapshot.schema_current() {
                println!(
                    "  snapshot format differs; live GitHub reads will be used until refreshed"
                );
            } else if snapshot.writer_sha.as_deref() != Some(wt_app_core::build_info::build_id()) {
                println!(
                    "  snapshot from another build; commands that print use it, the board reads GitHub itself"
                );
            }
            if let Some(line) = snapshot
                .rate_limit
                .and_then(|budget| budget_line(budget, now_millis()))
            {
                println!("  budget       {line}");
            }
        }
        None => println!("  snapshot     none"),
    }
    Ok(())
}

#[cfg(unix)]
async fn write_secret(path: &str, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .await?;
    use tokio::io::AsyncWriteExt;
    let mut file = file;
    file.write_all(bytes).await?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .await?;
    Ok(())
}

#[cfg(not(unix))]
async fn write_secret(path: &str, bytes: &[u8]) -> Result<()> {
    tokio::fs::write(path, bytes)
        .await
        .context("write webhook secret")
}

pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe {
            libc::kill(pid as libc::pid_t, 0) == 0
                || std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn ago(timestamp: u64) -> String {
    let ms = now_millis().saturating_sub(timestamp);
    format!(
        "{} ago",
        wt_core::age(i64::try_from(ms).unwrap_or(i64::MAX))
    )
}
/// GitHub's GraphQL budget as a snapshot recorded it. `None` once that
/// window has reset: the figure then describes nothing current.
fn budget_line(budget: RateBudget, now_ms: u64) -> Option<String> {
    let to_reset = budget
        .reset_at_ms
        .checked_sub(now_ms)
        .filter(|ms| *ms > 0)?;
    Some(format!(
        "{} of {} GraphQL points left, resets in {}m (last read cost {})",
        budget.remaining,
        budget.limit,
        to_reset.div_ceil(60_000),
        budget.cost
    ))
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Which repository and configuration a daemon snapshot belongs to. A
/// snapshot written for anything else is never read as this repository's.
pub fn repository_identity(config: &wt_config::Config) -> String {
    format!(
        "{}:{}",
        config.repo_id,
        config.paths.main_clone.to_string_lossy()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_budget_line_is_shown_only_for_the_current_window() {
        let budget = RateBudget {
            limit: 5_000,
            remaining: 610,
            cost: 5,
            reset_at_ms: 1_000_000,
        };
        assert_eq!(
            budget_line(budget, 1_000_000 - 14 * 60_000 - 1).as_deref(),
            Some("610 of 5000 GraphQL points left, resets in 15m (last read cost 5)")
        );
        assert_eq!(budget_line(budget, 1_000_000), None);
    }

    #[tokio::test]
    async fn a_restart_targets_the_installed_build_not_the_running_one() {
        let root = tempfile::tempdir().unwrap();
        // No install state: only this process's own build is known.
        assert_eq!(
            installed_build(root.path().to_path_buf()).await,
            wt_app_core::build_info::build_id()
        );
        // After an update the launcher starts the new build, even while an
        // older session asks.
        let paths = wt_update::InstallPaths::new(root.path()).unwrap();
        let mut state = wt_update::InstallState::new();
        state.current = Some(
            wt_update::VersionId::new("v9.9.9", "newbuild", wt_app_core::build_info::target())
                .unwrap(),
        );
        std::fs::write(paths.state_file(), state.to_json().unwrap()).unwrap();
        assert_eq!(installed_build(root.path().to_path_buf()).await, "newbuild");
    }

    /// `state.json` keeps the daemon's PID after it exits. This process
    /// stands in for an unrelated one that was later given the same number.
    #[test]
    fn a_reused_daemon_pid_is_not_the_daemon() {
        let recorded = |started_at| wt_events::EventDaemonState {
            pid: Some(std::process::id()),
            started_at: Some(started_at),
            ..Default::default()
        };
        assert!(!daemon_alive(&recorded(now_millis() - 86_400_000)));
        // A daemon records its start after its process began.
        assert!(daemon_alive(&recorded(now_millis())));
    }
}
