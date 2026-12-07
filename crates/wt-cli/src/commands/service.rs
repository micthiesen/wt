//! `wt service`: the engine (sources, controller, automations, maintenance)
//! in a process of its own, serving boards over the terminal socket
//! (`wt_host::terminal_server`). With `[service] enabled` (or
//! `WT_SERVICE=on`) a board connects to it, starting it when nothing runs.
//! See docs/architecture.md ("Terminal service").

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use wt_app_core::service_lifecycle::{self, Idle, Skew, SkewInput, Target};
use wt_app_core::terminal_protocol::{
    Control, GoodbyeReason, ServerFrame, ServiceManager, ServiceStatus, config_fingerprint,
};
use wt_config::{Config, LoadOptions};
use wt_host::terminal_client::{self, ConnectError, Link};
use wt_platform::lock::FileLock;
use wt_runtime::TaskScope;

#[derive(clap::Args, Debug)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: ServiceCommand,
}

#[derive(clap::Subcommand, Debug)]
pub enum ServiceCommand {
    /// Whether this repository's wt service runs, and how.
    Status {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start the service in the background unless it runs; return once it
    /// answers.
    Start,
    /// Stop the service once the work it accepted has finished. Boards stay
    /// disconnected until it is started again.
    Stop,
    /// Restart the service; attached boards reconnect to the new one.
    Restart,
    /// Print the end of the service's own output (service.log).
    Logs {
        /// How many lines.
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
    },
    /// Run this repository's wt service in the foreground until it is
    /// stopped (SIGTERM, Ctrl+C or `wt service stop`).
    Run,
}

/// Where one repository's service keeps its lock, socket, state and log.
pub(crate) struct ServicePaths {
    pub dir: PathBuf,
    pub socket: PathBuf,
    pub state: PathBuf,
    pub log: PathBuf,
}

/// A Unix socket path must fit `sockaddr_un` (104 bytes on macOS, 108 on
/// Linux, terminator included).
const SOCKET_PATH_MAX: usize = 100;
/// How long a starting board waits for the service to answer. A cold start
/// opens (and may migrate) the database and composes the engine before it
/// serves, well under a second on a fixture; the rest of the bound is for a
/// loaded machine. Past it, a lock holder that never answers is named
/// instead of waited on.
const START_WAIT: Duration = Duration::from_secs(10);
fn start_wait() -> Duration {
    env_duration("WT_SERVICE_START_WAIT_MS", START_WAIT)
}
/// How long a stop or restart waits for the service to drain its accepted
/// work and release its lock.
const STOP_WAIT: Duration = Duration::from_secs(60);
/// service.log keeps the spawned process's stdio, which is a few lines per
/// start (tracing goes to the app log). Past this it is rotated once, at
/// the next spawn, to service.log.1.
const LOG_LIMIT: u64 = 1024 * 1024;
const LOCK_KEY: &str = "service";

impl ServicePaths {
    pub fn new(home: &Path, repo_id: &str) -> Self {
        let dir = home
            .join(".local/state/wt/service")
            .join(short_digest(repo_id.as_bytes()));
        let socket = dir.join("terminal.sock");
        // A long home (a test fixture's, a deep temporary directory) would
        // put the socket past the limit; a short per-user directory keyed
        // by the state directory names the same service from every process.
        let socket = if socket.as_os_str().len() > SOCKET_PATH_MAX {
            use std::os::unix::ffi::OsStrExt;
            short_socket_dir().join(format!("{}.sock", short_digest(dir.as_os_str().as_bytes())))
        } else {
            socket
        };
        Self {
            state: dir.join("state.json"),
            log: dir.join("service.log"),
            socket,
            dir,
        }
    }

    pub fn of(options: &LoadOptions, config: &Config) -> Self {
        Self::new(&options.home, &config.repo_id)
    }
}

fn short_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))[..16].to_owned()
}

fn short_socket_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    PathBuf::from("/tmp").join(format!("wt-{uid}"))
}

