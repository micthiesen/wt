use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use thiserror::Error;
use tokio::{io::AsyncWriteExt, net::TcpStream};
use tokio_util::sync::CancellationToken;
use wt_config::DevServerConfig as Settings;
use wt_platform::{
    lock::{FileLock, LockError},
    process::{CommandSpec, ProcessError, ProcessRunner},
};
use wt_store::{RepositoryIdentity, Store, StoreError};
use wt_tmux::{CreateSession, OptionScope, PaneTarget, TmuxClient, TmuxError, WindowTarget};
use wt_vcs::{GitRepository, RepositoryError, WorktreeRecord};

use crate::{
    DevWaiter, QueueReport,
    queue::{self, QueueError},
    supervisor::SupervisorConfig,
};

const PORT_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
const PORT_RELEASE_TIMEOUT: Duration = Duration::from_secs(3);
/// How often a ready wait looks at a server that is still starting: a
/// marker read, a session listing and a local connect.
const READY_POLL: Duration = Duration::from_millis(250);
/// How long a ready wait leaves an unhealthy server before asking again.
/// The health command is the project's own and may be costly, and what it
/// waits for (a migration replay) does not finish in a fraction of a second.
const HEALTH_RETRY: Duration = Duration::from_secs(2);
const STOP_COMMAND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const HEALTH_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// Shortest health check a ready wait runs, even at its deadline.
const HEALTH_CHECK_FLOOR: Duration = Duration::from_secs(1);
const SESSION_SUFFIX: &str = "-dev";
/// Marker a successful stop hook leaves: what the dev command created
/// outside its process tree has been torn down. Builds that predate it read
/// it as no marker, which they treat like `stopped`.
const MARKER_RELEASED: &str = "released";

#[derive(Clone)]
pub struct DevServerConfig {
    pub main_clone: PathBuf,
    pub dev_dir: PathBuf,
    pub lock_dir: PathBuf,
    pub state: StateConfig,
    pub settings: Settings,
    pub tmux: TmuxClient,
    pub executable: PathBuf,
    pub config_selector: Option<PathBuf>,
    pub home: PathBuf,
}

#[derive(Clone, Debug)]
pub struct StateConfig {
    pub path: PathBuf,
    pub identity: RepositoryIdentity,
}

#[derive(Clone, Debug)]
pub struct DevWorktree {
    pub slug: String,
    pub path: PathBuf,
    pub branch: String,
}

