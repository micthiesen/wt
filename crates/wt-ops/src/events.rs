//! GitHub webhook daemon composition and per-user launchd ownership.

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
use wt_platform::process::CommandSpec;

use wt_app_core::context::AppContext;

const EVENT_LOCK: &str = "events-agent";
const LAUNCHD_LABEL: &str = "com.wt.events";
/// Bounded so a reload (SIGTERM from `launchctl unload`) finishes well inside
/// the 10s unload confirmation window instead of waiting on a stuck fetch.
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
/// An owned legacy `com.wt.events` launch agent is retired first, since it
/// would hold the same port. While another process holds the port this one
/// says so once, reads that process's snapshot like any reader, and tries
/// again every [`BIND_RETRY`].
pub async fn host_listener(context: AppContext, cancel: CancellationToken) {
    if context.config.github.events.is_none() {
        return;
    }
    // With the service disabled the legacy agent, when installed, is what
    // receives webhooks while no board is open: it stays, and this process
    // listens only while it is not loaded.
    let retire = if context.config.service.enabled {
        retire_legacy_agent(&Agent::of(&context)).await
    } else {
        Ok(Retired::Absent)
    };
    match retire {
        Ok(Retired::Absent) => {}
        Ok(Retired::Removed(plist)) => tracing::info!(
            plist = %plist.display(),
            "retired the GitHub events launch agent; the listener runs in this process now"
        ),
        Ok(Retired::Foreign(plist)) => tracing::warn!(
            plist = %plist.display(),
            event_channel = "attention",
            "a com.wt.events launch agent that is not this configuration's (or cannot be identified) was left alone; it may hold the GitHub events port"
        ),
        Err(error) => tracing::warn!(
            %error,
            event_channel = "attention",
            "could not retire the GitHub events launch agent: {error:#}"
        ),
    }
    let secret = match resolve_secret(&context.config).await {
        Ok(secret) => secret,
        Err(error) => {
            tracing::warn!(%error, event_channel = "attention", "the GitHub events listener did not start: {error:#}");
            return;
        }
    };
    let mut said = false;
    let mut deferred = false;
    loop {
        if !context.config.service.enabled && legacy_agent_loaded(&Agent::of(&context)).await {
            if !deferred {
                deferred = true;
                tracing::info!(
                    "the GitHub events launch agent is loaded; it hosts the listener, and this process reads its snapshot"
                );
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(BIND_RETRY) => {}
            }
            continue;
        }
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

/// What retiring the legacy `com.wt.events` launch agent found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Retired {
    /// No agent is installed.
    Absent,
    /// This configuration's agent was unloaded and its plist removed.
    Removed(PathBuf),
    /// The agent belongs to another configuration, or its ownership could
    /// not be read: it is left alone.
    Foreign(PathBuf),
}

/// The launchd operations retirement takes, so its decisions are tested
/// without launchd.
pub trait LegacyLaunchd {
    fn plist(&self) -> &Path;
    fn exists(&self) -> impl Future<Output = bool> + Send;
    /// Whether the agent provably runs this configuration's listener.
    fn owned(&self) -> impl Future<Output = Result<bool>> + Send;
    /// Unload the job and confirm it and its recorded process are gone.
    fn unload(&self) -> impl Future<Output = Result<()>> + Send;
    fn remove(&self) -> impl Future<Output = Result<()>> + Send;
}

/// Retire an owned agent: unload it, then remove its plist. A foreign or
/// unidentifiable one is left alone; a failed unload leaves the plist.
pub async fn retire_with(launchd: &impl LegacyLaunchd) -> Result<Retired> {
    let plist = launchd.plist().to_owned();
    if !launchd.exists().await {
        return Ok(Retired::Absent);
    }
    match launchd.owned().await {
        Ok(true) => {}
        Ok(false) => return Ok(Retired::Foreign(plist)),
        Err(error) => {
            tracing::info!(%error, "the GitHub events launch agent's ownership is unknown");
            return Ok(Retired::Foreign(plist));
        }
    }
    launchd.unload().await?;
    launchd.remove().await?;
    Ok(Retired::Removed(plist))
}

struct Launchd<'a, 'b> {
    agent: &'a Agent<'b>,
    plist: PathBuf,
}

impl LegacyLaunchd for Launchd<'_, '_> {
    fn plist(&self) -> &Path {
        &self.plist
    }

    async fn exists(&self) -> bool {
        tokio::fs::try_exists(&self.plist).await.unwrap_or(false)
    }

    async fn owned(&self) -> Result<bool> {
        owns_agent(self.agent, &self.plist).await
    }

    async fn unload(&self) -> Result<()> {
        unload_agent(self.agent, &self.plist).await
    }

    async fn remove(&self) -> Result<()> {
        tokio::fs::remove_file(&self.plist)
            .await
            .with_context(|| format!("remove {}", self.plist.display()))
    }
}

/// Whether launchd has the legacy `com.wt.events` agent loaded. Unknown
/// (an unreadable job table) counts as loaded only when its plist exists,
/// so a process never binds the port beside an agent that may hold it.
pub async fn legacy_agent_loaded(agent: &Agent<'_>) -> bool {
    if !cfg!(target_os = "macos")
        || !tokio::fs::try_exists(plist_path(agent.home))
            .await
            .unwrap_or(false)
    {
        return false;
    }
    launch_agent_status(agent)
        .await
        .map_or(true, |status| status.loaded)
}

/// Retire the legacy launch agent under the per-user events lock. The
/// listener runs inside the wt service (or an in-process board) now.
pub async fn retire_legacy_agent(agent: &Agent<'_>) -> Result<Retired> {
    let plist = plist_path(agent.home);
    if !tokio::fs::try_exists(&plist).await.unwrap_or(false) {
        return Ok(Retired::Absent);
    }
    let _lock = lock_user_events(agent).await?;
    retire_with(&Launchd { agent, plist }).await
}

/// The launch agent always starts the stable launcher, so a reloaded daemon
/// runs the installed build. That can differ from this process's build: a
/// session that just installed an update, or a development binary.
async fn agent_build(home: &Path) -> String {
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

/// What the legacy launch agent's management needs: the configuration and
/// a process runner, never the database. `wt service reconcile` runs it
/// from a freshly installed build while an older service may still hold
/// the database.
pub struct Agent<'a> {
    pub config: &'a Config,
    pub home: &'a Path,
    pub cwd: &'a Path,
    pub processes: &'a wt_platform::process::ProcessRunner,
    pub cancellation: &'a CancellationToken,
}

impl<'a> Agent<'a> {
    pub fn of(context: &'a AppContext) -> Self {
        Self {
            config: &context.config,
            home: &context.home,
            cwd: &context.cwd,
            processes: &context.processes,
            cancellation: &context.cancellation,
        }
    }
}

pub async fn lock_user_events(agent: &Agent<'_>) -> Result<wt_platform::lock::FileLock> {
    Ok(wt_platform::lock::FileLock::acquire(
        &agent.home.join(".cache/wt"),
        EVENT_LOCK,
        "manage GitHub events agent",
        agent.cancellation,
    )
    .await?)
}

pub async fn launchctl(
    agent: &Agent<'_>,
    action: &str,
    plist: &Path,
) -> Result<wt_platform::process::ProcessOutput> {
    launchctl_with(agent, action, plist, agent.cancellation).await
}

async fn launchctl_with(
    agent: &Agent<'_>,
    action: &str,
    plist: &Path,
    cancellation: &CancellationToken,
) -> Result<wt_platform::process::ProcessOutput> {
    if !cfg!(target_os = "macos") {
        bail!("GitHub events launchd management is supported only on macOS");
    }
    let mut spec = CommandSpec::new("launchctl")
        .args([action, "-w"])
        .args([plist.as_os_str()]);
    spec.timeout = Duration::from_secs(20);
    agent
        .processes
        .run(spec, cancellation)
        .await
        .context("run launchctl")
}

/// Stop an owned launch agent before changing or removing its plist.
/// `launchctl unload` may fail when the job was already absent, so its exit
/// status alone is not enough to decide whether it is safe to proceed. Query
/// launchd's job table and continue only after the exact label is absent and
/// every PID recorded for the owned daemon before unload has exited.
async fn unload_agent(agent: &Agent<'_>, plist: &Path) -> Result<()> {
    let prior_launchd = launch_agent_status(agent).await?;
    let prior_state = wt_events::read_state(&events_directory(agent.config))
        .await
        .context("read GitHub events daemon state before unload")?;
    let known_pids = known_daemon_pids(prior_launchd.pid, prior_state.as_ref());

    let unload = launchctl(agent, "unload", plist).await;
    let unload_error = match unload {
        Ok(result) if result.status.success() => None,
        Ok(result) => Some(format!(
            "launchctl unload failed: {}",
            result.stderr_text().trim()
        )),
        Err(error) => Some(format!("launchctl unload could not run: {error:#}")),
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match launch_agent_status(agent).await {
            Ok(status) if !status.loaded && known_pids.iter().all(|pid| !pid_alive(*pid)) => {
                return Ok(());
            }
            Ok(status) if unload_error.is_some() && status.loaded => {
                let detail = unload_error
                    .as_deref()
                    .unwrap_or("launchctl unload returned success, but the job remains loaded");
                bail!(
                    "could not stop GitHub events launch agent; {detail}. The plist was left in place at {}. Check `launchctl list` and retry `wt events uninstall`",
                    plist.display()
                );
            }
            Ok(status) if tokio::time::Instant::now() >= deadline => {
                let mut pending = known_pids
                    .iter()
                    .copied()
                    .filter(|pid| pid_alive(*pid))
                    .collect::<Vec<_>>();
                pending.sort_unstable();
                pending.dedup();
                let detail = if status.loaded {
                    "launchd still lists the job".to_owned()
                } else {
                    format!("recorded daemon PID(s) are still alive: {pending:?}")
                };
                bail!(
                    "could not stop GitHub events launch agent; {detail}. The plist was left in place at {}. Check `launchctl list` and retry `wt events uninstall`",
                    plist.display()
                );
            }
            Ok(_) => {}
            Err(error) => bail!(
                "could not confirm GitHub events launch agent is unloaded: {error:#}. The plist was left in place at {}",
                plist.display()
            ),
        }
        tokio::select! {
            _ = agent.cancellation.cancelled() => bail!(
                "cancelled before confirming GitHub events launch agent was unloaded; the plist was left in place at {}",
                plist.display()
            ),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

/// The PIDs an unload must see exit: the one launchd runs the job as, and
/// the one the daemon recorded for itself while that daemon still runs.
fn known_daemon_pids(
    launchd: Option<u32>,
    state: Option<&wt_events::EventDaemonState>,
) -> Vec<u32> {
    let mut pids = Vec::from_iter(launchd);
    if let Some(pid) = state
        .filter(|state| daemon_alive(state))
        .and_then(|state| state.pid)
        && !pids.contains(&pid)
    {
        pids.push(pid);
    }
    pids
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
    #[cfg(target_os = "macos")]
    if let Some(recorded) = state.started_at {
        // Another user's process cannot be read, and it cannot be this
        // user's launch agent either.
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return process_started_ms(pid).is_some_and(|started| started <= started_at_ms + 5_000);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = started_at_ms;
        true
    }
}

/// A process's start in wall-clock milliseconds: boot time plus its start
/// in clock ticks since boot (`/proc/<pid>/stat` field 22).
#[cfg(target_os = "linux")]
fn process_started_ms(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may hold spaces and parentheses; fields resume
    // after its last ')', with field 3 first.
    let rest = &stat[stat.rfind(')')? + 1..];
    let ticks: u64 = rest.split_whitespace().nth(19)?.parse().ok()?;
    let boot_s: u64 = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // SAFETY: sysconf has no memory-safety preconditions.
    let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    (per_second > 0).then(|| boot_s * 1_000 + ticks * 1_000 / per_second)
}

#[cfg(target_os = "macos")]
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

#[derive(Default)]
struct LaunchAgentStatus {
    loaded: bool,
    pid: Option<u32>,
}

async fn launch_agent_status(agent: &Agent<'_>) -> Result<LaunchAgentStatus> {
    if !cfg!(target_os = "macos") {
        bail!("GitHub events launchd management is supported only on macOS");
    }
    let mut spec = CommandSpec::new("launchctl").args(["list"]);
    spec.timeout = Duration::from_secs(20);
    spec.output_limit = 1024 * 1024;
    let result = agent
        .processes
        .run(spec, agent.cancellation)
        .await
        .context("query launchd job state")?;
    if !result.status.success() {
        bail!("launchctl list failed: {}", result.stderr_text().trim());
    }
    if result.stdout_truncated {
        bail!("launchctl list output was truncated; job state is unknown");
    }
    let output = result.stdout_text();
    let mut lines = output.lines().filter(|line| !line.trim().is_empty());
    let header = lines
        .next()
        .context("launchctl list returned no job table; job state is unknown")?;
    if header.split_whitespace().collect::<Vec<_>>() != ["PID", "Status", "Label"] {
        bail!("launchctl list returned an unrecognized job table; job state is unknown");
    }
    let mut status = LaunchAgentStatus::default();
    for line in lines {
        let columns = line.split_whitespace().collect::<Vec<_>>();
        if columns.len() != 3 {
            bail!("launchctl list returned an unrecognized job row; job state is unknown");
        }
        let pid = if columns[0] == "-" {
            None
        } else {
            Some(
                columns[0]
                    .parse::<u32>()
                    .context("launchctl list returned an invalid PID; job state is unknown")?,
            )
        };
        if columns[1] != "-" {
            columns[1]
                .parse::<i32>()
                .context("launchctl list returned an invalid status; job state is unknown")?;
        }
        if columns[2] == LAUNCHD_LABEL {
            if status.loaded {
                bail!("launchctl list returned duplicate GitHub events job rows");
            }
            status.loaded = true;
            status.pid = pid;
        }
    }
    Ok(status)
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
            && state.writer_sha.as_deref() != Some(agent_build(&context.home).await.as_str())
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

async fn owns_agent(agent: &Agent<'_>, plist: &Path) -> Result<bool> {
    let mut spec = CommandSpec::new("plutil")
        .args(["-convert", "json", "-o", "-"])
        .args([plist.as_os_str()]);
    spec.timeout = Duration::from_secs(5);
    let output = agent.processes.run(spec, agent.cancellation).await?;
    if !output.status.success() {
        return Ok(false);
    }
    let parsed: serde_json::Value = match serde_json::from_slice(&output.stdout) {
        Ok(value) => value,
        Err(_) => return Ok(false),
    };
    let (global, repo) = config_environment(agent);
    Ok(agent_matches(
        &parsed,
        &global,
        &repo,
        &events_directory(agent.config),
        agent.cwd,
    ))
}

/// Whether a parsed launch agent plist runs the daemon for this configuration.
///
/// An empty `WT_REPO_CONFIG` means the daemon discovers its repository config
/// itself, which lands on the same file whenever the events directory (keyed
/// by repository identity) matches. Comparing it literally made every session
/// wt launches, which pins the selector, treat a shell-installed agent as
/// another configuration's and leave it on a stale build.
fn agent_matches(
    parsed: &serde_json::Value,
    expected_global: &str,
    expected_repo: &str,
    expected_dir: &Path,
    cwd: &Path,
) -> bool {
    let Some(env) = parsed
        .get("EnvironmentVariables")
        .and_then(serde_json::Value::as_object)
    else {
        return false;
    };
    let repo = env
        .get("WT_REPO_CONFIG")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let global = env
        .get("WT_CONFIG")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            env.get("XDG_CONFIG_HOME")
                .and_then(serde_json::Value::as_str)
                .map(|p| format!("{p}/wt/config.toml"))
        })
        .or_else(|| {
            env.get("HOME")
                .and_then(serde_json::Value::as_str)
                .map(|p| format!("{p}/.config/wt/config.toml"))
        });
    let log = |name: &str| expected_dir.join(name).to_string_lossy().into_owned();
    (repo.is_empty() || canonical_optional(repo, cwd) == expected_repo)
        && global.is_some_and(|path| canonical_optional(&path, cwd) == expected_global)
        && parsed
            .get("StandardOutPath")
            .and_then(serde_json::Value::as_str)
            == Some(log("daemon.out.log").as_str())
        && parsed
            .get("StandardErrorPath")
            .and_then(serde_json::Value::as_str)
            == Some(log("daemon.err.log").as_str())
}

// The legacy launch agent, operated while this repository's wt service is
// disabled: then no service hosts the listener, and an installed agent
// keeps receiving webhooks with no board open, as before the service.

/// What [`reconcile`] did with the per-user launch agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reconciled {
    /// `[github.events]` is not configured or no launch agent is installed.
    NotInstalled,
    /// The agent belongs to another configuration or its ownership is unknown.
    Foreign,
    /// The running daemon already carries the installed build.
    Current,
    /// The agent was reloaded onto this build.
    Restarted { build: String },
}

/// Reload this configuration's launch agent when its daemon is not running
/// the build the launcher now starts. Disabled integrations and foreign or
/// unknown launch agents are left alone.
pub async fn reconcile(agent: &Agent<'_>) -> Result<Reconciled> {
    if agent.config.github.events.is_none() {
        return Ok(Reconciled::NotInstalled);
    }
    let plist = plist_path(agent.home);
    if !tokio::fs::try_exists(&plist).await.unwrap_or(false) {
        return Ok(Reconciled::NotInstalled);
    }
    let _lock = lock_user_events(agent).await?;
    if !owns_agent(agent, &plist).await? {
        return Ok(Reconciled::Foreign);
    }
    let build = agent_build(agent.home).await;
    let events_dir = events_directory(agent.config);
    let prior_state = wt_events::read_state(&events_dir).await.ok().flatten();
    if prior_state.as_ref().is_some_and(|state| {
        state.writer_sha.as_deref() == Some(build.as_str()) && daemon_alive(state)
    }) {
        return Ok(Reconciled::Current);
    }
    let prior_pid = prior_state.and_then(|state| state.pid);
    let result = while_unloaded(
        unload_agent(agent, &plist),
        install_agent_locked(agent, &plist),
        reload_after_unload(agent, &plist),
    )
    .await?;
    if !result.status.success() {
        bail!(
            "could not reload GitHub events launch agent: {}",
            result.stderr_text().trim()
        )
    }
    wait_for_new_daemon(agent, &build, prior_pid, Duration::from_secs(10)).await?;
    Ok(Reconciled::Restarted { build })
}

/// Rewrite the plist between an unload and a reload of the launch agent.
/// `unload -w` disables the job even when confirming the unload then fails
/// (cancellation, a `launchctl list` error, a daemon slow to exit), so the
/// reload runs whatever the unload reported and the earliest failure is the
/// one returned. A failed unload leaves the old plist to be reloaded, as
/// does a failed rewrite.
async fn while_unloaded<T>(
    unload: impl Future<Output = Result<()>>,
    change: impl Future<Output = Result<()>>,
    reload: impl Future<Output = Result<T>>,
) -> Result<T> {
    let unloaded = unload.await;
    let changed = match &unloaded {
        Ok(()) => change.await,
        Err(_) => Ok(()),
    };
    let reloaded = reload.await;
    unloaded?;
    let reloaded = reloaded?;
    changed?;
    Ok(reloaded)
}

/// Reload after a completed unload. `unload -w` also disables the job, so a
/// cancellation between the two would leave the daemon off until a manual
/// restart; the reload therefore ignores cancellation and relies on its own
/// launchctl timeout.
async fn reload_after_unload(
    agent: &Agent<'_>,
    plist: &Path,
) -> Result<wt_platform::process::ProcessOutput> {
    launchctl_with(agent, "load", plist, &CancellationToken::new()).await
}

pub async fn install_agent(agent: &Agent<'_>) -> Result<()> {
    ensure_configured(agent)?;
    let _lock = lock_user_events(agent).await?;
    let plist = plist_path(agent.home);
    if tokio::fs::try_exists(&plist).await? && !owns_agent(agent, &plist).await? {
        bail!(
            "events launch agent already exists but its repository ownership is unknown or belongs elsewhere; leaving it unchanged"
        )
    }
    if resolve_secret(agent.config).await.is_err() {
        ensure_secret(agent.config).await?;
        if resolve_secret(agent.config).await.is_err() {
            bail!(
                "a persistent webhook secret is required before installing the agent; set [github.events].secret or secret_file"
            )
        }
    }
    let events_dir = events_directory(agent.config);
    tokio::fs::create_dir_all(&events_dir).await?;
    tokio::fs::create_dir_all(plist.parent().unwrap()).await?;
    let xml = plist_contents(agent)?;
    write_atomic(&plist, xml.as_bytes()).await?;
    println!("installed launchd agent at {}", plist.display());
    Ok(())
}

pub async fn agent_mutation(agent: &Agent<'_>, action: &str) -> Result<i32> {
    let _lock = lock_user_events(agent).await?;
    let plist = plist_path(agent.home);
    if action == "install" {
        install_agent_locked(agent, &plist).await?;
        return Ok(0);
    }
    if !tokio::fs::try_exists(&plist).await? {
        bail!(
            "no launchd agent at {}; run `wt events install` first",
            plist.display()
        );
    }
    if !owns_agent(agent, &plist).await? {
        bail!("events launch agent belongs to another configuration or its ownership is unknown");
    }
    if action == "uninstall" {
        unload_agent(agent, &plist).await?;
        tokio::fs::remove_file(&plist).await?;
        println!("removed {}", plist.display());
        return Ok(0);
    }
    let old_pid = if action == "restart" {
        wt_events::read_state(&events_directory(agent.config))
            .await
            .ok()
            .flatten()
            .and_then(|state| state.pid)
    } else {
        None
    };
    let verb = if action == "restart" { "load" } else { action };
    let result = if action == "restart" {
        while_unloaded(
            unload_agent(agent, &plist),
            install_agent_locked(agent, &plist),
            reload_after_unload(agent, &plist),
        )
        .await?
    } else {
        if action == "load" {
            install_agent_locked(agent, &plist).await?;
        }
        launchctl(agent, verb, &plist).await?
    };
    if !result.status.success() {
        bail!("launchctl {verb} failed: {}", result.stderr_text().trim());
    }
    if action == "restart" {
        let build = agent_build(agent.home).await;
        wait_for_new_daemon(agent, &build, old_pid, Duration::from_secs(10)).await?;
    }
    if verb != "load" {
        println!("stopped {LAUNCHD_LABEL}");
        return Ok(0);
    }
    if action != "restart" {
        // launchctl returns before the daemon has written its state.
        let build = agent_build(agent.home).await;
        let _ = wait_for_new_daemon(agent, &build, None, Duration::from_secs(3)).await;
    }
    match running_daemon(agent).await {
        Some(daemon) => println!("started {LAUNCHD_LABEL}: {daemon}"),
        None => println!("started {LAUNCHD_LABEL}"),
    }
    Ok(0)
}

/// The live daemon's version, build and pid, for a command that just started
/// it: which build answers is otherwise a second command away.
pub async fn running_daemon(agent: &Agent<'_>) -> Option<String> {
    let state = wt_events::read_state(&events_directory(agent.config))
        .await
        .ok()
        .flatten()
        .filter(daemon_alive)?;
    let build = state.writer_sha.as_deref()?;
    let version = state
        .writer_version
        .as_deref()
        .filter(|_| state.writer_version_sha == state.writer_sha);
    let pid = state
        .pid
        .map_or(String::new(), |pid| format!(", pid {pid}"));
    Some(match version {
        Some(version) => format!("wt {version} ({build}){pid}"),
        None => format!("build {build}{pid}"),
    })
}

async fn install_agent_locked(agent: &Agent<'_>, plist: &Path) -> Result<()> {
    ensure_configured(agent)?;
    tokio::fs::create_dir_all(events_directory(agent.config)).await?;
    ensure_secret(agent.config).await?;
    if resolve_secret(agent.config).await.is_err() {
        bail!(
            "a persistent webhook secret is required before installing the agent; set [github.events].secret or secret_file"
        )
    }
    tokio::fs::create_dir_all(plist.parent().unwrap()).await?;
    write_atomic(plist, plist_contents(agent)?.as_bytes()).await?;
    Ok(())
}

async fn wait_for_new_daemon(
    agent: &Agent<'_>,
    build: &str,
    prior_pid: Option<u32>,
    timeout: Duration,
) -> Result<()> {
    let events_dir = events_directory(agent.config);
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let state = wt_events::read_state(&events_dir).await.ok().flatten();
        if state.as_ref().is_some_and(|state| {
            state.writer_sha.as_deref() == Some(build)
                && state.pid != prior_pid
                && daemon_alive(state)
        }) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "events daemon did not become ready within {}s",
                timeout.as_secs()
            );
        }
        tokio::select! {
            _ = agent.cancellation.cancelled() => bail!("events daemon wait cancelled"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

fn plist_contents(agent: &Agent<'_>) -> Result<String> {
    let events = agent
        .config
        .github
        .events
        .as_ref()
        .context("[github.events] is not configured")?;
    let _ = events;
    let launcher =
        install_root(agent.home)
            .join("bin")
            .join(if cfg!(windows) { "wt.exe" } else { "wt" });
    if !launcher.is_file() {
        bail!(
            "native stable launcher is missing at {}; install wt before installing the GitHub events agent",
            launcher.display()
        );
    }
    let (global, repo) = config_environment(agent);
    let mut env = vec![
        ("HOME", agent.home.to_string_lossy().into_owned()),
        (
            "PATH",
            std::env::var("PATH")
                .unwrap_or_else(|_| "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".into()),
        ),
        ("WT_CONFIG", global),
    ];
    env.push(("WT_REPO_CONFIG", repo));
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        env.push(("XDG_CONFIG_HOME", xdg.to_string_lossy().into_owned()));
    }
    let dir = events_directory(agent.config);
    let arguments = [
        launcher.to_string_lossy().into_owned(),
        "events".into(),
        "serve".into(),
    ];
    let arg_lines = arguments
        .iter()
        .map(|arg| format!("    <string>{}</string>", xml_escape(arg)))
        .collect::<Vec<_>>()
        .join("\n");
    let env_lines = env
        .iter()
        .map(|(key, value)| {
            format!(
                "    <key>{}</key>\n    <string>{}</string>",
                xml_escape(key),
                xml_escape(value)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>{LAUNCHD_LABEL}</string>\n<key>ProgramArguments</key><array>\n{arg_lines}\n</array>\n<key>EnvironmentVariables</key><dict>\n{env_lines}\n</dict>\n<key>RunAtLoad</key><true/><key>KeepAlive</key><true/>\n<key>StandardOutPath</key><string>{}</string>\n<key>StandardErrorPath</key><string>{}</string>\n</dict></plist>\n",
        xml_escape(&dir.join("daemon.out.log").to_string_lossy()),
        xml_escape(&dir.join("daemon.err.log").to_string_lossy())
    ))
}

fn ensure_configured(agent: &Agent<'_>) -> Result<()> {
    agent
        .config
        .github
        .events
        .as_ref()
        .context("[github.events] is not configured")?;
    Ok(())
}

async fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("agent path has no parent")?;
    tokio::fs::create_dir_all(parent).await?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn config_environment(agent: &Agent<'_>) -> (String, String) {
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| agent.home.join(".config"));
    let global = std::env::var_os("WT_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| xdg.join("wt/config.toml"));
    // The loaded selection, not the variable: a discovered config has no
    // variable but still decides which repository the daemon serves.
    let repo = agent.config.repository_config.as_deref();
    (
        canonical_path(&global, agent.cwd),
        repo.map_or(String::new(), |path| canonical_path(path, agent.cwd)),
    )
}

fn canonical_path(path: &Path, cwd: &Path) -> String {
    let expanded = if let Ok(rest) = path.strip_prefix("~") {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
    } else if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    };
    std::fs::canonicalize(&expanded)
        .unwrap_or(expanded)
        .to_string_lossy()
        .into_owned()
}

fn canonical_optional(value: &str, cwd: &Path) -> String {
    if value.is_empty() {
        String::new()
    } else {
        canonical_path(Path::new(value), cwd)
    }
}

pub fn plist_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"))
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
    let seconds = (now_millis().saturating_sub(timestamp)) / 1_000;
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3_600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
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

    #[tokio::test]
    async fn a_failed_unload_still_reloads_the_agent_and_reports_the_unload() {
        let steps = std::sync::Mutex::new(Vec::new());
        let step = |name: &'static str, result: Result<()>| {
            let steps = &steps;
            async move {
                steps.lock().unwrap().push(name);
                result
            }
        };
        let error = while_unloaded(
            step(
                "unload",
                Err(anyhow::anyhow!("cancelled before confirming")),
            ),
            step("install", Ok(())),
            step("load", Ok(())),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "cancelled before confirming");
        // The old plist is reloaded: nothing rewrote it after a failed unload.
        assert_eq!(*steps.lock().unwrap(), ["unload", "load"]);
        steps.lock().unwrap().clear();
        let error = while_unloaded(
            step("unload", Ok(())),
            step("install", Err(anyhow::anyhow!("no secret"))),
            step("load", Ok(())),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "no secret");
        assert_eq!(*steps.lock().unwrap(), ["unload", "install", "load"]);
    }

    #[test]
    fn plist_xml_escaping_handles_path_specials() {
        assert_eq!(xml_escape("a&b<c>\"'"), "a&amp;b&lt;c&gt;&quot;&apos;");
    }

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

    #[test]
    fn a_shell_installed_agent_still_belongs_to_a_session_that_pins_the_repo_config() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let events = cwd.join("cache/events");
        let repo_config = cwd.join("repo/.wt.toml");
        std::fs::create_dir_all(repo_config.parent().unwrap()).unwrap();
        std::fs::write(&repo_config, "").unwrap();
        let global = canonical_path(&cwd.join("config.toml"), cwd);
        let repo = canonical_path(&repo_config, cwd);
        let plist = |repo_env: &str, events: &Path| {
            serde_json::json!({
                "EnvironmentVariables": {
                    "WT_CONFIG": cwd.join("config.toml"),
                    "WT_REPO_CONFIG": repo_env,
                },
                "StandardOutPath": events.join("daemon.out.log"),
                "StandardErrorPath": events.join("daemon.err.log"),
            })
        };
        // Installed from a shell, the daemon discovers the same repo config.
        assert!(agent_matches(
            &plist("", &events),
            &global,
            &repo,
            &events,
            cwd
        ));
        assert!(agent_matches(
            &plist(&repo_config.to_string_lossy(), &events),
            &global,
            &repo,
            &events,
            cwd
        ));
        // A different repository config or events directory is someone else's.
        assert!(!agent_matches(
            &plist(&cwd.join("other/.wt.toml").to_string_lossy(), &events),
            &global,
            &repo,
            &events,
            cwd
        ));
        assert!(!agent_matches(
            &plist("", &cwd.join("other/events")),
            &global,
            &repo,
            &events,
            cwd
        ));
        assert!(!agent_matches(
            &plist("", &events),
            "/elsewhere.toml",
            &repo,
            &events,
            cwd
        ));
    }

    #[tokio::test]
    async fn a_reload_targets_the_installed_build_not_the_running_one() {
        let root = tempfile::tempdir().unwrap();
        // No install state: only this process's own build is known.
        assert_eq!(
            installed_build(root.path().to_path_buf()).await,
            wt_app_core::build_info::build_id()
        );
        // After an update the launcher starts the new build, even while an
        // older session performs the reconcile.
        let paths = wt_update::InstallPaths::new(root.path()).unwrap();
        let mut state = wt_update::InstallState::new(wt_update::Channel::Stable);
        state.current = Some(
            wt_update::VersionId::new("v9.9.9", "newbuild", wt_app_core::build_info::target())
                .unwrap(),
        );
        std::fs::write(paths.state_file(), state.to_json().unwrap()).unwrap();
        assert_eq!(installed_build(root.path().to_path_buf()).await, "newbuild");
    }

    /// `state.json` keeps the daemon's PID after it exits. This process
    /// stands in for an unrelated one that was later given the same number.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_reused_daemon_pid_is_not_the_daemon() {
        let recorded = |started_at| wt_events::EventDaemonState {
            pid: Some(std::process::id()),
            started_at: Some(started_at),
            ..Default::default()
        };
        let gone = recorded(now_millis() - 86_400_000);
        assert!(known_daemon_pids(None, Some(&gone)).is_empty());
        // launchd's own PID for the job is never second-guessed.
        assert_eq!(known_daemon_pids(Some(7), Some(&gone)), [7]);
        // A daemon records its start after its process began, so one that
        // is still running, hung or not, keeps blocking the unload.
        let running = recorded(now_millis());
        assert_eq!(
            known_daemon_pids(None, Some(&running)),
            [std::process::id()]
        );
    }

    /// launchd as retirement sees it: the calls it made, in order.
    struct FakeLaunchd {
        exists: bool,
        owned: Result<bool, &'static str>,
        unload: Result<(), &'static str>,
        calls: std::sync::Mutex<Vec<&'static str>>,
    }

    impl FakeLaunchd {
        fn new(exists: bool, owned: Result<bool, &'static str>) -> Self {
            Self {
                exists,
                owned,
                unload: Ok(()),
                calls: Default::default(),
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl LegacyLaunchd for FakeLaunchd {
        fn plist(&self) -> &Path {
            Path::new("/home/a/Library/LaunchAgents/com.wt.events.plist")
        }

        async fn exists(&self) -> bool {
            self.exists
        }

        async fn owned(&self) -> Result<bool> {
            self.calls.lock().unwrap().push("owned");
            self.owned.map_err(|error| anyhow::anyhow!(error))
        }

        async fn unload(&self) -> Result<()> {
            self.calls.lock().unwrap().push("unload");
            self.unload.map_err(|error| anyhow::anyhow!(error))
        }

        async fn remove(&self) -> Result<()> {
            self.calls.lock().unwrap().push("remove");
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_owned_legacy_agent_is_unloaded_then_removed() {
        let launchd = FakeLaunchd::new(true, Ok(true));
        assert_eq!(
            retire_with(&launchd).await.unwrap(),
            Retired::Removed(launchd.plist().to_owned())
        );
        assert_eq!(launchd.calls(), ["owned", "unload", "remove"]);
    }

    #[tokio::test]
    async fn a_foreign_or_unidentifiable_agent_is_left_alone() {
        for owned in [Ok(false), Err("plutil failed")] {
            let launchd = FakeLaunchd::new(true, owned);
            assert_eq!(
                retire_with(&launchd).await.unwrap(),
                Retired::Foreign(launchd.plist().to_owned())
            );
            assert_eq!(launchd.calls(), ["owned"]);
        }
    }

    #[tokio::test]
    async fn an_absent_agent_needs_nothing() {
        let launchd = FakeLaunchd::new(false, Ok(true));
        assert_eq!(retire_with(&launchd).await.unwrap(), Retired::Absent);
        assert!(launchd.calls().is_empty());
    }

    /// The plist names the job to unload: it stays while the job may run.
    #[tokio::test]
    async fn a_failed_unload_keeps_the_plist() {
        let mut launchd = FakeLaunchd::new(true, Ok(true));
        launchd.unload = Err("still loaded");
        assert!(retire_with(&launchd).await.is_err());
        assert_eq!(launchd.calls(), ["owned", "unload"]);
    }
}