/// Create `dir` if needed and make sure only this user can reach what is
/// in it: a directory (not a link to one) this user owns, mode 0700.
fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let metadata = std::fs::symlink_metadata(dir)?;
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_dir() || metadata.uid() != uid {
        bail!(
            "{} is not a directory this user owns; refusing to serve from it",
            dir.display()
        );
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// What a running service says about itself, for whoever finds its state
/// directory: `wt service status` when the socket does not answer, and
/// `wt service stop` proving a PID before it signals one.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ServiceState {
    pub pid: u32,
    pub build: String,
    pub version: String,
    pub started_at_ms: u64,
    pub config: String,
    #[serde(default = "default_true")]
    pub keep_running: bool,
    #[serde(default = "default_manager")]
    pub manager: ServiceManager,
}

fn default_true() -> bool {
    true
}

fn default_manager() -> ServiceManager {
    ServiceManager::None
}

fn write_state(path: &Path, state: &ServiceState) -> Result<()> {
    let dir = path.parent().context("service state has no directory")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut file, state)?;
    file.persist(path)?;
    Ok(())
}

pub(crate) fn read_state(path: &Path) -> Option<ServiceState> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Whether some process holds the service's lock now. Taking it to find out
/// holds it for an instant; a service starting meanwhile retries.
pub(crate) async fn lock_held(paths: &ServicePaths) -> bool {
    if !paths.dir.is_dir() {
        return false;
    }
    matches!(
        FileLock::try_acquire(&paths.dir, LOCK_KEY, "probe the wt service").await,
        Ok(None)
    )
}

fn now_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

/// A duration from a hidden variable that tests use to shorten a wait.
fn env_duration(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(default, Duration::from_millis)
}