impl From<&WorktreeRecord> for DevWorktree {
    fn from(record: &WorktreeRecord) -> Self {
        Self {
            slug: record.target.slug().to_owned(),
            path: PathBuf::from(&record.target.path),
            branch: record.target.branch.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DevStartOptions {
    /// Start normally when a slot is free, even if ordinary waiters exist.
    /// Promoted waiters still have priority.
    pub respect_priority: bool,
    /// Extra arguments for the configured command. `None` keeps the ones
    /// the server was last started with.
    pub args: Option<Vec<String>>,
}

impl Default for DevStartOptions {
    fn default() -> Self {
        Self {
            respect_priority: true,
            args: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevHealth {
    pub ok: bool,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartStatus {
    pub count: i64,
    pub last_exit: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitingStatus {
    pub rank: i64,
    pub since: f64,
}

/// Wire-compatible with the remote JSON and UI board DTO. Health is kept
/// separate because it is an on-demand command that can take up to a minute.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevServerStatus {
    pub running: bool,
    pub starting: bool,
    pub crashed: bool,
    pub port: Option<u16>,
    pub url: Option<String>,
    pub since: Option<f64>,
    pub waiting: Option<WaitingStatus>,
    pub rebased_since: Option<bool>,
    pub restarts: Option<RestartStatus>,
    /// Extra arguments the server was started with.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HolderState {
    Up,
    Crashed,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevSlotHolder {
    pub slug: String,
    pub state: HolderState,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevSlotReport {
    pub limit: Option<u32>,
    pub free: Option<u32>,
    /// None means tmux inventory could not be read, not an empty fleet.
    pub holders: Option<Vec<DevSlotHolder>>,
    pub waiters: Vec<DevWaiter>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DevSlotDecision {
    pub ok: bool,
    pub limit: Option<u32>,
    pub free: Option<u32>,
    pub holders: Vec<DevSlotHolder>,
    pub yielding_to: Vec<DevWaiter>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DevStartOutcome {
    Started { port: u16, url: String },
    Adopted { port: u16, url: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReadyOutcome {
    Ready { health: Option<DevHealth> },
    Crashed,
    Timeout,
    Unhealthy(DevHealth),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WaitOutcome {
    Acquired,
    TimedOut,
}

#[derive(Debug, Error)]
pub enum DevServerError {
    #[error("development server is not configured")]
    NotConfigured,
    #[error("invalid worktree slug {0:?}")]
    InvalidSlug(String),
    #[error("development server operation cancelled")]
    Cancelled,
    #[error(transparent)]
    Supervisor(#[from] crate::SupervisorError),
    #[error("development server operation lock: {0}")]
    Lock(#[from] LockError),
    #[error("development server queue: {0}")]
    Queue(#[from] QueueError),
    #[error("development server process: {0}")]
    Process(#[from] ProcessError),
    #[error("development server tmux: {0}")]
    Tmux(#[from] TmuxError),
    #[error("development server state: {0}")]
    Store(#[from] StoreError),
    #[error("development server inventory: {0}")]
    Repository(#[from] RepositoryError),
    #[error("development server I/O at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("development server JSON at {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("dev-server slots full ({holders}/{limit}): {slugs}")]
    SlotFull {
        limit: u32,
        holders: u32,
        slugs: String,
        yielding_to: Vec<String>,
    },
    #[error(
        "stop_command failed for {slug}; external resources are unconfirmed, so reset_command was not run"
    )]
    StopBeforeResetFailed { slug: String, output: String },
    #[error("stop_command failed for {slug}; external resources may remain: {output}")]
    StopCommandFailed { slug: String, output: String },
    #[error("reset_command failed for {slug}: {output}")]
    ResetCommandFailed { slug: String, output: String },
    #[error(
        "the dev server for {slug} is up with {}; stop it first to start it with {}",
        describe_args(running),
        describe_args(requested)
    )]
    ArgsDiffer {
        slug: String,
        running: Vec<String>,
        requested: Vec<String>,
    },
    #[error("no free dev-server port in the configured range")]
    NoPort,
    #[error("tmux session {0} did not become available")]
    SessionUnavailable(String),
    #[error("dev-server status failed for {slug}: {message}")]
    StatusRow { slug: String, message: String },
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevStatusRow {
    pub slug: String,
    pub status: Option<DevServerStatus>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevStatusSnapshot {
    pub worktrees: Vec<DevStatusRow>,
    pub slots: DevSlotReport,
}

#[derive(Clone)]
pub struct DevServerService {
    config: DevServerConfig,
    repository: GitRepository,
    processes: ProcessRunner,
    command_prefix: Vec<String>,
}

impl DevServerService {
    pub fn new(
        config: DevServerConfig,
        repository: GitRepository,
        processes: ProcessRunner,
    ) -> Self {
        Self {
            config,
            repository,
            processes,
            command_prefix: Vec::new(),
        }
    }

    pub fn with_command_prefix(mut self, prefix: Vec<String>) -> Self {
        self.command_prefix = prefix;
        self
    }

    pub fn config(&self) -> &DevServerConfig {
        &self.config
    }

    pub async fn start(
        &self,
        worktree: &DevWorktree,
        options: DevStartOptions,
        cancellation: &CancellationToken,
    ) -> Result<DevStartOutcome, DevServerError> {
        let _worktree_lock = FileLock::acquire(
            &self.config.lock_dir,
            &worktree.slug,
            "start dev server",
            cancellation,
        )
        .await?;
        self.start_locked(worktree, options, cancellation, false)
            .await
    }

    async fn start_locked(
        &self,
        worktree: &DevWorktree,
        options: DevStartOptions,
        cancellation: &CancellationToken,
        slot_lock_held: bool,
    ) -> Result<DevStartOutcome, DevServerError> {
        validate_slug(&worktree.slug)?;
        let before = self
            .status(&worktree.slug, &worktree.path, cancellation)
            .await?;
        // Someone may be using the server that is up; a different variant
        // replaces it only through an explicit stop or reset.
        if let Some(requested) = &options.args
            && *requested != before.args
            && (before.running || before.starting)
        {
            return Err(DevServerError::ArgsDiffer {
                slug: worktree.slug.clone(),
                running: before.args,
                requested: requested.clone(),
            });
        }
        let args = options.args.clone().unwrap_or_else(|| before.args.clone());
        if before.starting
            && let Some(port) = before.port
        {
            return Ok(DevStartOutcome::Adopted {
                port,
                url: self.url(port),
            });
        }

        let _slots_lock = if self.config.settings.max_concurrent.is_some() && !slot_lock_held {
            Some(
                FileLock::acquire(
                    &self.config.lock_dir,
                    "dev-slots",
                    "allocate dev-server slot",
                    cancellation,
                )
                .await?,
            )
        } else {
            None
        };
        if let Some(limit) = self.config.settings.max_concurrent {
            let mut report = self.slot_report(cancellation).await?;
            let holders = report
                .holders
                .clone()
                .ok_or_else(|| DevServerError::SlotFull {
                    limit,
                    holders: 0,
                    slugs: "tmux session inventory unavailable".into(),
                    yielding_to: Vec::new(),
                })?;
            if !decide_slot(
                &worktree.slug,
                &holders,
                Some(limit),
                &report.waiters,
                options.respect_priority,
            )
            .ok
            {
                self.reclaim_orphan_sessions(&holders, cancellation).await?;
                report = self.slot_report(cancellation).await?;
            }
            let holders = report.holders.ok_or_else(|| DevServerError::SlotFull {
                limit,
                holders: 0,
                slugs: "tmux session inventory unavailable".into(),
                yielding_to: Vec::new(),
            })?;
            let decision = decide_slot(
                &worktree.slug,
                &holders,
                Some(limit),
                &report.waiters,
                options.respect_priority,
            );
            if !decision.ok {
                return Err(DevServerError::SlotFull {
                    limit,
                    holders: decision.holders.len() as u32,
                    slugs: decision
                        .holders
                        .iter()
                        .map(|holder| holder.slug.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    yielding_to: decision
                        .yielding_to
                        .iter()
                        .map(|waiter| waiter.slug.clone())
                        .collect(),
                });
            }
        }

        let session = session_name(&worktree.slug);
        self.config
            .tmux
            .kill_session(&session, cancellation)
            .await?;
        if let Some(old_port) = self.read_port(&worktree.slug).await? {
            let deadline = tokio::time::Instant::now() + PORT_RELEASE_TIMEOUT;
            while tokio::time::Instant::now() < deadline
                && probe_port(old_port).await != PortProbe::Free
            {
                tokio::select! {
                    _ = cancellation.cancelled() => return Err(DevServerError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(150)) => {}
                }
            }
        }
        let port = self.allocate_port(&worktree.slug, cancellation).await?;
        self.write_args(&worktree.slug, &args).await?;
        let sha = self
            .git_text(&worktree.path, ["rev-parse", "HEAD"], cancellation)
            .await?;
        let mut command = vec![
            "env".to_owned(),
            format!("HOME={}", self.config.home.display()),
            "WT_AGENT=".to_owned(),
        ];
        if let Some(config_selector) = &self.config.config_selector {
            command.push(format!("WT_REPO_CONFIG={}", config_selector.display()));
        }
        command.extend([
            self.config.executable.to_string_lossy().into_owned(),
            "_dev-supervise".to_owned(),
            "--slug".to_owned(),
            worktree.slug.clone(),
            "--path".to_owned(),
            worktree.path.to_string_lossy().into_owned(),
            "--port".to_owned(),
            port.to_string(),
        ]);
        // Start the supervisor as the pane's command. Injecting a command into
        // a newly created interactive shell races its startup and readline
        // initialization, which can consume Enter without executing the line.
        self.config
            .tmux
            .create_session(
                &CreateSession {
                    name: session.clone(),
                    cwd: worktree.path.clone(),
                    command,
                    width: None,
                    height: None,
                },
                cancellation,
            )
            .await?;
        let launch_result = self
            .config
            .tmux
            .set_option(
                &OptionScope::Window(WindowTarget::active_session_window(&session)),
                "remain-on-exit",
                Some("on"),
                cancellation,
            )
            .await;
        if let Err(error) = launch_result {
            let _ = self.config.tmux.kill_session(&session, cancellation).await;
            return Err(error.into());
        }
        if let Err(error) = self.write_marker(&worktree.slug, "running").await {
            let _ = self.config.tmux.kill_session(&session, cancellation).await;
            return Err(error);
        }
        if let Err(error) = self.write_started_sha(&worktree.slug, &sha).await {
            let _ = self.config.tmux.kill_session(&session, cancellation).await;
            let _ = self.write_marker(&worktree.slug, "stopped").await;
            return Err(error);
        }
        Ok(DevStartOutcome::Started {
            port,
            url: self.url(port),
        })
    }

    pub async fn stop(
        &self,
        worktree: &DevWorktree,
        cancellation: &CancellationToken,
    ) -> Result<(), DevServerError> {
        let _lock = FileLock::acquire(
            &self.config.lock_dir,
            &worktree.slug,
            "stop dev server",
            cancellation,
        )
        .await?;
        let outcome = self.stop_locked(worktree, cancellation).await;
        self.write_args(&worktree.slug, &[]).await?;
        let outcome = outcome?;
        if !outcome.success {
            return Err(DevServerError::StopCommandFailed {
                slug: worktree.slug.clone(),
                output: outcome.output,
            });
        }
        Ok(())
    }

    /// Compatibility endpoint for supervisors generated by older releases.
    /// It preserves the crashed marker, captures the useful pane tail before
    /// ending the session, runs the configured stop hook, and frees its slot.
    pub async fn legacy_give_up(
        &self,
        worktree: &DevWorktree,
        cancellation: &CancellationToken,
    ) -> Result<(), DevServerError> {
        validate_slug(&worktree.slug)?;
        let _lock = FileLock::acquire(
            &self.config.lock_dir,
            &worktree.slug,
            "record legacy dev-server give-up",
            cancellation,
        )
        .await?;
        let session = session_name(&worktree.slug);
        let pane = self
            .config
            .tmux
            .capture_pane(
                &PaneTarget::active_session_pane(&session),
                Some(2000),
                cancellation,
            )
            .await
            .unwrap_or_default();
        let useful = crate::supervisor::useful_crash_output(&pane);
        if !useful.is_empty() {
            self.write_crash_log(&worktree.slug, &useful).await?;
        }
        self.write_marker(&worktree.slug, "crashed").await?;
        let port = self.read_port(&worktree.slug).await?;
        let hook = self
            .run_hook(
                "stop_command",
                self.config.settings.stop_command.as_deref(),
                &worktree.slug,
                &worktree.path,
                port,
                cancellation,
            )
            .await?;
        if !hook.success {
            tracing::warn!(slug = worktree.slug, output = %hook.output, "legacy dev give-up stop command failed");
        }
        self.config
            .tmux
            .kill_session(&session, cancellation)
            .await?;
        Ok(())
    }

    /// Stop helper for a lifecycle operation that already owns `<slug>.lock`.
    /// Passing that lock documents the lock-order contract and avoids a
    /// self-deadlock when `wt rm` tears down a dev server before removing a slug.
    pub async fn stop_under_lifecycle_lock(
        &self,
        worktree: &DevWorktree,
        _lifecycle_lock: &FileLock,
        cancellation: &CancellationToken,
    ) -> Result<(), DevServerError> {
        let ended = self
            .config
            .tmux
            .kill_session(&session_name(&worktree.slug), cancellation)
            .await?;
        self.write_args(&worktree.slug, &[]).await?;
        // A removal of a worktree whose server never ran, or whose last stop
        // hook succeeded with nothing started since, has nothing for the hook
        // to release. Running it anyway let a hook that no longer works for an
        // old checkout hold that worktree for a server that was not up.
        if !ended && self.teardown_settled(&worktree.slug).await? {
            return Ok(());
        }
        let outcome = self.teardown_locked(worktree, cancellation).await?;
        if !outcome.success {
            return Err(DevServerError::StopCommandFailed {
                slug: worktree.slug.clone(),
                output: outcome.output,
            });
        }
        Ok(())
    }

    /// Whether nothing the dev command created can still be up: no marker
    /// (wt never started a server for this slug), or the marker a
    /// successful stop hook leaves. Any other content, including one wt does
    /// not recognise, leaves the hook to run.
    async fn teardown_settled(&self, slug: &str) -> Result<bool, DevServerError> {
        let path = self.config.dev_dir.join(format!("{slug}.state"));
        match tokio::fs::read_to_string(&path).await {
            Ok(value) => Ok(value.trim() == MARKER_RELEASED),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(source) => Err(DevServerError::Io { path, source }),
        }
    }

    /// [`Self::stop_under_lifecycle_lock`] for a worktree whose checkout no
    /// longer exists: the server's session is ended and nothing else. The
    /// `stop_command` runs inside the checkout, so it cannot run. Returns
    /// whether one is configured and was therefore skipped.
    pub async fn end_session_under_lifecycle_lock(
        &self,
        worktree: &DevWorktree,
        _lifecycle_lock: &FileLock,
        cancellation: &CancellationToken,
    ) -> Result<bool, DevServerError> {
        self.config
            .tmux
            .kill_session(&session_name(&worktree.slug), cancellation)
            .await?;
        let _ = self.write_marker(&worktree.slug, "stopped").await;
        let _ = self.write_args(&worktree.slug, &[]).await;
        Ok(self.config.settings.stop_command.is_some())
    }

    async fn stop_locked(
        &self,
        worktree: &DevWorktree,
        cancellation: &CancellationToken,
    ) -> Result<HookOutcome, DevServerError> {
        let session = session_name(&worktree.slug);
        self.config
            .tmux
            .kill_session(&session, cancellation)
            .await?;
        self.teardown_locked(worktree, cancellation).await
    }

    /// Records the server stopped and runs the stop hook. Only a hook that
    /// ran and succeeded marks the environment released; a failed one stays
    /// `stopped`, so the next removal runs it again. With no hook configured
    /// nothing was released, and a hook added later must still run.
    async fn teardown_locked(
        &self,
        worktree: &DevWorktree,
        cancellation: &CancellationToken,
    ) -> Result<HookOutcome, DevServerError> {
        let _ = self.write_marker(&worktree.slug, "stopped").await;
        let outcome = self
            .run_hook(
                "stop_command",
                self.config.settings.stop_command.as_deref(),
                &worktree.slug,
                &worktree.path,
                self.read_port(&worktree.slug).await?,
                cancellation,
            )
            .await?;
        if outcome.success && self.config.settings.stop_command.is_some() {
            let _ = self.write_marker(&worktree.slug, MARKER_RELEASED).await;
        }
        Ok(outcome)
    }

    /// Stop, run `reset_command`, and start again, with `args` when given
    /// and otherwise the ones the server last ran with.
    pub async fn reset(
        &self,
        worktree: &DevWorktree,
        args: Option<Vec<String>>,
        cancellation: &CancellationToken,
    ) -> Result<DevStartOutcome, DevServerError> {
        let _lock = FileLock::acquire(
            &self.config.lock_dir,
            &worktree.slug,
            "reset dev server",
            cancellation,
        )
        .await?;
        let _slots_lock = if let Some(limit) = self.config.settings.max_concurrent {
            let lock = FileLock::acquire(
                &self.config.lock_dir,
                "dev-slots",
                "reserve dev-server slot for reset",
                cancellation,
            )
            .await?;
            let report = self.slot_report(cancellation).await?;
            let holders = report.holders.ok_or_else(|| DevServerError::SlotFull {
                limit,
                holders: 0,
                slugs: "tmux session inventory unavailable".into(),
                yielding_to: Vec::new(),
            })?;
            let decision =
                decide_slot(&worktree.slug, &holders, Some(limit), &report.waiters, true);
            if !decision.ok {
                return Err(DevServerError::SlotFull {
                    limit,
                    holders: decision.holders.len() as u32,
                    slugs: decision
                        .holders
                        .iter()
                        .map(|holder| holder.slug.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    yielding_to: decision
                        .yielding_to
                        .into_iter()
                        .map(|waiter| waiter.slug)
                        .collect(),
                });
            }
            Some(lock)
        } else {
            None
        };
        let stopped = self.stop_locked(worktree, cancellation).await?;
        if !stopped.success {
            return Err(DevServerError::StopBeforeResetFailed {
                slug: worktree.slug.clone(),
                output: stopped.output,
            });
        }
        let port = self.read_port(&worktree.slug).await?;
        let reset = self
            .run_hook(
                "reset_command",
                self.config.settings.reset_command.as_deref(),
                &worktree.slug,
                &worktree.path,
                port,
                cancellation,
            )
            .await?;
        if !reset.success {
            return Err(DevServerError::ResetCommandFailed {
                slug: worktree.slug.clone(),
                output: reset.output,
            });
        }
        let options = DevStartOptions {
            args,
            ..DevStartOptions::default()
        };
        self.start_locked(worktree, options, cancellation, true)
            .await
    }

    pub async fn status(
        &self,
        slug: &str,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<DevServerStatus, DevServerError> {
        let snapshot = self
            .status_all(
                &[DevWorktree {
                    slug: slug.to_owned(),
                    path: path.to_path_buf(),
                    branch: String::new(),
                }],
                cancellation,
            )
            .await?;
        let row = snapshot
            .worktrees
            .into_iter()
            .next()
            .expect("one requested status row");
        row.status.ok_or_else(|| DevServerError::StatusRow {
            slug: row.slug,
            message: row.error.unwrap_or_else(|| "unknown status error".into()),
        })
    }

    /// Read a fleet status snapshot with one read-only state connection, one
    /// tmux inventory and one queue scan. Per-row filesystem/git failures are
    /// returned alongside healthy rows so a missing checkout cannot hide the
    /// rest of the fleet. Row work is bounded to eight concurrent operations.
    pub async fn status_all(
        &self,
        worktrees: &[DevWorktree],
        cancellation: &CancellationToken,
    ) -> Result<DevStatusSnapshot, DevServerError> {
        if worktrees.is_empty() {
            let report = self.slot_report(cancellation).await?;
            return Ok(DevStatusSnapshot {
                worktrees: Vec::new(),
                slots: report,
            });
        }
        let state_config = self.config.state.clone();
        let state_path = state_config.path.clone();
        let state = tokio::task::spawn_blocking(move || {
            let mut store = Store::open_read_only(state_config.path, state_config.identity)?;
            store.read_wt_state()
        })
        .await
        .map_err(|error| DevServerError::Io {
            path: state_path,
            source: io::Error::other(error.to_string()),
        })??;
        let sessions = self.dev_sessions(cancellation).await?;
        let waiters = queue::list(&self.config.dev_dir, &self.config.lock_dir, cancellation)
            .await?
            .waiters;
        let capacity = 8_usize;
        let mut next = 0;
        let mut tasks = tokio::task::JoinSet::new();
        let mut rows: Vec<Option<DevStatusRow>> = Vec::with_capacity(worktrees.len());
        while next < worktrees.len() || !tasks.is_empty() {
            while next < worktrees.len() && tasks.len() < capacity {
                let worktree = worktrees[next].clone();
                validate_slug(&worktree.slug)?;
                let row_state = state
                    .get("slugs")
                    .and_then(|slugs| slugs.get(&worktree.slug))
                    .cloned()
                    .unwrap_or(Value::Null);
                let session = DevSession::of(&sessions, &worktree.slug);
                let queue = waiters.clone();
                let service = self.clone();
                let cancellation = cancellation.clone();
                let index = next;
                tasks.spawn(async move {
                    let result = service
                        .status_from_snapshot(
                            &worktree.slug,
                            &worktree.path,
                            &row_state,
                            session,
                            &queue,
                            &cancellation,
                        )
                        .await;
                    (index, worktree.slug, result)
                });
                next += 1;
            }
            let Some(result) = tasks.join_next().await else {
                break;
            };
            let (index, slug, result) = result.map_err(|error| DevServerError::Io {
                path: self.config.dev_dir.clone(),
                source: io::Error::other(error.to_string()),
            })?;
            if rows.len() <= index {
                rows.resize_with(index + 1, || None);
            }
            rows[index] = Some(match result {
                Ok(status) => DevStatusRow {
                    slug,
                    status: Some(status),
                    error: None,
                },
                Err(error) => DevStatusRow {
                    slug,
                    status: None,
                    error: Some(error.to_string()),
                },
            });
        }
        let holders = self.holders(&sessions).await?;
        let limit = self.config.settings.max_concurrent;
        let free = limit.map(|limit| limit.saturating_sub(holders.len() as u32));
        Ok(DevStatusSnapshot {
            worktrees: rows.into_iter().flatten().collect(),
            slots: DevSlotReport {
                limit,
                free,
                holders: Some(holders),
                waiters,
            },
        })
    }

    async fn status_from_snapshot(
        &self,
        slug: &str,
        path: &Path,
        state: &Value,
        session: DevSession,
        waiters: &[DevWaiter],
        cancellation: &CancellationToken,
    ) -> Result<DevServerStatus, DevServerError> {
        let port = state
            .get("devPort")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok());
        let marker = self.read_marker(slug).await?;
        let attempts = self.read_attempts(slug).await?;
        let rank = waiters.iter().position(|waiter| waiter.slug == slug);
        let waiting = rank.map(|rank| WaitingStatus {
            rank: rank as i64,
            since: waiters[rank].since as f64,
        });
        let since = self.marker_mtime(slug).await?;
        let args = self.read_args(slug).await?;
        let started_sha = state.get("devStartedSha").and_then(Value::as_str);
        // A stopped server has no running environment that can be stale. Avoid
        // a Git subprocess per idle worktree on every fleet snapshot.
        let rebased_since = if session == DevSession::Supervised
            && let Some(started_sha) = started_sha
        {
            let output = self
                .processes
                .run(
                    CommandSpec::new("git")
                        .args(["merge-base", "--is-ancestor", started_sha, "HEAD"])
                        .cwd(path),
                    cancellation,
                )
                .await?;
            if output.status.success() {
                Some(false)
            } else if output.status.code() == Some(1) {
                Some(true)
            } else {
                None
            }
        } else {
            None
        };
        let base = DevServerStatus {
            running: false,
            starting: false,
            crashed: false,
            port,
            url: None,
            since,
            waiting,
            rebased_since,
            restarts: attempts,
            args,
        };
        if session != DevSession::Supervised {
            return Ok(
                if session == DevSession::Orphaned || marker.as_deref() == Some("crashed") {
                    DevServerStatus {
                        crashed: true,
                        ..base
                    }
                } else {
                    base
                },
            );
        }
        let probe = match port {
            Some(port) => probe_port(port).await,
            None => PortProbe::Free,
        };
        if probe == PortProbe::Listening
            || (probe == PortProbe::Unknown && marker.as_deref() == Some("running"))
        {
            let port = port.ok_or(DevServerError::SessionUnavailable(slug.to_owned()))?;
            return Ok(DevServerStatus {
                running: true,
                url: Some(self.url(port)),
                ..base
            });
        }
        if marker.as_deref() == Some("crashed") {
            return Ok(DevServerStatus {
                crashed: true,
                ..base
            });
        }
        Ok(DevServerStatus {
            starting: marker.as_deref() == Some("running"),
            ..base
        })
    }

    pub async fn health(
        &self,
        worktree: &DevWorktree,
        cancellation: &CancellationToken,
    ) -> Result<Option<DevHealth>, DevServerError> {
        self.health_within(worktree, HEALTH_COMMAND_TIMEOUT, cancellation)
            .await
    }

    /// Run the configured `health_command`, killing it after `timeout`
    /// (capped at [`HEALTH_COMMAND_TIMEOUT`]); a hung check is unhealthy.
    async fn health_within(
        &self,
        worktree: &DevWorktree,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Option<DevHealth>, DevServerError> {
        let Some(template) = self.config.settings.health_command.as_deref() else {
            return Ok(None);
        };
        let port = self.read_port(&worktree.slug).await?;
        let command = substitute(template, &worktree.slug, &worktree.path, port);
        let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/bash".into());
        let mut spec = CommandSpec::new(shell)
            .args(["-lc", command.as_str()])
            .cwd(&worktree.path);
        spec.timeout = timeout.min(HEALTH_COMMAND_TIMEOUT);
        if let Some(port) = port {
            spec.env
                .push(("PORT".into(), Some(port.to_string().into())));
        }
        let output = match self.processes.run(spec, cancellation).await {
            Ok(output) => output,
            // A hung check is an unhealthy answer, not a failed status read.
            Err(ProcessError::Timeout { timeout, .. }) => {
                return Ok(Some(health_timed_out(timeout)));
            }
            Err(error) => return Err(error.into()),
        };
        let message = first_nonempty(&output.stdout_text())
            .or_else(|| first_nonempty(&output.stderr_text()))
            .unwrap_or_else(|| {
                if output.status.success() {
                    "healthy".into()
                } else {
                    format!(
                        "health_command exited {}",
                        output
                            .status
                            .code()
                            .map_or("unknown".into(), |code| code.to_string())
                    )
                }
            });
        Ok(Some(DevHealth {
            ok: output.status.success(),
            message,
        }))
    }

    /// Wait until the server listens and the configured `health_command`
    /// passes. An unhealthy answer is retried rather than believed: a check
    /// that runs once cannot tell "not yet" (a migration replay in progress)
    /// from "wrong", so the quiescence wait lives here once.
    pub async fn wait_ready(
        &self,
        worktree: &DevWorktree,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<ReadyOutcome, DevServerError> {
        poll_ready(
            tokio::time::Instant::now() + timeout,
            cancellation,
            || async {
                let marker = self.read_marker(&worktree.slug).await?;
                let sessions = self.dev_sessions(cancellation).await?;
                if marker.as_deref() == Some("crashed")
                    || DevSession::of(&sessions, &worktree.slug) != DevSession::Supervised
                {
                    return Ok(ServerPhase::Crashed);
                }
                Ok(match self.read_port(&worktree.slug).await? {
                    Some(port) if probe_port(port).await == PortProbe::Listening => {
                        ServerPhase::Listening
                    }
                    _ => ServerPhase::Starting,
                })
            },
            |budget| self.health_within(worktree, budget, cancellation),
        )
        .await
    }

    pub async fn wait_for_slot(
        &self,
        slug: &str,
        timeout: Duration,
        cancellation: &CancellationToken,
        mut on_wait: impl FnMut(usize),
    ) -> Result<WaitOutcome, DevServerError> {
        validate_slug(slug)?;
        let _waiter = queue::join(
            &self.config.dev_dir,
            &self.config.lock_dir,
            slug,
            cancellation,
        )
        .await?;
        let deadline = tokio::time::Instant::now() + timeout;
        let result = async {
            loop {
                if cancellation.is_cancelled() {
                    return Err(DevServerError::Cancelled);
                }
                let report = self.slot_report(cancellation).await?;
                let holders = report.holders.ok_or_else(|| DevServerError::SlotFull {
                    limit: report.limit.unwrap_or(1),
                    holders: 0,
                    slugs: "tmux session inventory unavailable".into(),
                    yielding_to: Vec::new(),
                })?;
                let waiters =
                    queue::list(&self.config.dev_dir, &self.config.lock_dir, cancellation)
                        .await?
                        .waiters;
                let rank = waiters
                    .iter()
                    .position(|waiter| waiter.slug == slug)
                    .unwrap_or(0);
                let decision = decide_slot(slug, &holders, report.limit, &waiters, true);
                if decision.ok
                    && (decision.free.is_none()
                        || (rank as u32) < decision.free.unwrap_or(u32::MAX))
                {
                    return Ok(WaitOutcome::Acquired);
                }
                if tokio::time::Instant::now() >= deadline {
                    return Ok(WaitOutcome::TimedOut);
                }
                on_wait(rank);
                tokio::select! {
                    _ = cancellation.cancelled() => return Err(DevServerError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
            }
        }
        .await;
        match result {
            Ok(WaitOutcome::Acquired) => Ok(WaitOutcome::Acquired),
            other => {
                queue::leave(&self.config.dev_dir, &self.config.lock_dir, slug).await?;
                other
            }
        }
    }

    pub async fn clear_waiter(&self, slug: &str) -> Result<(), DevServerError> {
        queue::leave(&self.config.dev_dir, &self.config.lock_dir, slug).await?;
        Ok(())
    }

    pub async fn queue_report(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<QueueReport, DevServerError> {
        Ok(queue::list(&self.config.dev_dir, &self.config.lock_dir, cancellation).await?)
    }

    pub async fn set_waiter_priority(
        &self,
        slug: &str,
        priority: i32,
        cancellation: &CancellationToken,
    ) -> Result<Option<DevWaiter>, DevServerError> {
        Ok(queue::set_priority(
            &self.config.dev_dir,
            &self.config.lock_dir,
            slug,
            priority,
            cancellation,
        )
        .await?)
    }

    /// Slug of every `<slug>-dev` session, with whether its supervisor is
    /// still running. `remain-on-exit` keeps the pane of a supervisor that
    /// exited outside its own cleanup, so a session alone proves nothing.
    async fn dev_sessions(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<BTreeMap<String, bool>, DevServerError> {
        let mut sessions = BTreeMap::new();
        for pane in self.config.tmux.list_all_panes(cancellation).await? {
            if let Some(slug) = pane.session_name.strip_suffix(SESSION_SUFFIX) {
                *sessions.entry(slug.to_owned()).or_insert(false) |= !pane.dead;
            }
        }
        Ok(sessions)
    }

    /// A session whose supervisor is gone holds its slot as a crashed one:
    /// what its command created outside the process tree may still be up.
    async fn holders(
        &self,
        sessions: &BTreeMap<String, bool>,
    ) -> Result<Vec<DevSlotHolder>, DevServerError> {
        let mut holders = Vec::new();
        for (slug, supervised) in sessions {
            let state =
                if !supervised || self.read_marker(slug).await?.as_deref() == Some("crashed") {
                    HolderState::Crashed
                } else {
                    HolderState::Up
                };
            holders.push(DevSlotHolder {
                slug: slug.clone(),
                state,
            });
        }
        Ok(holders)
    }

    pub async fn slot_report(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<DevSlotReport, DevServerError> {
        let sessions = self.dev_sessions(cancellation).await?;
        let holders = self.holders(&sessions).await?;
        let limit = self.config.settings.max_concurrent;
        let free = limit.map(|limit| limit.saturating_sub(holders.len() as u32));
        let waiters = queue::list(&self.config.dev_dir, &self.config.lock_dir, cancellation)
            .await?
            .waiters;
        Ok(DevSlotReport {
            limit,
            free,
            holders: Some(holders),
            waiters,
        })
    }

    pub async fn logs(
        &self,
        slug: &str,
        lines: u32,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, DevServerError> {
        validate_slug(slug)?;
        let session = session_name(slug);
        if self
            .config
            .tmux
            .session_exists(&session, cancellation)
            .await?
        {
            return Ok(Some(
                self.config
                    .tmux
                    .capture_pane(
                        &PaneTarget::active_session_pane(&session),
                        Some(lines),
                        cancellation,
                    )
                    .await?,
            ));
        }
        let path = self.config.dev_dir.join(format!("{slug}.crash.log"));
        match tokio::fs::read_to_string(&path).await {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(DevServerError::Io { path, source }),
        }
    }

    pub async fn run_supervisor(
        &self,
        worktree: &DevWorktree,
        port: u16,
        cancellation: CancellationToken,
    ) -> Result<crate::SupervisorExit, DevServerError> {
        let args = self.read_args(&worktree.slug).await?;
        crate::run_supervisor(
            SupervisorConfig {
                slug: worktree.slug.clone(),
                path: worktree.path.clone(),
                command_prefix: self.command_prefix.clone(),
                command: dev_command(&self.config.settings.command, port, &args),
                stop_command: self.config.settings.stop_command.clone(),
                port,
                dev_dir: self.config.dev_dir.clone(),
                tmux: self.config.tmux.clone(),
                processes: self.processes.clone(),
                shell: std::env::var_os("SHELL")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("/bin/bash")),
                pane: std::env::var("TMUX_PANE").ok(),
            },
            cancellation,
        )
        .await
        .map_err(DevServerError::from)
    }

    async fn reclaim_orphan_sessions(
        &self,
        holders: &[DevSlotHolder],
        cancellation: &CancellationToken,
    ) -> Result<(), DevServerError> {
        let live_rows = self.repository.inventory(cancellation).await?;
        let live = live_rows
            .into_iter()
            .map(|row| row.target.slug().to_owned())
            .collect::<BTreeSet<_>>();
        for holder in holders {
            if live.contains(&holder.slug) {
                continue;
            }
            let session = session_name(&holder.slug);
            if holder.state == HolderState::Crashed
                && let Ok(log) = self
                    .config
                    .tmux
                    .capture_pane(
                        &PaneTarget::active_session_pane(&session),
                        Some(2000),
                        cancellation,
                    )
                    .await
            {
                self.write_crash_log(&holder.slug, &log).await?;
            }
            self.config
                .tmux
                .kill_session(&session, cancellation)
                .await?;
            let _ = self
                .run_hook(
                    "stop_command",
                    self.config.settings.stop_command.as_deref(),
                    &holder.slug,
                    &self.config.main_clone,
                    self.read_port(&holder.slug).await?,
                    cancellation,
                )
                .await?;
        }
        Ok(())
    }

    async fn allocate_port(
        &self,
        slug: &str,
        cancellation: &CancellationToken,
    ) -> Result<u16, DevServerError> {
        let recorded = self.read_port(slug).await?;
        // One inventory read per start: reservations held by slugs whose
        // worktree is gone must not exhaust the range.
        let mut live_slugs = self
            .repository
            .inventory(cancellation)
            .await?
            .into_iter()
            .map(|row| row.target.slug().to_owned())
            .collect::<BTreeSet<_>>();
        live_slugs.insert(slug.to_owned());
        let range_start = u32::from(self.config.settings.port_base);
        let range_end = range_start
            .saturating_add(self.config.settings.port_range)
            .min(u16::MAX as u32 + 1);
        claim_available_port(
            range_start..range_end,
            recorded,
            cancellation,
            probe_port,
            |candidates| {
                let owned_slug = slug.to_owned();
                let live_slugs = live_slugs.clone();
                self.mutate_store(move |store| {
                    store.claim_dev_port(&owned_slug, &candidates, &live_slugs)
                })
            },
        )
        .await
    }

    async fn read_port(&self, slug: &str) -> Result<Option<u16>, DevServerError> {
        let state = self.read_state(slug).await?;
        Ok(state
            .get("devPort")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok()))
    }

    async fn read_state(&self, slug: &str) -> Result<Value, DevServerError> {
        let config = self.config.state.clone();
        let slug = slug.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut store = Store::open(config.path, config.identity)?;
            Ok::<_, StoreError>(store.read_slug_state(&slug)?.unwrap_or(Value::Null))
        })
        .await
        .map_err(|error| DevServerError::Io {
            path: self.config.state.path.clone(),
            source: io::Error::other(error.to_string()),
        })?
        .map_err(DevServerError::Store)
    }

    async fn mutate_store<R: Send + 'static>(
        &self,
        mutate: impl FnOnce(&mut Store) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, DevServerError> {
        let config = self.config.state.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = Store::open(config.path, config.identity)?;
            mutate(&mut store)
        })
        .await
        .map_err(|error| DevServerError::Io {
            path: self.config.state.path.clone(),
            source: io::Error::other(error.to_string()),
        })?
        .map_err(DevServerError::Store)
    }

    async fn write_started_sha(&self, slug: &str, sha: &str) -> Result<(), DevServerError> {
        let slug = slug.to_owned();
        let sha = sha.to_owned();
        self.mutate_store(move |store| store.set_slug_dev_started_sha(&slug, Some(&sha)))
            .await
    }

    async fn write_marker(&self, slug: &str, marker: &str) -> Result<(), DevServerError> {
        let path = self.config.dev_dir.join(format!("{slug}.state"));
        tokio::fs::create_dir_all(&self.config.dev_dir)
            .await
            .map_err(|source| DevServerError::Io {
                path: self.config.dev_dir.clone(),
                source,
            })?;
        tokio::fs::write(&path, marker)
            .await
            .map_err(|source| DevServerError::Io { path, source })
    }

    /// Records the extra arguments the supervisor reads at launch; none
    /// removes the record.
    async fn write_args(&self, slug: &str, args: &[String]) -> Result<(), DevServerError> {
        let path = self.config.dev_dir.join(format!("{slug}.args"));
        if args.is_empty() {
            return match tokio::fs::remove_file(&path).await {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(DevServerError::Io {
                    path,
                    source: error,
                }),
                _ => Ok(()),
            };
        }
        tokio::fs::create_dir_all(&self.config.dev_dir)
            .await
            .map_err(|source| DevServerError::Io {
                path: self.config.dev_dir.clone(),
                source,
            })?;
        let text = serde_json::to_string(args).map_err(|source| DevServerError::Json {
            path: path.clone(),
            source,
        })?;
        tokio::fs::write(&path, text)
            .await
            .map_err(|source| DevServerError::Io { path, source })
    }

    async fn read_args(&self, slug: &str) -> Result<Vec<String>, DevServerError> {
        let path = self.config.dev_dir.join(format!("{slug}.args"));
        match tokio::fs::read_to_string(&path).await {
            Ok(text) => {
                serde_json::from_str(&text).map_err(|source| DevServerError::Json { path, source })
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(source) => Err(DevServerError::Io { path, source }),
        }
    }

    async fn read_marker(&self, slug: &str) -> Result<Option<String>, DevServerError> {
        let path = self.config.dev_dir.join(format!("{slug}.state"));
        match tokio::fs::read_to_string(&path).await {
            Ok(value) => Ok(match value.trim() {
                "running" | "stopped" | "crashed" | MARKER_RELEASED => {
                    Some(value.trim().to_owned())
                }
                _ => None,
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(DevServerError::Io { path, source }),
        }
    }

    async fn read_attempts(&self, slug: &str) -> Result<Option<RestartStatus>, DevServerError> {
        let path = self.config.dev_dir.join(format!("{slug}.state.attempts"));
        match tokio::fs::read_to_string(&path).await {
            Ok(value) => {
                let mut parts = value.split_whitespace();
                let count = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
                let last_exit = parts
                    .next()
                    .and_then(|part| part.parse().ok())
                    .unwrap_or(-1);
                Ok((count > 0).then_some(RestartStatus { count, last_exit }))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(DevServerError::Io { path, source }),
        }
    }

    async fn marker_mtime(&self, slug: &str) -> Result<Option<f64>, DevServerError> {
        let path = self.config.dev_dir.join(format!("{slug}.state"));
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => {
                let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                Ok(Some(
                    modified
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as f64,
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(DevServerError::Io { path, source }),
        }
    }

    async fn write_crash_log(&self, slug: &str, text: &str) -> Result<(), DevServerError> {
        let path = self.config.dev_dir.join(format!("{slug}.crash.log"));
        tokio::fs::create_dir_all(&self.config.dev_dir)
            .await
            .map_err(|source| DevServerError::Io {
                path: self.config.dev_dir.clone(),
                source,
            })?;
        let clipped = text
            .chars()
            .rev()
            .take(100_000)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        tokio::fs::write(&path, clipped)
            .await
            .map_err(|source| DevServerError::Io { path, source })
    }

    async fn run_hook(
        &self,
        label: &'static str,
        template: Option<&str>,
        slug: &str,
        path: &Path,
        port: Option<u16>,
        cancellation: &CancellationToken,
    ) -> Result<HookOutcome, DevServerError> {
        let Some(template) = template else {
            return Ok(HookOutcome {
                success: true,
                output: String::new(),
            });
        };
        let command = substitute(template, slug, path, port);
        let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/bash".into());
        let mut spec = CommandSpec::new(shell)
            .args(["-lc", command.as_str()])
            .cwd(path);
        spec.timeout = STOP_COMMAND_TIMEOUT;
        if let Some(port) = port {
            spec.env
                .push(("PORT".into(), Some(port.to_string().into())));
        }
        let output = self.processes.run(spec, cancellation).await?;
        if output.status.success() {
            return Ok(HookOutcome {
                success: true,
                output: String::new(),
            });
        }
        let detail = [output.stdout_text(), output.stderr_text()]
            .into_iter()
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        tracing::warn!(slug, hook = label, %detail, "development-server teardown hook failed");
        Ok(HookOutcome {
            success: false,
            output: detail,
        })
    }

    async fn git_text<const N: usize>(
        &self,
        cwd: &Path,
        args: [&str; N],
        cancellation: &CancellationToken,
    ) -> Result<String, DevServerError> {
        let output = self
            .processes
            .run(CommandSpec::new("git").args(args).cwd(cwd), cancellation)
            .await?;
        if !output.status.success() {
            return Err(DevServerError::Process(ProcessError::Exit {
                program: "git".into(),
                code: output.status.code(),
                stdout: output.stdout_text(),
                stderr: output.stderr_text(),
            }));
        }
        Ok(output.stdout_text().trim().to_owned())
    }

    fn url(&self, port: u16) -> String {
        self.config
            .settings
            .url
            .replace("{{port}}", &port.to_string())
    }
}

/// The configured command for one launch: each extra argument is quoted as
/// one shell word, so none is read as shell syntax. They go where the
/// template says `{{args}}`, otherwise at the end.
fn dev_command(template: &str, port: u16, args: &[String]) -> String {
    let command = template.replace("{{port}}", &port.to_string());
    let words = args
        .iter()
        .map(|arg| wt_tmux::shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    if command.contains("{{args}}") {
        command.replace("{{args}}", &words)
    } else if words.is_empty() {
        command
    } else {
        format!("{} {words}", command.trim_end())
    }
}

/// Extra arguments as a person would type them after `--`.
pub fn describe_args(args: &[String]) -> String {
    if args.is_empty() {
        return "no extra arguments".into();
    }
    let words = args
        .iter()
        .map(|arg| {
            let plain = !arg.is_empty()
                && arg.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, '-' | '_' | '.' | '/' | '=' | ':' | '@' | ',' | '+' | '%')
                });
            if plain {
                arg.clone()
            } else {
                wt_tmux::shell_quote(arg)
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!("`-- {words}`")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ServerPhase {
    Crashed,
    Starting,
    Listening,
}

fn health_timed_out(timeout: Duration) -> DevHealth {
    DevHealth {
        ok: false,
        message: format!("health_command timed out after {}s", timeout.as_secs()),
    }
}

/// Poll until the server listens and its health check passes, or `deadline`.
/// Each health check gets only the remaining budget (never less than
/// [`HEALTH_CHECK_FLOOR`]), so a hung check cannot overrun the deadline by
/// the full command timeout; an expired check counts as the last unhealthy
/// answer.
async fn poll_ready<P, PF, H, HF>(
    deadline: tokio::time::Instant,
    cancellation: &CancellationToken,
    mut phase: P,
    mut health: H,
) -> Result<ReadyOutcome, DevServerError>
where
    P: FnMut() -> PF,
    PF: std::future::Future<Output = Result<ServerPhase, DevServerError>>,
    H: FnMut(Duration) -> HF,
    HF: std::future::Future<Output = Result<Option<DevHealth>, DevServerError>>,
{
    let mut last_unhealthy = None;
    loop {
        if cancellation.is_cancelled() {
            return Err(DevServerError::Cancelled);
        }
        let mut pause = READY_POLL;
        match phase().await? {
            ServerPhase::Crashed => return Ok(ReadyOutcome::Crashed),
            ServerPhase::Starting => {}
            ServerPhase::Listening => {
                pause = HEALTH_RETRY;
                let budget = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .max(HEALTH_CHECK_FLOOR);
                let report = match tokio::time::timeout(budget, health(budget)).await {
                    Ok(report) => report?,
                    Err(_) => Some(health_timed_out(budget)),
                };
                match report {
                    Some(report) if !report.ok => last_unhealthy = Some(report),
                    report => return Ok(ReadyOutcome::Ready { health: report }),
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(last_unhealthy.map_or(ReadyOutcome::Timeout, ReadyOutcome::Unhealthy));
        }
        tokio::select! {
            _ = cancellation.cancelled() => return Err(DevServerError::Cancelled),
            _ = tokio::time::sleep(pause) => {}
        }
    }
}

#[derive(Debug)]
struct HookOutcome {
    success: bool,
    output: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PortProbe {
    Listening,
    Free,
    Unknown,
}

/// Bound each probe/claim batch, not the search range. OS-free ports can still
/// belong to stopped worktrees, and only the atomic store claim can decide that.
async fn claim_available_port<P, PF, C, CF>(
    range: std::ops::Range<u32>,
    recorded: Option<u16>,
    cancellation: &CancellationToken,
    mut probe: P,
    mut claim: C,
) -> Result<u16, DevServerError>
where
    P: FnMut(u16) -> PF,
    PF: std::future::Future<Output = PortProbe>,
    C: FnMut(Vec<u16>) -> CF,
    CF: std::future::Future<Output = Result<Option<u16>, DevServerError>>,
{
    let recorded = recorded.filter(|port| range.contains(&u32::from(*port)));
    let ports = recorded.into_iter().chain(
        range
            .map(|port| port as u16)
            .filter(|port| Some(*port) != recorded),
    );
    let mut candidates = Vec::with_capacity(8);
    for port in ports {
        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(DevServerError::Cancelled),
            result = probe(port) => result,
        };
        if result == PortProbe::Free {
            candidates.push(port);
        }
        if candidates.len() == 8 {
            if cancellation.is_cancelled() {
                return Err(DevServerError::Cancelled);
            }
            if let Some(port) = claim(std::mem::take(&mut candidates)).await? {
                return Ok(port);
            }
        }
    }
    if cancellation.is_cancelled() {
        return Err(DevServerError::Cancelled);
    }
    if !candidates.is_empty()
        && let Some(port) = claim(candidates).await?
    {
        return Ok(port);
    }
    Err(DevServerError::NoPort)
}

async fn probe_port(port: u16) -> PortProbe {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    match tokio::time::timeout(PORT_PROBE_TIMEOUT, TcpStream::connect(address)).await {
        Ok(Ok(mut stream)) => {
            let _ = stream.shutdown().await;
            PortProbe::Listening
        }
        Ok(Err(error))
            if error.kind() == io::ErrorKind::ConnectionRefused
                || error.kind() == io::ErrorKind::AddrNotAvailable =>
        {
            PortProbe::Free
        }
        Ok(Err(_)) | Err(_) => PortProbe::Unknown,
    }
}

pub fn decide_slot(
    slug: &str,
    holders: &[DevSlotHolder],
    limit: Option<u32>,
    waiters: &[DevWaiter],
    respect_priority: bool,
) -> DevSlotDecision {
    let holders = holders
        .iter()
        .filter(|holder| holder.slug != slug)
        .cloned()
        .collect::<Vec<_>>();
    let free = limit.map(|limit| limit.saturating_sub(holders.len() as u32));
    let mut yielding_to = Vec::new();
    if respect_priority && free.is_some_and(|free| free > 0) {
        let promoted = waiters
            .iter()
            .filter(|waiter| waiter.priority > 0 && waiter.slug != slug)
            .cloned()
            .collect::<Vec<_>>();
        let free_count = free.unwrap_or_default() as usize;
        let earlier_promoted = waiters
            .iter()
            .take_while(|waiter| waiter.slug != slug)
            .filter(|waiter| waiter.priority > 0)
            .count();
        // Only the earliest promoted waiters reserve currently free slots.
        // A promoted waiter within that reservation may claim its own slot;
        // later promoted waiters cannot mutually yield to one another.
        let candidate_promoted = waiters
            .iter()
            .any(|waiter| waiter.slug == slug && waiter.priority > 0);
        let should_yield = if candidate_promoted {
            earlier_promoted >= free_count
        } else {
            promoted.len() >= free_count
        };
        if should_yield {
            yielding_to.extend(promoted.into_iter().take(free_count));
        }
    }
    DevSlotDecision {
        ok: free.is_none() || (free.unwrap_or_default() > 0 && yielding_to.is_empty()),
        limit,
        free,
        holders,
        yielding_to,
    }
}

/// What tmux holds for a slug's dev session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DevSession {
    Absent,
    Supervised,
    /// The session outlived its supervisor: crashed, whatever the marker says.
    Orphaned,
}

impl DevSession {
    fn of(sessions: &BTreeMap<String, bool>, slug: &str) -> Self {
        match sessions.get(slug) {
            None => Self::Absent,
            Some(true) => Self::Supervised,
            Some(false) => Self::Orphaned,
        }
    }
}

pub(crate) fn session_name(slug: &str) -> String {
    format!("{slug}{SESSION_SUFFIX}")
}

pub(crate) fn validate_slug(slug: &str) -> Result<(), DevServerError> {
    if slug.is_empty()
        || slug == "."
        || slug == ".."
        || slug.contains('/')
        || slug.contains('\\')
        || slug.contains(':')
        || slug.chars().any(char::is_control)
    {
        return Err(DevServerError::InvalidSlug(slug.to_owned()));
    }
    Ok(())
}

fn substitute(command: &str, slug: &str, path: &Path, port: Option<u16>) -> String {
    command
        .replace("{{path}}", &path.to_string_lossy())
        .replace("{{slug}}", slug)
        .replace(
            "{{port}}",
            &port.map_or_else(String::new, |port| port.to_string()),
        )
}

fn first_nonempty(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port_store(path: &Path) -> Store {
        Store::open(
            path,
            RepositoryIdentity::new("port-test", "/isolated/port-test"),
        )
        .unwrap()
    }

    /// Every slug these tests reserve for is a live worktree.
    fn all_live() -> BTreeSet<String> {
        (8100..8220)
            .flat_map(|port| [format!("owner-{port}"), format!("winner-{port}")])
            .chain(["new", "own"].map(str::to_owned))
            .collect()
    }

    fn git(cwd: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[tokio::test]
    async fn port_allocation_ignores_reservations_of_removed_worktrees() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let root = temp.path().join("worktrees");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["config", "core.fsmonitor", "false"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        for slug in ["live", "starting"] {
            let path = root.join(slug);
            git(
                &main,
                &["worktree", "add", "-q", "-b", slug, path.to_str().unwrap()],
            );
        }
        // An OS-assigned port nobody listens on once the listener drops.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let state = StateConfig {
            path: temp.path().join("state.sqlite"),
            identity: RepositoryIdentity::new("port-test", "/isolated/port-test"),
        };
        let processes = ProcessRunner::default();
        let service = DevServerService::new(
            DevServerConfig {
                main_clone: main.clone(),
                dev_dir: temp.path().join("dev"),
                lock_dir: temp.path().join("locks"),
                state: state.clone(),
                settings: Settings {
                    command: "true".into(),
                    port_base: port,
                    port_range: 1,
                    ..Settings::default()
                },
                tmux: TmuxClient::new(
                    processes.clone(),
                    wt_tmux::TmuxServer::named("wt-port-test-unused"),
                ),
                executable: PathBuf::from("wt"),
                config_selector: None,
                home: temp.path().to_path_buf(),
            },
            GitRepository::new(
                wt_vcs::RepositoryConfig {
                    main_clone: main.clone(),
                    worktree_root: root.clone(),
                    trunk_branch: "main".into(),
                },
                processes.clone(),
            ),
            processes,
        );
        let cancellation = CancellationToken::new();

        // A slug with no worktree left must not hold the only port.
        port_store(&state.path)
            .set_slug_dev_port("gone", Some(port))
            .unwrap();
        assert_eq!(
            service
                .allocate_port("starting", &cancellation)
                .await
                .unwrap(),
            port
        );

        // A live worktree's reservation still blocks a different slug.
        let mut store = port_store(&state.path);
        store.set_slug_dev_port("starting", None).unwrap();
        store.set_slug_dev_port("live", Some(port)).unwrap();
        assert!(matches!(
            service.allocate_port("starting", &cancellation).await,
            Err(DevServerError::NoPort)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dead_supervisor_pane_is_crashed_not_adopted() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let root = temp.path().join("worktrees");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["config", "core.fsmonitor", "false"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        let path = root.join("live");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "live",
                path.to_str().unwrap(),
            ],
        );
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let state = StateConfig {
            path: temp.path().join("state.sqlite"),
            identity: RepositoryIdentity::new("port-test", "/isolated/port-test"),
        };
        drop(port_store(&state.path));
        // Stands in for a supervisor that dies before its own cleanup. The
        // delay lets `start` set remain-on-exit before the pane exits.
        let supervisor = temp.path().join("supervisor");
        std::fs::write(&supervisor, "#!/bin/sh\nsleep 1\nexit 1\n").unwrap();
        std::fs::set_permissions(&supervisor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let processes = ProcessRunner::default();
        let tmux = TmuxClient::new(
            processes.clone(),
            wt_tmux::TmuxServer::at(temp.path().join("tmux.sock")).with_config_file("/dev/null"),
        );
        let service = DevServerService::new(
            DevServerConfig {
                main_clone: main.clone(),
                dev_dir: temp.path().join("dev"),
                lock_dir: temp.path().join("locks"),
                state,
                settings: Settings {
                    command: "true".into(),
                    port_base: port,
                    port_range: 1,
                    max_concurrent: Some(1),
                    ..Settings::default()
                },
                tmux: tmux.clone(),
                executable: supervisor,
                config_selector: None,
                home: temp.path().to_path_buf(),
            },
            GitRepository::new(
                wt_vcs::RepositoryConfig {
                    main_clone: main.clone(),
                    worktree_root: root.clone(),
                    trunk_branch: "main".into(),
                },
                processes.clone(),
            ),
            processes,
        );
        let worktree = DevWorktree {
            slug: "live".into(),
            path,
            branch: "live".into(),
        };
        let cancellation = CancellationToken::new();
        let result = async {
            let started = service
                .start(&worktree, DevStartOptions::default(), &cancellation)
                .await?;
            assert!(matches!(started, DevStartOutcome::Started { .. }));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !tmux.list_panes("live-dev", &cancellation).await?[0].dead {
                assert!(tokio::time::Instant::now() < deadline, "pane never died");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            let status = service
                .status(&worktree.slug, &worktree.path, &cancellation)
                .await?;
            assert!(
                status.crashed && !status.starting && !status.running,
                "{status:?}"
            );
            // A crashed holder keeps its slot until it is restarted or stopped.
            assert_eq!(
                service.slot_report(&cancellation).await?.holders,
                Some(vec![DevSlotHolder {
                    slug: "live".into(),
                    state: HolderState::Crashed,
                }])
            );
            assert_eq!(
                service
                    .wait_ready(&worktree, Duration::from_secs(1), &cancellation)
                    .await?,
                ReadyOutcome::Crashed
            );
            let restarted = service
                .start(&worktree, DevStartOptions::default(), &cancellation)
                .await?;
            assert!(
                matches!(restarted, DevStartOutcome::Started { .. }),
                "{restarted:?}"
            );
            Ok::<(), DevServerError>(())
        }
        .await;
        tmux.kill_server(&cancellation).await.unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn port_allocation_searches_past_reserved_prefix_without_stealing() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = port_store(&temp.path().join("state.sqlite"));
        for port in 8100..8112 {
            store
                .set_slug_dev_port(&format!("owner-{port}"), Some(port))
                .unwrap();
        }
        let mut probes = Vec::new();
        let port = claim_available_port(
            8100..8200,
            None,
            &CancellationToken::new(),
            |port| {
                probes.push(port);
                std::future::ready(PortProbe::Free)
            },
            |batch| {
                std::future::ready(
                    store
                        .claim_dev_port("new", &batch, &all_live())
                        .map_err(Into::into),
                )
            },
        )
        .await
        .unwrap();
        assert_eq!(port, 8112);
        assert_eq!(probes.len(), 16, "stop probing after the successful batch");
        for port in 8100..8112 {
            assert_eq!(
                store.read_slug_dev_port(&format!("owner-{port}")).unwrap(),
                Some(port)
            );
        }
    }

    #[tokio::test]
    async fn port_allocation_reports_exhaustion_only_after_entire_range() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = port_store(&temp.path().join("state.sqlite"));
        for port in 8100..8119 {
            store
                .set_slug_dev_port(&format!("owner-{port}"), Some(port))
                .unwrap();
        }
        let mut probes = Vec::new();
        let result = claim_available_port(
            8100..8120,
            None,
            &CancellationToken::new(),
            |port| {
                probes.push(port);
                std::future::ready(if port == 8119 {
                    PortProbe::Listening
                } else {
                    PortProbe::Free
                })
            },
            |batch| {
                std::future::ready(
                    store
                        .claim_dev_port("new", &batch, &all_live())
                        .map_err(Into::into),
                )
            },
        )
        .await;
        assert!(matches!(result, Err(DevServerError::NoPort)));
        assert_eq!(probes, (8100..8120).collect::<Vec<_>>());
        assert_eq!(store.read_slug_dev_port("new").unwrap(), None);
    }

    #[tokio::test]
    async fn port_allocation_retries_after_competing_atomic_claims() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.sqlite");
        let mut store = port_store(&path);
        let mut competing = port_store(&path);
        let mut batches = 0;
        let port = claim_available_port(
            8100..8120,
            Some(8200),
            &CancellationToken::new(),
            |_| std::future::ready(PortProbe::Free),
            |batch| {
                batches += 1;
                if batches == 1 {
                    // Another connection wins after OS probes but before our claim.
                    for &port in &batch {
                        assert_eq!(
                            competing
                                .claim_dev_port(&format!("winner-{port}"), &[port], &all_live())
                                .unwrap(),
                            Some(port)
                        );
                    }
                }
                std::future::ready(
                    store
                        .claim_dev_port("new", &batch, &all_live())
                        .map_err(Into::into),
                )
            },
        )
        .await
        .unwrap();
        assert_eq!(port, 8108);
        assert_eq!(batches, 2);
        for port in 8100..8108 {
            assert_eq!(
                store.read_slug_dev_port(&format!("winner-{port}")).unwrap(),
                Some(port)
            );
        }
    }

    #[tokio::test]
    async fn port_allocation_reuses_own_reservation_and_cancels_without_claiming() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = port_store(&temp.path().join("state.sqlite"));
        store.set_slug_dev_port("own", Some(8111)).unwrap();
        let port = claim_available_port(
            8100..8120,
            Some(8111),
            &CancellationToken::new(),
            |_| std::future::ready(PortProbe::Free),
            |batch| {
                std::future::ready(
                    store
                        .claim_dev_port("own", &batch, &all_live())
                        .map_err(Into::into),
                )
            },
        )
        .await
        .unwrap();
        assert_eq!(port, 8111);
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let result = claim_available_port(
            8100..8120,
            None,
            &cancellation,
            |_| std::future::ready(PortProbe::Free),
            |_| std::future::ready(Err(DevServerError::NoPort)),
        )
        .await;
        assert!(matches!(result, Err(DevServerError::Cancelled)));
    }

    fn health(ok: bool, message: &str) -> DevHealth {
        DevHealth {
            ok,
            message: message.into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ready_wait_retries_an_unhealthy_environment_until_it_passes() {
        let checks = std::cell::Cell::new(0);
        let outcome = poll_ready(
            tokio::time::Instant::now() + Duration::from_secs(60),
            &CancellationToken::new(),
            || async { Ok(ServerPhase::Listening) },
            |_| {
                checks.set(checks.get() + 1);
                let passed = checks.get() >= 3;
                async move {
                    Ok(Some(if passed {
                        health(true, "35 of 35 applied")
                    } else {
                        health(false, "29 of 35 applied")
                    }))
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            ReadyOutcome::Ready {
                health: Some(health(true, "35 of 35 applied"))
            }
        );
        assert_eq!(checks.get(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn ready_wait_notices_a_listening_server_within_a_quarter_second() {
        let started = tokio::time::Instant::now();
        let listening_at = started + Duration::from_millis(1100);
        let outcome = poll_ready(
            started + Duration::from_secs(60),
            &CancellationToken::new(),
            || async move {
                Ok(if tokio::time::Instant::now() >= listening_at {
                    ServerPhase::Listening
                } else {
                    ServerPhase::Starting
                })
            },
            |_| async { Ok(None) },
        )
        .await
        .unwrap();
        assert_eq!(outcome, ReadyOutcome::Ready { health: None });
        assert!(
            started.elapsed() <= Duration::from_millis(1350),
            "noticed after {:?}",
            started.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ready_wait_does_not_hammer_an_unhealthy_health_command() {
        let checks = std::cell::Cell::new(0);
        let outcome = poll_ready(
            tokio::time::Instant::now() + Duration::from_secs(9),
            &CancellationToken::new(),
            || async { Ok(ServerPhase::Listening) },
            |_| {
                checks.set(checks.get() + 1);
                async { Ok(Some(health(false, "replaying"))) }
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome, ReadyOutcome::Unhealthy(health(false, "replaying")));
        // One check at the start and one every two seconds after it.
        assert_eq!(checks.get(), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn ready_wait_reports_the_last_unhealthy_answer_at_the_deadline() {
        let outcome = poll_ready(
            tokio::time::Instant::now() + Duration::from_secs(5),
            &CancellationToken::new(),
            || async { Ok(ServerPhase::Listening) },
            |_| async { Ok(Some(health(false, "stale volume"))) },
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            ReadyOutcome::Unhealthy(health(false, "stale volume"))
        );

        let unconfigured = poll_ready(
            tokio::time::Instant::now() + Duration::from_secs(5),
            &CancellationToken::new(),
            || async { Ok(ServerPhase::Listening) },
            |_| async { Ok(None) },
        )
        .await
        .unwrap();
        assert_eq!(unconfigured, ReadyOutcome::Ready { health: None });

        let booting = poll_ready(
            tokio::time::Instant::now() + Duration::from_secs(5),
            &CancellationToken::new(),
            || async { Ok(ServerPhase::Starting) },
            |_| async { unreachable!("health runs only once the port listens") },
        )
        .await
        .unwrap();
        assert_eq!(booting, ReadyOutcome::Timeout);
    }

    #[tokio::test(start_paused = true)]
    async fn ready_wait_clamps_a_hanging_health_check_to_the_remaining_budget() {
        let started = tokio::time::Instant::now();
        let budgets = std::cell::RefCell::new(Vec::new());
        let outcome = poll_ready(
            started + Duration::from_secs(3),
            &CancellationToken::new(),
            || async { Ok(ServerPhase::Listening) },
            |budget| {
                budgets.borrow_mut().push(budget);
                std::future::pending()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            ReadyOutcome::Unhealthy(health_timed_out(Duration::from_secs(3)))
        );
        // One check consumes the whole budget; the deadline is not overrun
        // by the 60s command timeout.
        assert_eq!(budgets.borrow().as_slice(), [Duration::from_secs(3)]);
        assert_eq!(started.elapsed(), Duration::from_secs(3));

        // With no time left, a check still runs, but only for the floor.
        let started = tokio::time::Instant::now();
        let outcome = poll_ready(
            started,
            &CancellationToken::new(),
            || async { Ok(ServerPhase::Listening) },
            |_| std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            ReadyOutcome::Unhealthy(health_timed_out(HEALTH_CHECK_FLOOR))
        );
        assert_eq!(started.elapsed(), HEALTH_CHECK_FLOOR);
    }

    fn holder(slug: &str) -> DevSlotHolder {
        DevSlotHolder {
            slug: slug.into(),
            state: HolderState::Up,
        }
    }

    fn waiter(slug: &str, priority: i32, since: u64) -> DevWaiter {
        DevWaiter {
            slug: slug.into(),
            pid: 1,
            since,
            priority,
        }
    }

    #[test]
    fn restarting_own_slot_does_not_count_it_twice() {
        let decision = decide_slot("one", &[holder("one")], Some(1), &[], true);
        assert!(decision.ok);
        assert_eq!(decision.free, Some(1));
        assert!(decision.holders.is_empty());
    }

    #[test]
    fn promoted_waiter_reserves_free_slots_from_unqueued_starts() {
        let promoted = vec![waiter("urgent", 1, 1)];
        let regular_start = decide_slot("new", &[], Some(1), &promoted, true);
        assert!(!regular_start.ok);
        assert_eq!(regular_start.yielding_to[0].slug, "urgent");
        let urgent_start = decide_slot("urgent", &[], Some(1), &promoted, true);
        assert!(urgent_start.ok);
    }

    #[test]
    fn promoted_waiters_reserve_distinct_slots_without_yielding_to_each_other() {
        let promoted = vec![waiter("urgent-a", 1, 1), waiter("urgent-b", 1, 2)];
        let first = decide_slot("urgent-a", &[], Some(2), &promoted, true);
        let second = decide_slot("urgent-b", &[], Some(2), &promoted, true);
        assert!(first.ok);
        assert!(second.ok);

        let overbooked = vec![
            waiter("urgent-a", 1, 1),
            waiter("urgent-b", 1, 2),
            waiter("urgent-c", 1, 3),
        ];
        assert!(decide_slot("urgent-a", &[], Some(2), &overbooked, true).ok);
        assert!(decide_slot("urgent-b", &[], Some(2), &overbooked, true).ok);
        assert!(!decide_slot("urgent-c", &[], Some(2), &overbooked, true).ok);
        assert!(!decide_slot("new", &[], Some(2), &overbooked, true).ok);

        let one_free = vec![waiter("urgent-a", 1, 1), waiter("urgent-b", 1, 2)];
        assert!(decide_slot("urgent-a", &[], Some(1), &one_free, true).ok);
        assert!(!decide_slot("urgent-b", &[], Some(1), &one_free, true).ok);
    }

    #[test]
    fn normal_waiters_do_not_block_an_unqueued_start_from_an_open_slot() {
        let decision = decide_slot("new", &[], Some(1), &[waiter("ordinary", 0, 1)], true);
        assert!(decision.ok);
        assert!(decision.yielding_to.is_empty());
    }

    #[test]
    fn extra_args_reach_the_command_as_single_words_never_as_shell() {
        let temp = tempfile::tempdir().unwrap();
        let args = [
            "two words",
            "$(touch pwned)",
            "it's; touch pwned2",
            "{{port}}",
            "",
        ]
        .map(str::to_owned);
        let run = |template: &str| {
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", &dev_command(template, 8123, &args)])
                .current_dir(temp.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let expected = "<two words>\n<$(touch pwned)>\n<it's; touch pwned2>\n<{{port}}>\n<>\n";
        assert_eq!(run("printf '<%s>\\n'"), expected);
        assert_eq!(
            run("printf '<%s>\\n' {{args}} && echo port={{port}}"),
            format!("{expected}port=8123\n")
        );
        assert!(!temp.path().join("pwned").exists());
        assert!(!temp.path().join("pwned2").exists());
        assert_eq!(
            dev_command("serve --port {{port}}", 1, &[]),
            "serve --port 1"
        );
        assert_eq!(dev_command("serve {{args}} --x", 1, &[]), "serve  --x");
        // A multi-line TOML string ends in a newline the words must not follow.
        assert_eq!(dev_command("serve\n", 1, &args[..1]), "serve 'two words'");
    }

    #[test]
    fn described_args_read_as_typed() {
        assert_eq!(describe_args(&[]), "no extra arguments");
        assert_eq!(
            describe_args(&["--postgrest".into(), "a b".into()]),
            "`-- --postgrest 'a b'`"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extra_args_are_kept_until_stop_and_never_silently_replaced() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let root = temp.path().join("worktrees");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["config", "core.fsmonitor", "false"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        let path = root.join("live");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "live",
                path.to_str().unwrap(),
            ],
        );
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let state = StateConfig {
            path: temp.path().join("state.sqlite"),
            identity: RepositoryIdentity::new("port-test", "/isolated/port-test"),
        };
        drop(port_store(&state.path));
        // A supervisor that never listens: the server stays `starting`,
        // which is up for the purpose of not replacing it.
        let supervisor = temp.path().join("supervisor");
        std::fs::write(&supervisor, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&supervisor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let processes = ProcessRunner::default();
        let tmux = TmuxClient::new(
            processes.clone(),
            wt_tmux::TmuxServer::at(temp.path().join("tmux.sock")).with_config_file("/dev/null"),
        );
        let service = DevServerService::new(
            DevServerConfig {
                main_clone: main.clone(),
                dev_dir: temp.path().join("dev"),
                lock_dir: temp.path().join("locks"),
                state,
                settings: Settings {
                    command: "true".into(),
                    port_base: port,
                    port_range: 1,
                    ..Settings::default()
                },
                tmux: tmux.clone(),
                executable: supervisor,
                config_selector: None,
                home: temp.path().to_path_buf(),
            },
            GitRepository::new(
                wt_vcs::RepositoryConfig {
                    main_clone: main.clone(),
                    worktree_root: root.clone(),
                    trunk_branch: "main".into(),
                },
                processes.clone(),
            ),
            processes,
        );
        let worktree = DevWorktree {
            slug: "live".into(),
            path,
            branch: "live".into(),
        };
        let cancellation = CancellationToken::new();
        let with = |args: Option<&[&str]>| DevStartOptions {
            args: args.map(|args| args.iter().map(|arg| (*arg).to_owned()).collect()),
            ..DevStartOptions::default()
        };
        let postgrest = vec!["--postgrest".to_owned(), "two words".to_owned()];
        let result = async {
            let status = || service.status(&worktree.slug, &worktree.path, &cancellation);
            let started = service
                .start(
                    &worktree,
                    with(Some(&["--postgrest", "two words"])),
                    &cancellation,
                )
                .await?;
            assert!(matches!(started, DevStartOutcome::Started { .. }));
            assert_eq!(status().await?.args, postgrest);
            let json = serde_json::to_value(status().await?).unwrap();
            assert_eq!(
                json["args"],
                serde_json::json!(["--postgrest", "two words"])
            );

            // Other args, or none asked for explicitly, leave it running.
            for other in [Some(&["--other"][..]), Some(&[][..])] {
                match service.start(&worktree, with(other), &cancellation).await {
                    Err(DevServerError::ArgsDiffer {
                        running, requested, ..
                    }) => {
                        assert_eq!(running, postgrest);
                        assert_eq!(requested, other.unwrap());
                    }
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(status().await?.args, postgrest);
            // The same args, or none given, join the launch as before.
            for same in [None, Some(&["--postgrest", "two words"][..])] {
                assert!(matches!(
                    service.start(&worktree, with(same), &cancellation).await?,
                    DevStartOutcome::Adopted { .. }
                ));
            }

            service.reset(&worktree, None, &cancellation).await?;
            assert_eq!(status().await?.args, postgrest);
            service
                .reset(&worktree, Some(vec!["--other".into()]), &cancellation)
                .await?;
            assert_eq!(status().await?.args, ["--other"]);

            service.stop(&worktree, &cancellation).await?;
            assert!(status().await?.args.is_empty());
            let json = serde_json::to_value(status().await?).unwrap();
            assert!(json.get("args").is_none());
            service.start(&worktree, with(None), &cancellation).await?;
            assert!(status().await?.args.is_empty());
            Ok::<(), DevServerError>(())
        }
        .await;
        tmux.kill_server(&cancellation).await.unwrap();
        result.unwrap();
    }
}