/// The socket this process bound, removed on the way out only while the
/// path still names it: a newer service may have bound the same path.
struct BoundSocket {
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        if identity(&self.path) == Some(self.identity) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

/// `wt service run`: lock, bind, compose the engine, serve until a stop,
/// drain the engine while boards still hear the replies of what it
/// accepted, then say goodbye to each.
pub(crate) async fn run(
    options: LoadOptions,
    config: Arc<Config>,
    scope: &TaskScope,
    token: CancellationToken,
    scope_drained: &mut bool,
) -> Result<i32> {
    let paths = ServicePaths::of(&options, &config);
    private_dir(&paths.dir)?;
    if let Some(parent) = paths.socket.parent()
        && parent != paths.dir
    {
        private_dir(parent)?;
    }
    // Held for the life of the process: whoever holds it owns the socket. A
    // board probing the lock holds it for an instant, so a few tries tell
    // that apart from another service.
    let mut lock = None;
    for _ in 0..10 {
        lock = FileLock::try_acquire(&paths.dir, LOCK_KEY, "the wt service").await?;
        if lock.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let Some(_lock) = lock else {
        // Two boards that start the service at once each spawn one; the
        // one that lost the lock leaves quietly and both use the winner.
        let pid = read_state(&paths.state)
            .map_or_else(|| "unknown".into(), |state| state.pid.to_string());
        eprintln!(
            "wt service: one is already running for this repository (pid {pid}); this one exits"
        );
        return Ok(0);
    };
    let started_at_ms = now_ms();
    let fingerprint = config_fingerprint(&config);
    let keep_running = config.service.keep_running;
    let state = ServiceState {
        pid: std::process::id(),
        build: wt_app_core::build_info::build_id().to_owned(),
        version: wt_app_core::build_info::version().to_owned(),
        started_at_ms,
        config: fingerprint.clone(),
        keep_running,
        manager: ServiceManager::None,
    };
    // Written before anything slow, so a service that hangs while it
    // starts can still be named by its PID.
    if let Err(error) = write_state(&paths.state, &state) {
        tracing::warn!(%error, "wt service state file not written");
    }
    let (listener, _bound) = bind(&paths.socket).await?;
    let context = crate::open_context(&options, config, token.clone()).await?;
    let engine = crate::start_engine(scope, &context, &options);
    let frames = wt_host::terminal_server::board_frames(scope, engine.board.clone());
    let server = wt_host::terminal_server::TerminalServer::new(
        engine.controller.hub().clone(),
        engine.board.clone(),
        frames,
        wt_host::terminal_server::ServiceIdentity {
            config: fingerprint,
            started_at_ms,
            keep_running,
            manager: ServiceManager::None,
        },
    );
    tracing::info!(socket = %paths.socket.display(), keep_running, "wt service serving boards");
    eprintln!("wt service: serving {}", paths.socket.display());
    let goodbye = CancellationToken::new();
    let served = tokio::spawn(server.clone().serve(listener, goodbye.clone()));
    let reason = tokio::select! {
        () = token.cancelled() => {
            tracing::info!("wt service stopping on a signal");
            GoodbyeReason::Shutdown
        }
        reason = server.stop_requested() => reason,
        why = lifetime(&server, keep_running, &paths, _bound.identity) => {
            tracing::warn!(reason = why, event_channel = "attention", "the wt service is stopping: {why}");
            eprintln!("wt service: stopping: {why}");
            GoodbyeReason::Shutdown
        }
    };
    server.begin_stop(reason);
    let drained = crate::drain_engine(
        engine.controller,
        scope,
        context.database.clone(),
        scope_drained,
    )
    .await;
    goodbye.cancel();
    let served = served.await.context("terminal server task")?;
    if read_state(&paths.state).is_some_and(|state| state.pid == std::process::id()) {
        let _ = std::fs::remove_file(&paths.state);
    }
    eprintln!("wt service: stopped ({})", reason.describe());
    drained.into_result()?;
    served?;
    Ok(0)
}

async fn bind(socket: &Path) -> Result<(tokio::net::UnixListener, BoundSocket)> {
    let (listener, guard) = super::controller_bridge::bind_private_socket(socket).await?;
    // This process's own guard removes the socket, and only while it is
    // still this one.
    std::mem::forget(guard);
    let identity = identity(socket).context("the bound socket is gone")?;
    Ok((
        listener,
        BoundSocket {
            path: socket.to_owned(),
            identity,
        },
    ))
}

/// Resolves with why the service should leave on its own: idle with no
/// board when it need not keep running, or its files are no longer its own.
async fn lifetime(
    server: &wt_host::terminal_server::TerminalServer,
    keep_running: bool,
    paths: &ServicePaths,
    bound: (u64, u64),
) -> &'static str {
    let linger = env_duration("WT_SERVICE_LINGER_MS", service_lifecycle::LINGER);
    let every = env_duration(
        "WT_SERVICE_SELF_CHECK_MS",
        service_lifecycle::SELF_CHECK_EVERY,
    );
    let began = Instant::now();
    let mut idle = Idle::default();
    let mut tick = tokio::time::interval(Duration::from_millis(500).min(every));
    let mut last_check = Instant::now();
    loop {
        tick.tick().await;
        let boards = *server.boards().borrow();
        if idle.observe(
            keep_running,
            boards,
            server.in_flight(),
            began.elapsed(),
            linger,
        ) {
            return "no board has been attached for its linger and nothing is in flight";
        }
        if last_check.elapsed() >= every {
            last_check = Instant::now();
            let footing = service_lifecycle::Footing {
                socket: identity(&paths.socket),
                state_dir: paths.dir.is_dir(),
            };
            if let Some(why) = service_lifecycle::lost_footing(footing, bound) {
                return why;
            }
        }
    }
}

/// The build `wt` starts now: the install's current build when this
/// executable belongs to an install, else this build.
pub(crate) fn target() -> Target {
    let Some(exe) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok())
    else {
        return Target::Development;
    };
    installed_target(&exe).unwrap_or(Target::Development)
}

fn installed_target(exe: &Path) -> Option<Target> {
    // <root>/versions/<version>/bin/wt
    let versions = exe.parent()?.parent()?.parent()?;
    if versions.file_name()? != "versions" {
        return None;
    }
    let paths = wt_update::InstallPaths::new(versions.parent()?).ok()?;
    let current = wt_update::StateStore::new(paths).load().ok()?.current?;
    Some(Target::Installed(current.build_id().to_owned()))
}

/// What a board with the service enabled does.
pub(crate) enum BoardStart {
    Connected(terminal_client::Connected),
    /// Run the engine in this process; the reason was already said.
    InProcess,
    /// Exit with this code; the reason was already said.
    Exit(i32),
}

/// Spawns `wt service run` from this executable, detached, with the
/// configuration this process resolved.
#[derive(Clone)]
pub(crate) struct Spawner {
    options: LoadOptions,
    main_clone: PathBuf,
    repository_config: Option<PathBuf>,
    paths: Arc<ServicePaths>,
}

impl Spawner {
    pub fn new(options: &LoadOptions, config: &Config) -> Self {
        Self {
            options: options.clone(),
            main_clone: config.paths.main_clone.clone(),
            repository_config: config.repository_config.clone(),
            paths: Arc::new(ServicePaths::of(options, config)),
        }
    }

    pub fn spawn(&self) -> Result<tokio::process::Child> {
        use std::os::unix::process::CommandExt as _;
        private_dir(&self.paths.dir)?;
        rotate(&self.paths.log);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.paths.log)
            .with_context(|| format!("open {}", self.paths.log.display()))?;
        let executable = std::env::current_exe().context("locate this wt executable")?;
        let mut environment: BTreeMap<String, String> = self.options.env.clone();
        environment.extend(wt_app_core::harness::pinned_environment(
            &self.options.home,
            &self.options.cwd,
            self.repository_config.as_deref(),
            Some(&executable),
            &self.options.env,
        ));
        let mut command = std::process::Command::new(&executable);
        command
            .args(["service", "run"])
            .current_dir(&self.main_clone)
            .env_clear()
            .envs(&environment)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // SAFETY: setsid is async-signal-safe and touches only the child.
        // Its own session keeps the board's terminal hangup and job control
        // away from it: the service outlives the board.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = tokio::process::Command::from(command)
            .spawn()
            .with_context(|| format!("start {} service run", executable.display()))?;
        tracing::info!(pid = child.id(), "started the wt service");
        Ok(child)
    }
}

fn rotate(log: &Path) {
    if std::fs::metadata(log).is_ok_and(|metadata| metadata.len() > LOG_LIMIT) {
        let _ = std::fs::rename(log, log.with_extension("log.1"));
    }
}

/// Starts the service for a board that lost it.
struct Starter(Spawner);

impl terminal_client::ServiceStarter for Starter {
    fn start(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if lock_held(&self.0.paths).await {
                return;
            }
            if let Err(error) = self.0.spawn() {
                tracing::warn!(%error, event_channel = "attention", "could not start the wt service again");
            }
        })
    }
}

/// A board's start with the service enabled: connect, starting the service
/// when nothing holds its lock, and settle any skew. See the design in
/// docs/architecture.md ("Terminal service").
pub(crate) async fn start_board(
    options: &LoadOptions,
    config: &Config,
    scope: &TaskScope,
) -> Result<BoardStart> {
    let paths = ServicePaths::of(options, config);
    let spawner = Spawner::new(options, config);
    let build = wt_app_core::build_info::build_id().to_owned();
    let fingerprint = config_fingerprint(config);
    let target = target();
    let lifecycle = || terminal_client::Lifecycle {
        socket: paths.socket.clone(),
        build: build.clone(),
        config: fingerprint.clone(),
        target: target.clone(),
        starter: Arc::new(Starter(spawner.clone())),
    };
    let began = Instant::now();
    let mut deadline = Instant::now() + start_wait();
    let mut spawned: Option<tokio::process::Child> = None;
    let mut spawns = 0;
    let mut restarted = false;
    loop {
        let attempt = Link::open(
            &paths.socket,
            terminal_client::hello(&build, &fingerprint, true),
        )
        .await;
        let service = match &attempt {
            Ok(link) => Some(link.service().clone()),
            Err(ConnectError::Refused(_, service)) => service.clone(),
            Err(_) => None,
        };
        if let Some(service) = service {
            let skew = service_lifecycle::decide(SkewInput {
                board_build: &build,
                service_build: &service.build,
                target: &target,
                starting: true,
                board_config: &fingerprint,
                service_config: &service.config,
                manager: service.manager,
            });
            match (skew, attempt) {
                (Skew::Connect, Ok(link)) => {
                    tracing::info!(
                        service_pid = service.pid,
                        ms = began.elapsed().as_millis() as u64,
                        "board connected to the wt service"
                    );
                    return Ok(BoardStart::Connected(terminal_client::attach(
                        scope,
                        link,
                        Some(lifecycle()),
                    )));
                }
                (Skew::Restart(reason), attempt) if !restarted => {
                    drop(attempt);
                    restarted = true;
                    eprintln!("wt: restarting the wt service ({})", reason.describe());
                    restart(&paths, reason.describe()).await?;
                    deadline = Instant::now() + start_wait();
                    continue;
                }
                // A service this board just started on its own build still
                // differs: the fingerprint is not stable for this setup.
                // Restarting again would loop.
                (Skew::Restart(service_lifecycle::RestartReason::Configuration), Ok(link)) => {
                    tracing::warn!(
                        service_pid = service.pid,
                        "the wt service this board started reports another configuration; using it"
                    );
                    return Ok(BoardStart::Connected(terminal_client::attach(
                        scope,
                        link,
                        Some(lifecycle()),
                    )));
                }
                (Skew::RefuseManaged { service_build }, _) => bail!(
                    "the wt service runs build {service_build} under its service manager; this development build will not replace it. Run it in-process with WT_SERVICE=off"
                ),
                (Skew::Reexec { target_build }, _) => {
                    eprintln!(
                        "wt: wt was updated (installed build {target_build}); this wt is build {build}. Start wt again to use the installed build."
                    );
                    return Ok(BoardStart::Exit(75));
                }
                (skew, _) => bail!("the wt service could not be used: {skew:?}"),
            }
        }
        // Nothing answered: start it unless something holds its lock.
        if !lock_held(&paths).await {
            let exited = match spawned.as_mut().map(tokio::process::Child::try_wait) {
                Some(Ok(Some(status))) => Some(status),
                _ => None,
            };
            match exited {
                // It lost the lock to another board's service, which has
                // since gone too: start one again, a few times at most.
                Some(status) if status.success() && spawns < 3 => spawned = None,
                Some(status) => {
                    return Ok(in_process(&format!(
                        "the wt service exited as it started ({status}; see {})",
                        paths.log.display()
                    )));
                }
                None => {}
            }
            if spawned.is_none() {
                spawns += 1;
                match spawner.spawn() {
                    Ok(child) => spawned = Some(child),
                    Err(error) => {
                        return Ok(in_process(&format!(
                            "could not start the wt service: {error:#}"
                        )));
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            if lock_held(&paths).await {
                let pid = read_state(&paths.state)
                    .map_or_else(|| "unknown".into(), |state| state.pid.to_string());
                bail!(
                    "the wt service (pid {pid}) holds its lock but does not answer; run `wt service restart`"
                );
            }
            return Ok(in_process(&format!(
                "the wt service did not start within {}s (see {})",
                start_wait().as_secs(),
                paths.log.display()
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn in_process(why: &str) -> BoardStart {
    eprintln!("wt: {why}; running the board in-process instead");
    tracing::warn!(
        reason = why,
        event_channel = "attention",
        "the board runs in-process: {why}"
    );
    BoardStart::InProcess
}

/// Ask the running service to restart and wait for it to release its lock.
async fn restart(paths: &ServicePaths, reason: &str) -> Result<()> {
    stop_with(
        paths,
        Control::Restart {
            reason: reason.to_owned(),
        },
    )
    .await
}

/// Ask the service to leave and wait until its lock is free. One that holds
/// the lock but does not answer is signalled, once its PID is proven.
async fn stop_with(paths: &ServicePaths, control: Control) -> Result<()> {
    let asked = terminal_client::control(&paths.socket, control).await;
    if let Err(error) = &asked {
        if !lock_held(paths).await {
            return Ok(());
        }
        tracing::info!(%error, "the wt service did not take a stop request; signalling it");
        signal_holder(paths, libc::SIGTERM)?;
    }
    let deadline = Instant::now() + STOP_WAIT;
    while lock_held(paths).await {
        if Instant::now() >= deadline {
            bail!(
                "the wt service still holds its lock after {}s; see {}",
                STOP_WAIT.as_secs(),
                paths.log.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Signal the process recorded as the service, only while it provably is:
/// the lock is held and the process began no later than it recorded.
fn signal_holder(paths: &ServicePaths, signal: libc::c_int) -> Result<()> {
    let state = read_state(&paths.state)
        .context("the wt service does not answer and recorded no PID to stop")?;
    if !wt_ops::events::process_is_recorded(state.pid, state.started_at_ms) {
        bail!(
            "the wt service lock is held, but pid {} is not the process that recorded it; not signalling it",
            state.pid
        );
    }
    // SAFETY: kill has no memory-safety preconditions.
    if unsafe { libc::kill(state.pid as libc::pid_t, signal) } != 0 {
        bail!(
            "could not signal the wt service (pid {}): {}",
            state.pid,
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

/// Status as `wt service status` reports it.
#[derive(Serialize)]
struct StatusView {
    running: bool,
    /// "socket": the service answered; "state file": it did not, and this
    /// comes from its state file and a lock probe.
    source: Option<&'static str>,
    answering: bool,
    pid: Option<u32>,
    version: Option<String>,
    build: Option<String>,
    uptime_seconds: Option<u64>,
    keep_running: Option<bool>,
    manager: Option<ServiceManager>,
    boards: Option<usize>,
    in_flight: Option<usize>,
    stopping: Option<GoodbyeReason>,
    config_matches: Option<bool>,
    enabled: bool,
    socket: PathBuf,
    log: PathBuf,
}

async fn status_view(options: &LoadOptions, config: &Config) -> StatusView {
    let paths = ServicePaths::of(options, config);
    let fingerprint = config_fingerprint(config);
    let mut view = StatusView {
        running: false,
        source: None,
        answering: false,
        pid: None,
        version: None,
        build: None,
        uptime_seconds: None,
        keep_running: None,
        manager: None,
        boards: None,
        in_flight: None,
        stopping: None,
        config_matches: None,
        enabled: config.service.enabled,
        socket: paths.socket.clone(),
        log: paths.log.clone(),
    };
    if let Ok(ServerFrame::Status(status)) =
        terminal_client::control(&paths.socket, Control::Status).await
    {
        let ServiceStatus {
            hello,
            version,
            boards,
            in_flight,
            stopping,
        } = status;
        view.running = true;
        view.answering = true;
        view.source = Some("socket");
        view.pid = Some(hello.pid);
        view.version = Some(version);
        view.build = Some(hello.build);
        view.uptime_seconds = Some(now_ms().saturating_sub(hello.started_at_ms) / 1000);
        view.keep_running = Some(hello.keep_running);
        view.manager = Some(hello.manager);
        view.boards = Some(boards);
        view.in_flight = Some(in_flight);
        view.stopping = stopping;
        view.config_matches = Some(hello.config == fingerprint);
        return view;
    }
    if lock_held(&paths).await {
        view.running = true;
        view.source = Some("state file");
        if let Some(state) = read_state(&paths.state) {
            view.pid = Some(state.pid);
            view.version = Some(state.version);
            view.build = Some(state.build);
            view.uptime_seconds = Some(now_ms().saturating_sub(state.started_at_ms) / 1000);
            view.keep_running = Some(state.keep_running);
            view.manager = Some(state.manager);
            view.config_matches = Some(state.config == fingerprint);
        }
    }
    view
}

fn manager_name(manager: ServiceManager) -> &'static str {
    match manager {
        ServiceManager::None => "none",
        ServiceManager::Launchd => "launchd",
        ServiceManager::Systemd => "systemd",
    }
}

fn duration_text(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{}d {}h", seconds / 86_400, seconds % 86_400 / 3600),
    }
}

/// One line for `wt doctor`.
pub(crate) async fn doctor_line(options: &LoadOptions, config: &Config) -> String {
    let view = status_view(options, config).await;
    let mode = if config.service.enabled {
        "boards use it"
    } else {
        "boards run in-process"
    };
    if !view.running {
        return format!("info service: not running ({mode})");
    }
    let pid = view
        .pid
        .map_or_else(|| "unknown".into(), |pid| pid.to_string());
    if !view.answering {
        return format!(
            "warning service: pid {pid} holds the service lock but does not answer; run `wt service restart`"
        );
    }
    let build = view.build.as_deref().unwrap_or("unknown");
    let build_note = if build == wt_app_core::build_info::build_id() {
        "this build".to_owned()
    } else {
        format!("build {build}, not this one")
    };
    let config_note = if view.config_matches == Some(true) {
        ""
    } else {
        ", loaded another configuration (restart wt to pick it up)"
    };
    format!(
        "{} service: running, pid {pid}, {build_note}, manager {}, keep_running {}, {} board(s){config_note}; {mode}{}",
        if config_note.is_empty() && build == wt_app_core::build_info::build_id() {
            "ok"
        } else {
            "warning"
        },
        manager_name(view.manager.unwrap_or(ServiceManager::None)),
        view.keep_running.unwrap_or(true),
        view.boards.unwrap_or(0),
        if config.service.enabled {
            ""
        } else {
            " (stop it with `wt service stop`)"
        },
    )
}

/// `wt service <command>` other than `run`. Needs the configuration, not
/// the database.
pub(crate) async fn command(
    options: &LoadOptions,
    config: &Config,
    command: &ServiceCommand,
) -> Result<i32> {
    let paths = ServicePaths::of(options, config);
    match command {
        ServiceCommand::Run => unreachable!("run composes the engine"),
        ServiceCommand::Status { json } => {
            let view = status_view(options, config).await;
            if *json {
                println!("{}", serde_json::to_string_pretty(&view)?);
                return Ok(0);
            }
            print_status(&view);
            Ok(0)
        }
        ServiceCommand::Start => {
            if let Ok(ServerFrame::Status(status)) =
                terminal_client::control(&paths.socket, Control::Status).await
            {
                println!(
                    "wt service already running: pid {}, wt {} ({})",
                    status.hello.pid, status.version, status.hello.build
                );
                return Ok(0);
            }
            start_and_wait(options, config, &paths).await
        }
        ServiceCommand::Stop => {
            if !lock_held(&paths).await {
                println!("wt service is not running");
                return Ok(0);
            }
            stop_with(&paths, Control::Shutdown).await?;
            println!("wt service stopped");
            Ok(0)
        }
        ServiceCommand::Restart => {
            if lock_held(&paths).await {
                restart(&paths, "wt service restart").await?;
            }
            start_and_wait(options, config, &paths).await
        }
        ServiceCommand::Logs { lines } => {
            let text = std::fs::read_to_string(&paths.log).unwrap_or_default();
            let all: Vec<&str> = text.lines().collect();
            for line in &all[all.len().saturating_sub(*lines)..] {
                println!("{line}");
            }
            eprintln!(
                "({}; the engine's own log is in {})",
                paths.log.display(),
                config.paths.app_log_dir.display()
            );
            Ok(0)
        }
    }
}

/// Spawn the service and wait until it answers.
async fn start_and_wait(
    options: &LoadOptions,
    config: &Config,
    paths: &ServicePaths,
) -> Result<i32> {
    let mut child = Spawner::new(options, config).spawn()?;
    let deadline = Instant::now() + start_wait();
    loop {
        if let Ok(ServerFrame::Status(status)) =
            terminal_client::control(&paths.socket, Control::Status).await
        {
            println!(
                "wt service started: pid {}, wt {} ({})",
                status.hello.pid, status.version, status.hello.build
            );
            return Ok(0);
        }
        if let Ok(Some(status)) = child.try_wait()
            && !lock_held(paths).await
        {
            bail!(
                "the wt service exited as it started ({status}); see {}",
                paths.log.display()
            );
        }
        if Instant::now() >= deadline {
            bail!(
                "the wt service did not answer within {}s; see {}",
                start_wait().as_secs(),
                paths.log.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn print_status(view: &StatusView) {
    if !view.running {
        println!("wt service: not running");
    } else if view.answering {
        println!("wt service: running (answered on its socket)");
    } else {
        println!(
            "wt service: holds its lock but does not answer (from its state file); run `wt service restart`"
        );
    }
    if let Some(pid) = view.pid {
        println!("  pid           {pid}");
    }
    if let (Some(version), Some(build)) = (&view.version, &view.build) {
        let this = if build == wt_app_core::build_info::build_id() {
            " (this build)"
        } else {
            " (not this build)"
        };
        println!("  version       wt {version}, build {build}{this}");
    }
    if let Some(uptime) = view.uptime_seconds {
        println!("  uptime        {}", duration_text(uptime));
    }
    if let Some(keep) = view.keep_running {
        println!("  keep_running  {keep}");
    }
    if let Some(manager) = view.manager {
        println!("  manager       {}", manager_name(manager));
    }
    if let Some(boards) = view.boards {
        println!("  boards        {boards}");
    }
    if let Some(in_flight) = view.in_flight {
        println!("  in flight     {in_flight}");
    }
    if let Some(stopping) = view.stopping {
        println!("  stopping      {}", stopping.describe());
    }
    if let Some(matches) = view.config_matches {
        println!(
            "  config        {}",
            if matches {
                "same as this invocation's"
            } else {
                "differs from this invocation's (restart wt to pick it up)"
            }
        );
    }
    println!(
        "  boards use it {}",
        if view.enabled {
            "yes ([service] enabled)"
        } else {
            "no (in-process boards; [service] enabled = false)"
        }
    );
    println!("  socket        {}", view.socket.display());
    println!("  log           {}", view.log.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_per_repository_and_the_socket_fits_its_address() {
        let home = Path::new("/home/a");
        let one = ServicePaths::new(home, "repo");
        assert_eq!(one.socket, ServicePaths::new(home, "repo").socket);
        assert_ne!(one.dir, ServicePaths::new(home, "other").dir);
        assert!(one.socket.starts_with(&one.dir));
        assert!(one.log.starts_with(&one.dir));
        let deep = Path::new("/var/folders/zh/23fnjgyj09l877hf5vh3bfh40000gn/T/.tmpAbCdEf/home");
        let far = ServicePaths::new(deep, "repo");
        assert!(
            far.socket.as_os_str().len() <= SOCKET_PATH_MAX,
            "{:?}",
            far.socket
        );
        assert!(!far.socket.starts_with(&far.dir));
        assert_ne!(far.socket, ServicePaths::new(deep, "other").socket);
    }

    /// An executable inside an install's versions directory targets the
    /// install's current build; anything else is a development binary.
    #[test]
    fn the_target_is_the_installed_build_for_an_installed_executable() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let paths = wt_update::InstallPaths::new(&root_path).unwrap();
        let current =
            wt_update::VersionId::new("v0.2.0", "newbuild", "aarch64-apple-darwin").unwrap();
        let mut state = wt_update::InstallState::new(wt_update::Channel::Stable);
        state.current = Some(current);
        std::fs::create_dir_all(root_path.join("versions")).unwrap();
        wt_update::StateStore::new(paths).save(&state).unwrap();
        assert_eq!(
            installed_target(&root_path.join("versions/old/bin/wt")),
            Some(Target::Installed("newbuild".into()))
        );
        assert_eq!(installed_target(&root_path.join("target/debug/wt")), None);
    }

    /// A state file from a build that wrote fewer fields still reads.
    #[test]
    fn an_older_state_file_reads() {
        let state: ServiceState = serde_json::from_str(
            r#"{"pid":7,"build":"b","version":"v","started_at_ms":1,"config":"c"}"#,
        )
        .unwrap();
        assert!(state.keep_running);
        assert_eq!(state.manager, ServiceManager::None);
    }
}
