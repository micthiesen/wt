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
    Control, ControlReply, ControlStatus, GoodbyeReason, ServiceHello, ServiceManager,
    config_fingerprint,
};
use wt_config::{Config, LoadOptions};
use wt_host::terminal_client::{self, ConnectError, Link};
use wt_platform::lock::FileLock;
use wt_runtime::TaskScope;

use super::service_unit::{Ownership, Processes, Unit};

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
    /// answers. With a login unit installed (`wt service install`) its
    /// service manager starts it.
    Start,
    /// Stop the service once the work it accepted has finished. Boards stay
    /// disconnected until it is started again. A service its manager runs
    /// stays stopped until the next login or `wt service start`.
    Stop,
    /// Stop the service, then start it from this shell, so it takes this
    /// shell's environment; attached boards reconnect to the new one. With
    /// a login unit installed its manager restarts it, and it reads the
    /// login shell's environment again.
    Restart,
    /// Start this repository's service at login and restart it after a
    /// crash: a launchd agent (macOS) or systemd user unit (Linux) running
    /// the stable launcher. Stops a service a board started, so one runs.
    Install {
        /// Unload and reload the unit even when it is already current.
        #[arg(long)]
        force: bool,
    },
    /// Remove the login unit and stop the service it runs.
    Uninstall,
    /// Print the end of the service's own output (service.log).
    Logs {
        /// How many lines.
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
    },
    /// Run this repository's wt service in the foreground until it is
    /// stopped (SIGTERM, Ctrl+C or `wt service stop`).
    Run {
        /// The service manager that started this process (a login unit
        /// passes it): the service reads the login shell's environment
        /// first, and keeps running while idle.
        #[arg(long, value_enum)]
        manager: Option<ManagerArg>,
    },
    /// Move every wt service of this user that runs from this install onto
    /// its installed build, restarting each in place, and retire the
    /// legacy GitHub events launch agent. A freshly installed build runs
    /// this after `wt update`.
    #[command(hide = true)]
    Reconcile,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagerArg {
    Launchd,
    Systemd,
}

impl From<ManagerArg> for ServiceManager {
    fn from(manager: ManagerArg) -> Self {
        match manager {
            ManagerArg::Launchd => Self::Launchd,
            ManagerArg::Systemd => Self::Systemd,
        }
    }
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
/// How long a board waits for the service before it says it is starting
/// it: a warm connect and a fast cold start take less and print nothing.
const STARTING_NOTICE_AFTER: Duration = Duration::from_millis(300);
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
/// How long a restart in place may leave the lock free before the waiter
/// concludes no successor is coming. The successor execs the stable
/// launcher, which may first probe a freshly installed build for up to its
/// probe timeout; a few seconds more cover the successor's own start.
const SUCCESSOR_GRACE: Duration = Duration::from_secs(wt_launcher::PROBE_TIMEOUT.as_secs() + 5);

impl ServicePaths {
    pub fn new(home: &Path, repo_id: &str) -> Self {
        Self::from_dir(services_root(home).join(short_digest(repo_id.as_bytes())))
    }

    /// The paths of the service whose state directory is `dir`.
    pub fn from_dir(dir: PathBuf) -> Self {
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

/// Where every repository's service directory lives.
fn services_root(home: &Path) -> PathBuf {
    home.join(".local/state/wt/service")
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
    /// [`ControlStatus::environment`].
    #[serde(default)]
    pub environment: Option<String>,
    /// Written by a board that runs the engine in-process because the
    /// service could not start: it holds the lock so no service starts
    /// beside it, and it is no service to signal.
    #[serde(default)]
    pub in_process_board: bool,
    #[serde(default)]
    pub phase: Phase,
    /// When it entered `phase`, in wall-clock milliseconds.
    #[serde(default)]
    pub phase_at_ms: u64,
}

/// Where a service is in its life. A lock holder that does not answer is
/// waited for while it says it is starting or restarting in place, and
/// called hung only when it says it serves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    /// It holds the lock and has not begun to answer: binding, opening the
    /// database, composing the engine.
    Starting,
    #[default]
    Serving,
    /// It has drained and execs its successor, which keeps the lock (see
    /// [`LOCK_FD_ENV`]).
    Restarting,
}

/// How long a service may say it is starting or restarting before a waiter
/// stops believing it: a restart's launcher may probe a new build for its
/// probe timeout, and a cold start reads the login shell, opens the
/// database and composes the engine, well under this on a loaded machine.
const COMING_UP_LIMIT: Duration = Duration::from_secs(60);

/// The descriptor of the service lock a service restarting in place hands
/// its successor across `exec`, so no other service can start between
/// them and nobody finds the lock free and the service gone.
const LOCK_FD_ENV: &str = "WT_SERVICE_LOCK_FD";

static INHERITED_LOCK: std::sync::OnceLock<std::os::fd::RawFd> = std::sync::OnceLock::new();

/// Take the service lock a predecessor in this process handed across
/// `exec` out of the environment: whatever this process starts must
/// neither hold the lock nor be told of it.
///
/// # Safety
/// No other thread may exist: the process environment is not synchronized.
pub(crate) unsafe fn take_inherited_lock(env: &mut BTreeMap<String, String>) {
    let Some(value) = env.remove(LOCK_FD_ENV) else {
        return;
    };
    // SAFETY: the caller guarantees a single thread.
    unsafe { std::env::remove_var(LOCK_FD_ENV) };
    let Ok(fd) = value.parse::<std::os::fd::RawFd>() else {
        return;
    };
    if fd > 2 {
        // SAFETY: setting the close-on-exec flag of a descriptor touches
        // no memory; a number that names no open descriptor fails.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0 {
            let _ = INHERITED_LOCK.set(fd);
        }
    }
}

/// The service holding the lock, when it has said it is starting or
/// restarting in place, said so less than [`COMING_UP_LIMIT`] ago, and is
/// still the process that said it.
fn coming_up(paths: &ServicePaths) -> Option<ServiceState> {
    let state = read_state(&paths.state)?;
    (!state.in_process_board
        && matches!(state.phase, Phase::Starting | Phase::Restarting)
        && now_ms().saturating_sub(state.phase_at_ms) < COMING_UP_LIMIT.as_millis() as u64
        && wt_ops::events::process_is_recorded(state.pid, state.started_at_ms))
    .then_some(state)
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
    manager: ServiceManager,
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
    let mut lock = match INHERITED_LOCK.get() {
        Some(&fd) => FileLock::adopt(fd, &paths.dir, LOCK_KEY)?,
        None => None,
    };
    for _ in 0..10 {
        if lock.is_some() {
            break;
        }
        lock = FileLock::try_acquire(&paths.dir, LOCK_KEY, "the wt service").await?;
        if lock.is_none() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let Some(lock) = lock else {
        // Two boards that start the service at once each spawn one; the
        // one that lost the lock leaves quietly and both use the winner.
        let pid = read_state(&paths.state)
            .map_or_else(|| "unknown".into(), |state| state.pid.to_string());
        eprintln!(
            "wt service: one is already running for this repository (pid {pid}); this one exits"
        );
        return Ok(0);
    };
    let (mut terminate, mut interrupt, mut hangup) = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
            signal(SignalKind::hangup())?,
        )
    };
    let started_at_ms = now_ms();
    let fingerprint = config_fingerprint(&config);
    let keep_running = service_lifecycle::keeps_running(config.service.keep_running, manager);
    let environment = super::service_env::source().describe();
    let mut state = ServiceState {
        pid: std::process::id(),
        build: wt_app_core::build_info::build_id().to_owned(),
        version: wt_app_core::build_info::version().to_owned(),
        started_at_ms,
        config: fingerprint.clone(),
        keep_running,
        manager,
        environment: Some(environment.clone()),
        in_process_board: false,
        phase: Phase::Starting,
        phase_at_ms: started_at_ms,
    };
    // Written before anything slow, so a service that hangs while it
    // starts can still be named by its PID, and one that is slow to start
    // is waited for rather than called hung.
    let enter = |state: &mut ServiceState, phase: Phase| {
        state.phase = phase;
        state.phase_at_ms = now_ms();
        if let Err(error) = write_state(&paths.state, state) {
            tracing::warn!(%error, "wt service state file not written");
        }
    };
    enter(&mut state, Phase::Starting);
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
            manager,
            install_root: own_install_root().map(|root| root.to_string_lossy().into_owned()),
            environment: Some(environment.clone()),
        },
    );
    if manager != ServiceManager::None {
        // Boards start the tmux server from the terminal when they can
        // (see `prestart_tmux`); say when this service had to instead.
        wt_tmux::on_first_cold_start(|| {
            tracing::info!(
                "no tmux server was running, so the wt service started wt's tmux server: its sessions run in the login service's context (its environment and macOS privacy identity) until that server exits and a board starts it"
            );
        });
    }
    tracing::info!(socket = %paths.socket.display(), keep_running, ?manager, %environment, "wt service serving boards");
    eprintln!("wt service: serving {}", paths.socket.display());
    let goodbye = CancellationToken::new();
    let served = tokio::spawn(server.clone().serve(listener, goodbye.clone()));
    enter(&mut state, Phase::Serving);
    tokio::select! {
        () = token.cancelled() => {
            tracing::info!("wt service stopping on a signal");
            server.begin_stop(GoodbyeReason::Shutdown);
        }
        reason = server.stop_requested() => server.begin_drain(reason),
        why = lifetime(&server, keep_running, &paths, _bound.identity) => {
            tracing::warn!(reason = why, event_channel = "attention", "the wt service is stopping: {why}");
            eprintln!("wt service: stopping: {why}");
            server.begin_stop(GoodbyeReason::Shutdown);
        }
    }
    // A signal while a restart drains means stop: the service must not
    // exec a successor nobody wants (a stop request upgrades the same way,
    // in the server). The application's own signal task ends when the
    // drain cancels the scope, so this one listens for itself.
    let signalled = tokio::spawn({
        let server = server.clone();
        async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
                _ = hangup.recv() => {}
            }
            server.begin_stop(GoodbyeReason::Shutdown);
        }
    });
    let drained = crate::drain_engine(
        engine.controller,
        scope,
        context.database.clone(),
        scope_drained,
    )
    .await;
    signalled.abort();
    // Said before the socket stops answering: from then on a stop, status
    // or start that finds the lock held and nothing answering waits for the
    // successor instead of calling this process hung or gone.
    if server.stopping() == Some(GoodbyeReason::Restart) {
        enter(&mut state, Phase::Restarting);
    }
    goodbye.cancel();
    let served = served.await.context("terminal server task");
    // Read once the connections have closed: a stop asked for while the
    // last ones were answered turns the restart into a stop.
    let reason = server.stopping().unwrap_or(GoodbyeReason::Shutdown);
    let drained = drained.into_result();
    let restart =
        reason == GoodbyeReason::Restart && drained.is_ok() && matches!(served, Ok(Ok(())));
    let successor = if restart {
        Successor::of_this_process(lock).map(Some)
    } else {
        drop(lock);
        Ok(None)
    };
    if !matches!(successor, Ok(Some(_)))
        && read_state(&paths.state).is_some_and(|state| state.pid == std::process::id())
    {
        let _ = std::fs::remove_file(&paths.state);
    }
    eprintln!("wt service: stopped ({})", reason.describe());
    drained?;
    served??;
    if let Some(next) = successor? {
        // Run again in this process once the socket is released and the
        // runtime is gone (`crate::main`): the same pid, session,
        // environment and privacy context, on the installed build. The
        // lock goes with it.
        eprintln!(
            "wt service: restarting in place as {}",
            next.program.display()
        );
        *lock_successor() = Some(next);
    }
    Ok(0)
}

/// What a service restarting in place runs: the stable launcher of the
/// install it was started from, so an update lands on the installed build,
/// else its own executable; with its own arguments.
pub(crate) struct Successor {
    program: PathBuf,
    args: Vec<std::ffi::OsString>,
    /// The service lock, held. Its descriptor is made inheritable only at
    /// the exec.
    lock: FileLock,
}

impl Successor {
    fn of_this_process(lock: FileLock) -> Result<Self> {
        let own = std::env::current_exe().context("locate this wt executable")?;
        let program = own_install_root()
            .and_then(|root| wt_update::InstallPaths::new(root).ok())
            .map(|paths| paths.launcher())
            .filter(|launcher| launcher.is_file())
            .unwrap_or(own);
        Ok(Self {
            program,
            args: std::env::args_os().skip(1).collect(),
            lock,
        })
    }

    /// Replace this process; returns only with why it could not.
    pub fn exec(self) -> std::io::Error {
        use std::os::unix::process::CommandExt as _;
        let mut command = std::process::Command::new(&self.program);
        command.args(&self.args);
        // The successor keeps this process's environment; it is told where
        // that came from rather than reading the login shell again.
        if let Some((name, value)) = super::service_env::successor_marker() {
            command.env(name, value);
        }
        // Only now may the descriptor survive an exec. Cleared any
        // earlier, a child a worker thread starts while the runtime winds
        // down (git, an ssh control master that persists) would inherit the
        // held lock and keep it after this service is gone.
        let lock = match self.lock.into_inheritable() {
            Ok(lock) => lock,
            Err(error) => return error,
        };
        // The launcher passes the descriptor and the variable on to the
        // build it execs; a failed exec exits, which releases the lock.
        use std::os::fd::AsRawFd as _;
        command.env(LOCK_FD_ENV, lock.as_raw_fd().to_string());
        command.exec()
    }
}

fn lock_successor() -> std::sync::MutexGuard<'static, Option<Successor>> {
    static NEXT: std::sync::Mutex<Option<Successor>> = std::sync::Mutex::new(None);
    NEXT.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The successor a service that restarts in place left for `crate::main`.
pub(crate) fn take_successor() -> Option<Successor> {
    lock_successor().take()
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
    own_install_root()
        .and_then(|root| installed_target(&root))
        .unwrap_or(Target::Development)
}

/// The install this executable belongs to, if any.
fn own_install_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    install_root_of(&exe)
}

/// `<root>` of an executable at `<root>/versions/<version>/bin/wt`.
fn install_root_of(exe: &Path) -> Option<PathBuf> {
    let versions = exe.parent()?.parent()?.parent()?;
    if versions.file_name()? != "versions" {
        return None;
    }
    Some(versions.parent()?.to_owned())
}

fn installed_target(root: &Path) -> Option<Target> {
    Some(Target::Installed(installed_build(root)?))
}

fn installed_build(root: &Path) -> Option<String> {
    let paths = wt_update::InstallPaths::new(root).ok()?;
    let current = wt_update::StateStore::new(paths).load().ok()?.current?;
    Some(current.build_id().to_owned())
}

/// The stable launcher a board on an install re-executes to become the
/// installed build. `None` for a development binary, which never does.
pub(crate) fn launcher() -> Option<PathBuf> {
    let root = own_install_root()?;
    let launcher = wt_update::InstallPaths::new(root).ok()?.launcher();
    launcher.is_file().then_some(launcher)
}

/// This repository's login unit, installed or not; `None` where no
/// service manager is supported. It runs the stable launcher of the
/// install this executable belongs to, else of the configured install.
pub(crate) fn unit_for(options: &LoadOptions, config: &Config) -> Option<Unit> {
    let paths = ServicePaths::of(options, config);
    let digest = paths.dir.file_name()?.to_str()?.to_owned();
    let root = match own_install_root() {
        Some(root) => root,
        None => wt_ops::updates::install_paths(options)
            .ok()?
            .root()
            .to_owned(),
    };
    let launcher = wt_update::InstallPaths::new(&root).ok()?.launcher();
    // Only what selects this configuration: the rest of the service's
    // environment comes from the login shell.
    let mut environment: BTreeMap<String, String> = wt_app_core::harness::pinned_environment(
        &options.home,
        &options.cwd,
        config.repository_config.as_deref(),
        Some(&launcher),
        &options.env,
    )
    .into_iter()
    .filter(|(name, value)| {
        matches!(
            name.as_str(),
            "HOME" | "XDG_CONFIG_HOME" | "WT_CONFIG" | "WT_REPO_CONFIG"
        ) && !value.is_empty()
    })
    .collect();
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    if canonical(&root) != canonical(&options.home.join(".local/share/wt")) {
        environment.insert(
            wt_launcher::INSTALL_ROOT_ENV.to_owned(),
            root.to_string_lossy().into_owned(),
        );
    }
    let config_home = environment.get("XDG_CONFIG_HOME").map(PathBuf::from);
    Unit::new(
        &options.home,
        config_home.as_deref(),
        &digest,
        launcher,
        config.paths.main_clone.clone(),
        environment,
        paths.log,
    )
}

/// The login unit when one is installed: then its manager starts and stops
/// the service, never a board or the CLI.
pub(crate) fn installed_unit(options: &LoadOptions, config: &Config) -> Option<Unit> {
    unit_for(options, config).filter(Unit::installed)
}

/// Carries a relaunched board's selected row to the new process.
pub(crate) const SELECT_ENV: &str = "WT_BOARD_SELECT";

/// Replace this board with the stable launcher's build, with this
/// process's own arguments; the new board selects `row` once it is
/// visible. Returns only with why it could not.
pub(crate) fn relaunch_board(launcher: &Path, row: Option<&str>) -> std::io::Error {
    use std::os::unix::process::CommandExt as _;
    let mut command = std::process::Command::new(launcher);
    command.args(std::env::args_os().skip(1));
    match row {
        Some(row) => command.env(SELECT_ENV, row),
        None => command.env_remove(SELECT_ENV),
    };
    command.exec()
}

/// What a board with the service enabled does.
pub(crate) enum BoardStart {
    Connected(terminal_client::Connected),
    /// Run the engine in this process; the reason was already said. The
    /// lock keeps a service from starting beside it while it runs.
    InProcess(Option<InProcessLock>),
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

    pub async fn spawn(&self) -> Result<Spawned> {
        use std::os::unix::process::CommandExt as _;
        private_dir(&self.paths.dir)?;
        rotate(&self.paths.log);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.paths.log)
            .with_context(|| format!("open {}", self.paths.log.display()))?;
        let executable = service_program()?;
        // The service outlives the board that starts it: what describes that
        // board's terminal or session (WT_AGENT, TMUX, SSH_TTY, TERM, the
        // launcher's identity of the board's build) would be wrong for every
        // session and command it runs later. The same names a login
        // service drops from the login shell's environment.
        let mut environment: BTreeMap<String, String> = self
            .options
            .env
            .iter()
            .filter(|(name, _)| !super::service_env::excluded(name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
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
        // The service runs as a grandchild: an intermediate child starts
        // its own session, forks the service, reports its pid on `report`
        // and exits. setsid alone would leave the service the board's
        // child, a zombie nobody reaps after the board re-execs itself,
        // which every liveness check would still count as running.
        let (pids, report) = pid_pipe()?;
        // SAFETY: setsid, fork, write and _exit are async-signal-safe; the
        // closure touches only the forked child and the pipe it inherited.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                match libc::fork() {
                    -1 => Err(std::io::Error::last_os_error()),
                    0 => Ok(()),
                    pid => {
                        let bytes = pid.to_ne_bytes();
                        libc::write(report, bytes.as_ptr().cast(), bytes.len());
                        libc::_exit(0)
                    }
                }
            });
        }
        let mut intermediate = tokio::process::Command::from(command)
            .spawn()
            .with_context(|| format!("start {} service run", executable.display()))?;
        // SAFETY: `report` is this process's open write end, closed once.
        unsafe { libc::close(report) };
        let _ = intermediate.wait().await;
        let mut bytes = [0_u8; std::mem::size_of::<libc::pid_t>()];
        use std::io::Read as _;
        std::fs::File::from(pids)
            .read_exact(&mut bytes)
            .context("the wt service's starter did not report its pid")?;
        let pid = u32::try_from(libc::pid_t::from_ne_bytes(bytes))
            .context("the wt service's starter reported an invalid pid")?;
        tracing::info!(pid, "started the wt service");
        Ok(Spawned { pid })
    }
}

/// What a spawned service runs: this executable, except that a wt of an
/// install that is not the install's current build (an agent session pinned
/// to the build that started it) runs the install's stable launcher, so it
/// starts the installed build instead of putting the service back on its
/// own older one.
fn service_program() -> Result<PathBuf> {
    let own = std::env::current_exe().context("locate this wt executable")?;
    Ok(pinned_launcher().unwrap_or(own))
}

/// The install's stable launcher when this executable belongs to an
/// install whose current build is another.
fn pinned_launcher() -> Option<PathBuf> {
    let root = own_install_root()?;
    let installed = installed_build(&root)?;
    if installed == wt_app_core::build_info::build_id() {
        return None;
    }
    let launcher = wt_update::InstallPaths::new(root).ok()?.launcher();
    launcher.is_file().then_some(launcher)
}

/// What a service of `build` is to this caller, for doctor and status:
/// whether all is well, and the note. A restart from here runs the
/// installed build when this wt is pinned to an older one.
fn build_note(build: &str) -> (bool, String) {
    build_note_for(build, wt_app_core::build_info::build_id(), target())
}

fn build_note_for(build: &str, own: &str, target: Target) -> (bool, String) {
    if build == own {
        return (true, "this build".to_owned());
    }
    match target {
        Target::Installed(installed) if installed != own && installed == build => (
            true,
            format!(
                "build {build}, the installed one; this wt is build {own}, kept by this session"
            ),
        ),
        Target::Installed(installed) if installed != own => (
            false,
            format!(
                "build {build}, not the installed build {installed} (`wt service restart` moves it to the installed build)"
            ),
        ),
        _ => (
            false,
            format!(
                "build {build}, not this one (`wt service restart` replaces it with this build)"
            ),
        ),
    }
}

/// A pipe whose read end this process keeps and whose write end the
/// service's intermediate starter inherits; both close on exec.
fn pid_pipe() -> Result<(std::os::fd::OwnedFd, libc::c_int)> {
    use std::os::fd::FromRawFd as _;
    let mut fds = [0; 2];
    // SAFETY: pipe writes two descriptors into the array it is given.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("create the service pid pipe");
    }
    for fd in fds {
        // SAFETY: fd is a descriptor pipe just returned.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: fds[0] is a fresh descriptor this process owns.
    Ok((unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) }, fds[1]))
}

/// A service this process started. It is not this process's child, so it
/// is watched by pid; the pid is checked within seconds of the start, too
/// soon for the system to have given it to another process.
pub(crate) struct Spawned {
    pid: u32,
}

impl Spawned {
    fn running(&self) -> bool {
        wt_ops::events::pid_alive(self.pid)
    }

    /// Stop it, waiting a few seconds for it to go.
    async fn stop(&self) {
        if !self.running() {
            return;
        }
        // SAFETY: kill has no memory-safety preconditions.
        unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.running() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn rotate(log: &Path) {
    if std::fs::metadata(log).is_ok_and(|metadata| metadata.len() > LOG_LIMIT) {
        let _ = std::fs::rename(log, log.with_extension("log.1"));
    }
}

/// Starts the service for a board that lost it: through its manager while
/// a login unit is installed (a spawned service would hold the lock the
/// manager's needs), else by spawning it.
struct Starter {
    spawner: Spawner,
    unit: Option<Unit>,
}

impl terminal_client::ServiceStarter for Starter {
    fn start(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if lock_held(&self.spawner.paths).await {
                return;
            }
            let managed = match self.unit.as_ref().filter(|unit| unit.installed()) {
                Some(unit) => {
                    start_managed(&self.spawner.options.home, unit, &Processes::new()).await
                }
                None => Ok(ManagedStart::Gone),
            };
            let started = match managed {
                Ok(ManagedStart::Gone) => self.spawner.spawn().await.map(drop),
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = started {
                tracing::warn!(%error, event_channel = "attention", "could not start the wt service again");
            }
        })
    }
}

/// What asking the manager to start the service did.
#[derive(Debug, PartialEq, Eq)]
enum ManagedStart {
    Asked,
    /// An install or uninstall holds the unit lock: ask again later.
    Busy,
    /// The unit was removed: there is no manager to ask.
    Gone,
}

/// What to ask the service manager for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitAsk {
    Start,
    Restart,
}

/// Whether a caller waits for the unit lock: a board never does (it asks
/// again a few seconds later), a `wt service` command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockWait {
    Never,
    Wait,
}

/// Every start or restart through the manager goes through here: under the
/// lock install and uninstall hold, rechecking the unit there. A start
/// between uninstall's unload and its removal of the file would leave
/// launchd running a job whose plist is gone, which nothing then sees.
async fn ask_managed(
    home: &Path,
    unit: &Unit,
    commands: &impl super::service_unit::Commands,
    ask: UnitAsk,
    wait: LockWait,
) -> Result<ManagedStart> {
    let dir = home.join(".cache/wt");
    let purpose = match ask {
        UnitAsk::Start => "start the wt service unit",
        UnitAsk::Restart => "restart the wt service unit",
    };
    let lock = match wait {
        LockWait::Never => FileLock::try_acquire(&dir, UNITS_LOCK, purpose).await?,
        LockWait::Wait => {
            Some(FileLock::acquire(&dir, UNITS_LOCK, purpose, &CancellationToken::new()).await?)
        }
    };
    let Some(_lock) = lock else {
        return Ok(ManagedStart::Busy);
    };
    if !unit.installed() {
        return Ok(ManagedStart::Gone);
    }
    match ask {
        UnitAsk::Start => unit.start(commands).await?,
        UnitAsk::Restart => unit.restart(commands).await?,
    }
    Ok(ManagedStart::Asked)
}

/// A board's start through the manager: never waits for the unit lock.
async fn start_managed(
    home: &Path,
    unit: &Unit,
    commands: &impl super::service_unit::Commands,
) -> Result<ManagedStart> {
    ask_managed(home, unit, commands, UnitAsk::Start, LockWait::Never).await
}

/// How often a starting board asks the manager to start the service while
/// it waits: once is enough unless the manager lost the request.
const MANAGER_ASK_EVERY: Duration = Duration::from_secs(5);

/// Has wt's private tmux server started from this board when the service a
/// manager runs would otherwise start it. Such a service runs outside the
/// user's terminal (on macOS as its own identity to the privacy controls),
/// and a server it started would hand that context to every session; a
/// server this board starts carries the terminal's. Runs off the input
/// path, on connect and each reconnect.
fn tmux_prestart(
    options: &LoadOptions,
    config: &Config,
    token: CancellationToken,
) -> terminal_client::OnConnected {
    let home = options.home.clone();
    let socket = config.tmux.socket.clone();
    let cache_root = config.paths.cache_root.clone();
    let preamble = config.tmux.terminal_config.clone();
    let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
    Arc::new(move |hello: &ServiceHello| {
        let manager = hello.manager;
        if manager == ServiceManager::None || busy.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let (home, socket, cache_root, preamble, token, busy) = (
            home.clone(),
            socket.clone(),
            cache_root.clone(),
            preamble.clone(),
            token.clone(),
            busy.clone(),
        );
        tokio::spawn(async move {
            let mut server = wt_tmux::TmuxServer::named(socket).with_cwd(home.clone());
            if let Ok(path) =
                wt_tmux::write_terminal_config(&cache_root, &home, preamble.as_deref())
            {
                server = server.with_config_file(path);
            }
            let tmux = wt_tmux::TmuxClient::new(
                wt_platform::process::ProcessRunner::with_budget(
                    wt_platform::process::ProcessBudget::application(),
                ),
                server,
            );
            let answers = tmux.server_answers(&token).await;
            if service_lifecycle::board_starts_tmux(manager, answers) {
                match tmux.start_empty_server(&token).await {
                    Ok(()) => tracing::info!(
                        "started wt's tmux server from the board, ahead of the managed wt service"
                    ),
                    Err(error) => {
                        tracing::warn!(%error, "could not start wt's tmux server from the board")
                    }
                }
            }
            busy.store(false, std::sync::atomic::Ordering::Release);
        });
    })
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
    let unit = unit_for(options, config);
    // While a login unit is installed the manager starts the service; a
    // board never spawns one beside it.
    let mut managed = unit.clone().filter(Unit::installed);
    let managed_at_start = managed.is_some();
    let processes = Processes::new();
    let build = wt_app_core::build_info::build_id().to_owned();
    let fingerprint = config_fingerprint(config);
    let target = target();
    let prestart = tmux_prestart(options, config, scope.token());
    let lifecycle = |hello: &ServiceHello| {
        prestart(hello);
        terminal_client::Lifecycle {
            socket: paths.socket.clone(),
            build: build.clone(),
            config: fingerprint.clone(),
            target: Arc::new(self::target),
            starter: Arc::new(Starter {
                spawner: spawner.clone(),
                unit: unit.clone(),
            }),
            connected: Some(prestart.clone()),
        }
    };
    // A managed service reads the login shell's environment before it binds.
    let wait = || {
        start_wait()
            + if managed_at_start {
                super::service_env::CAPTURE_BOUND
            } else {
                Duration::ZERO
            }
    };
    let mut asked_manager: Option<Instant> = None;
    let mut manager_error: Option<String> = None;
    let began = Instant::now();
    let mut deadline = Instant::now() + wait();
    let mut spawned: Option<Spawned> = None;
    let mut spawns = 0;
    let mut restarts = 0;
    let mut draining_said = None;
    let mut starting_said = false;
    loop {
        // Fast starts say nothing; a slow one says why the terminal is
        // still blank, once.
        if !starting_said
            && restarts == 0
            && draining_said.is_none()
            && began.elapsed() >= STARTING_NOTICE_AFTER
        {
            starting_said = true;
            eprintln!("wt: starting the wt service");
        }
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
                    let lifecycle = lifecycle(link.service());
                    return Ok(BoardStart::Connected(terminal_client::attach(
                        scope,
                        link,
                        Some(lifecycle),
                    )));
                }
                (Skew::Restart(reason), attempt) if restarts < 2 => {
                    drop(attempt);
                    restarts += 1;
                    eprintln!("wt: restarting the wt service ({})", reason.describe());
                    // In place keeps the service's environment and privacy
                    // context and needs no spawn. It cannot help a
                    // development board on another build (the service would
                    // run its own executable again), nor a configuration
                    // the service's environment selects differently from
                    // this board's: those stop it and start it from here.
                    let in_place = restarts == 1
                        && !(reason == service_lifecycle::RestartReason::Build
                            && target == Target::Development);
                    if !in_place || restart_in_place(&paths, reason.describe()).await?.is_none() {
                        match &managed {
                            Some(unit) => match ask_managed(
                                &options.home,
                                unit,
                                &processes,
                                UnitAsk::Restart,
                                LockWait::Never,
                            )
                            .await?
                            {
                                ManagedStart::Asked => {}
                                // An install or uninstall is under way: this
                                // restart has not happened, so it does not
                                // count, and the next pass sees what it left.
                                ManagedStart::Busy => {
                                    restarts -= 1;
                                    tokio::time::sleep(Duration::from_millis(200)).await;
                                    continue;
                                }
                                // Uninstalled meanwhile, which stopped it:
                                // start it as without one.
                                ManagedStart::Gone => managed = None,
                            },
                            None => {
                                stop_with(
                                    &paths,
                                    Control::Replace {
                                        reason: reason.describe().to_owned(),
                                    },
                                )
                                .await?
                            }
                        }
                    }
                    deadline = Instant::now() + wait();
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
                    let lifecycle = lifecycle(link.service());
                    return Ok(BoardStart::Connected(terminal_client::attach(
                        scope,
                        link,
                        Some(lifecycle),
                    )));
                }
                (Skew::RefuseManaged { service_build }, _) => bail!(
                    "the wt service runs build {service_build} under {}; this development build ({build}) will not replace it. Run this board in-process with WT_SERVICE=off",
                    manager_name(service.manager)
                ),
                (Skew::Reexec { target_build }, _) => {
                    if let Some(launcher) = launcher() {
                        let error = relaunch_board(&launcher, None);
                        tracing::warn!(%error, "could not start the installed build");
                    }
                    eprintln!(
                        "wt: wt was updated (installed build {target_build}); this wt is build {build}. Start wt again to use the installed build."
                    );
                    return Ok(BoardStart::Exit(75));
                }
                (skew, _) => bail!("the wt service could not be used: {skew:?}"),
            }
        }
        // Nothing answered: start it unless something holds its lock.
        if let Some(unit) = &managed {
            if !lock_held(&paths).await
                && asked_manager.is_none_or(|at| at.elapsed() >= MANAGER_ASK_EVERY)
            {
                asked_manager = Some(Instant::now());
                // Asked again until the deadline: a failure may be a race
                // with another board or the manager itself.
                match start_managed(&options.home, unit, &processes).await {
                    Ok(ManagedStart::Gone) => {
                        // Uninstalled meanwhile: start it as without one.
                        managed = None;
                        continue;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        if unit.no_gui_session(&processes).await {
                            bail!("{}", no_gui_session(unit));
                        }
                        tracing::warn!(%error, "could not ask the service manager to start the wt service");
                        manager_error = Some(format!("{error:#}"));
                    }
                }
            }
        } else if !lock_held(&paths).await {
            match spawned.as_ref().map(Spawned::running) {
                // It may have lost the lock to another board's service,
                // which has since gone too: start one again, a few times
                // at most.
                Some(false) if spawns < 3 => spawned = None,
                Some(false) => {
                    return fall_back(
                        &paths,
                        &mut spawned,
                        &format!(
                            "the wt service exited as it started (see {})",
                            paths.log.display()
                        ),
                    )
                    .await;
                }
                _ => {}
            }
            if spawned.is_none() {
                spawns += 1;
                match spawner.spawn().await {
                    Ok(child) => spawned = Some(child),
                    Err(error) => {
                        return fall_back(
                            &paths,
                            &mut spawned,
                            &format!("could not start the wt service: {error:#}"),
                        )
                        .await;
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            // A service draining accepted work answers its status while it
            // refuses boards: wait for it, saying so; only a holder whose
            // status does not answer is hung.
            match terminal_client::control(&paths.socket, Control::Status).await {
                Ok(ControlReply::Status(status)) if status.stopping.is_some() => {
                    if draining_said != Some(status.in_flight) {
                        draining_said = Some(status.in_flight);
                        eprintln!(
                            "wt: the wt service is stopping; waiting for {} accepted action(s) to finish",
                            status.in_flight
                        );
                    }
                    deadline = Instant::now() + Duration::from_secs(1);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                // It answers its status but not this board's hello (a
                // build whose hello this one cannot read, a hello that
                // times out): waiting longer would wait forever.
                Ok(ControlReply::Status(status)) => bail!(
                    "the wt service (pid {}, wt {}, build {}) answers its status but not this board (wt {}, build {}); run `wt service restart`, or run this board in-process with WT_SERVICE=off",
                    status.pid,
                    status.version,
                    status.build,
                    wt_app_core::build_info::version(),
                    build
                ),
                _ => {}
            }
            // A service that said it is starting or restarting in place
            // answers once it serves: a slow start is not a hung one.
            if coming_up(&paths).is_some() {
                deadline = Instant::now() + Duration::from_secs(1);
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            if lock_held_settled(&paths).await {
                bail!("{}", unanswering_holder(&paths));
            }
            if let Some(unit) = &managed {
                bail!(
                    "{} did not start the wt service within {}s (see {}{}); check `wt service status`, or run this board in-process with WT_SERVICE=off",
                    unit.manager_name(),
                    wait().as_secs(),
                    paths.log.display(),
                    manager_error
                        .as_deref()
                        .map_or_else(String::new, |error| format!("; {error}"))
                );
            }
            return fall_back(
                &paths,
                &mut spawned,
                &format!(
                    "the wt service did not start within {}s (see {})",
                    start_wait().as_secs(),
                    paths.log.display()
                ),
            )
            .await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Why a board over ssh, with a login unit installed and nobody logged in
/// at the screen, cannot get a service, and what to do.
fn no_gui_session(unit: &Unit) -> String {
    format!(
        "the wt service is installed as a login item ({}), which launchd runs only in this user's GUI login session, and this login has none (an ssh login with nobody logged in at the screen). Log in at the Mac, or run this board in-process with WT_SERVICE=off",
        unit.path.display()
    )
}

/// Why a lock holder that does not answer is not used, and what to do.
fn unanswering_holder(paths: &ServicePaths) -> String {
    match read_state(&paths.state) {
        Some(state) if state.in_process_board => format!(
            "a wt board running in-process (pid {}) holds the wt service lock, so no service can start beside it; quit that board, or run this one with WT_SERVICE=off",
            state.pid
        ),
        Some(state) => format!(
            "the wt service (pid {}) holds its lock but does not answer; run `wt service restart`",
            state.pid
        ),
        None => "the wt service (pid unknown) holds its lock but does not answer; run `wt service restart`".to_owned(),
    }
}

/// Run this board in-process because the service could not be used. A
/// service this board spawned is stopped, and the board holds the service
/// lock for its lifetime, so no service starts beside its engine later (a
/// slow spawn taking the lock, another board, `wt service start`).
async fn fall_back(
    paths: &ServicePaths,
    spawned: &mut Option<Spawned>,
    why: &str,
) -> Result<BoardStart> {
    if let Some(spawned) = spawned.take() {
        spawned.stop().await;
    }
    let lock = match private_dir(&paths.dir) {
        Ok(()) => {
            let mut lock = None;
            for _ in 0..10 {
                lock = FileLock::try_acquire(&paths.dir, LOCK_KEY, "a wt board running in-process")
                    .await?;
                if lock.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let Some(lock) = lock else {
                bail!("{}", unanswering_holder(paths));
            };
            let state = ServiceState {
                pid: std::process::id(),
                build: wt_app_core::build_info::build_id().to_owned(),
                version: wt_app_core::build_info::version().to_owned(),
                started_at_ms: now_ms(),
                config: String::new(),
                keep_running: false,
                manager: ServiceManager::None,
                environment: None,
                in_process_board: true,
                phase: Phase::Serving,
                phase_at_ms: now_ms(),
            };
            if let Err(error) = write_state(&paths.state, &state) {
                tracing::warn!(%error, "in-process board state not written");
            }
            Some(InProcessLock {
                _lock: lock,
                state: paths.state.clone(),
            })
        }
        // Nobody can serve from a directory this user cannot make private.
        Err(error) => {
            tracing::warn!(%error, "no service lock for the in-process board");
            None
        }
    };
    eprintln!("wt: {why}; running the board in-process instead");
    tracing::warn!(
        reason = why,
        event_channel = "attention",
        "the board runs in-process: {why}"
    );
    Ok(BoardStart::InProcess(lock))
}

/// The service lock an in-process fallback board holds while it runs.
pub(crate) struct InProcessLock {
    _lock: FileLock,
    state: PathBuf,
}

impl Drop for InProcessLock {
    fn drop(&mut self) {
        if read_state(&self.state).is_some_and(|state| state.pid == std::process::id()) {
            let _ = std::fs::remove_file(&self.state);
        }
    }
}

/// Whether the service lock is held, ruling out a board's instant probe:
/// held only if every one of a few probes finds it held.
async fn lock_held_settled(paths: &ServicePaths) -> bool {
    for attempt in 0..5 {
        if !lock_held(paths).await {
            return false;
        }
        if attempt < 4 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    true
}

/// Ask the running service to restart in place and wait until it serves
/// again. The status of the new one, or `None` when none came back (no
/// service answered, it refused, or its successor did not start: the
/// caller then starts one itself).
async fn restart_in_place(paths: &ServicePaths, reason: &str) -> Result<Option<ControlStatus>> {
    match ask_restart(paths, reason).await {
        AskedRestart::Restarting(before) => wait_for_successor(paths, &before).await,
        // Someone stopped it meanwhile: it will not come back by itself.
        AskedRestart::Stopping => {
            wait_released(paths).await?;
            Ok(None)
        }
        AskedRestart::NotAnswering | AskedRestart::Refused => Ok(None),
    }
}

/// What asking a service to restart in place did.
enum AskedRestart {
    /// It took the request; this is what it said of itself before.
    Restarting(ControlStatus),
    /// It is stopping instead (someone stopped it meanwhile).
    Stopping,
    NotAnswering,
    Refused,
}

async fn ask_restart(paths: &ServicePaths, reason: &str) -> AskedRestart {
    let Ok(ControlReply::Status(before)) =
        terminal_client::control(&paths.socket, Control::Status).await
    else {
        return AskedRestart::NotAnswering;
    };
    let asked = terminal_client::control(
        &paths.socket,
        Control::Restart {
            reason: reason.to_owned(),
        },
    )
    .await;
    match asked {
        Ok(ControlReply::Goodbye {
            reason: GoodbyeReason::Restart,
        }) => AskedRestart::Restarting(before),
        Ok(ControlReply::Goodbye {
            reason: GoodbyeReason::Shutdown,
        }) => AskedRestart::Stopping,
        Ok(_) => AskedRestart::Refused,
        Err(_) => AskedRestart::NotAnswering,
    }
}

/// Wait for the service that replaces `before`: a status from a later
/// start that is not stopping. `None` once nothing has held the lock for a
/// while (its successor failed to start).
async fn wait_for_successor(
    paths: &ServicePaths,
    before: &ControlStatus,
) -> Result<Option<ControlStatus>> {
    let mut unanswered_since: Option<Instant> = None;
    let mut released_since: Option<Instant> = None;
    let mut said = None;
    loop {
        match terminal_client::control(&paths.socket, Control::Status).await {
            Ok(ControlReply::Status(status))
                if (status.started_at_ms, status.pid) != (before.started_at_ms, before.pid)
                    && status.stopping.is_none() =>
            {
                return Ok(Some(status));
            }
            Ok(ControlReply::Status(status)) => {
                unanswered_since = None;
                released_since = None;
                if status.stopping.is_some() && said != Some(status.in_flight) {
                    said = Some(status.in_flight);
                    if status.in_flight > 0 {
                        eprintln!(
                            "wt: waiting for {} accepted action(s) to finish before the wt service restarts",
                            status.in_flight
                        );
                    }
                }
            }
            _ => {
                let now = Instant::now();
                let since = *unanswered_since.get_or_insert(now);
                if lock_held(paths).await {
                    released_since = None;
                } else {
                    // The lock goes to the successor with the process, so a
                    // free lock means the restart failed: at once when the
                    // process is gone, after a grace when it still runs (a
                    // successor that did not take the lock over).
                    let released = *released_since.get_or_insert(now);
                    let gone = read_state(&paths.state)
                        .is_none_or(|state| !wt_ops::events::pid_alive(state.pid));
                    if gone || now.duration_since(released) >= SUCCESSOR_GRACE {
                        return Ok(None);
                    }
                }
                if now.duration_since(since) >= STOP_WAIT + start_wait() {
                    bail!("{}", unanswering_holder(paths));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Ask the service to leave and wait until its lock is free. Only a
/// goodbye means it took the request; otherwise a holder that does not
/// answer is signalled, once its PID is proven. A service draining
/// accepted work is waited for as long as its status answers.
async fn stop_with(paths: &ServicePaths, control: Control) -> Result<()> {
    let mut asked = ask_stop(paths, &control).await;
    if !matches!(asked, Ok(ControlReply::Goodbye { .. })) {
        if !lock_held_settled(paths).await {
            return Ok(());
        }
        // One starting or restarting in place answers once it serves: ask
        // it then, rather than signal a process on its way up (or lose the
        // stop to a successor that starts a moment later).
        if coming_up(paths).is_some() && wait_serving(paths).await {
            asked = ask_stop(paths, &control).await;
        }
    }
    if !matches!(asked, Ok(ControlReply::Goodbye { .. })) {
        if !lock_held_settled(paths).await {
            return Ok(());
        }
        tracing::info!(answer = ?asked, "the wt service did not take a stop request; signalling it");
        signal_holder(paths, libc::SIGTERM)?;
    }
    wait_released(paths).await
}

/// Send a stop request; a service that does not know `Replace` is asked
/// to shut down instead.
async fn ask_stop(
    paths: &ServicePaths,
    control: &Control,
) -> Result<ControlReply, terminal_client::ConnectError> {
    let asked = terminal_client::control(&paths.socket, control.clone()).await;
    match (control, &asked) {
        (Control::Replace { .. }, Ok(ControlReply::Refuse { .. })) => {
            terminal_client::control(&paths.socket, Control::Shutdown).await
        }
        _ => asked,
    }
}

/// Wait while the lock holder says it is coming up, until it answers its
/// status. Whether it did.
async fn wait_serving(paths: &ServicePaths) -> bool {
    loop {
        if let Ok(ControlReply::Status(_)) =
            terminal_client::control(&paths.socket, Control::Status).await
        {
            return true;
        }
        if coming_up(paths).is_none() || !lock_held(paths).await {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait until nothing holds the service lock, for as long as the service's
/// status answers; a holder whose status does not answer for
/// [`STOP_WAIT`] is reported.
async fn wait_released(paths: &ServicePaths) -> Result<()> {
    let mut unanswered_since: Option<Instant> = None;
    let mut said = None;
    while lock_held(paths).await {
        match terminal_client::control(&paths.socket, Control::Status).await {
            Ok(ControlReply::Status(status)) => {
                unanswered_since = None;
                if status.in_flight > 0 && said != Some(status.in_flight) {
                    said = Some(status.in_flight);
                    eprintln!(
                        "wt: waiting for {} accepted action(s) to finish before the wt service stops",
                        status.in_flight
                    );
                }
            }
            _ => {
                let since = *unanswered_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= STOP_WAIT {
                    bail!(
                        "the wt service still holds its lock after {}s without answering; see {}",
                        STOP_WAIT.as_secs(),
                        paths.log.display()
                    );
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Signal the process recorded as the service, only while it provably is:
/// the lock is held and the process began no later than it recorded. An
/// in-process board holding the lock is never signalled.
fn signal_holder(paths: &ServicePaths, signal: libc::c_int) -> Result<()> {
    let state = read_state(&paths.state)
        .context("the wt service does not answer and recorded no PID to stop")?;
    if state.in_process_board {
        bail!(
            "a wt board running in-process (pid {}) holds the wt service lock; quit that board",
            state.pid
        );
    }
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
    /// It holds its lock but does not answer yet, and says it is starting
    /// (or has not recorded itself yet): a service starting, not a hung one.
    starting: bool,
    /// It holds its lock but does not answer yet because it is restarting
    /// in place: its successor answers once it serves.
    restarting: bool,
    pid: Option<u32>,
    version: Option<String>,
    build: Option<String>,
    started_at_ms: Option<u64>,
    uptime_seconds: Option<u64>,
    keep_running: Option<bool>,
    manager: Option<ServiceManager>,
    /// [`ControlStatus::environment`].
    environment: Option<String>,
    /// The installed login unit's file, if any.
    unit: Option<PathBuf>,
    boards: Option<usize>,
    in_flight: Option<usize>,
    stopping: Option<GoodbyeReason>,
    config_matches: Option<bool>,
    /// The lock is held by a board that runs the engine in-process.
    in_process_board: bool,
    enabled: bool,
    /// What `[service] enabled` says before `WT_SERVICE` overrides it.
    configured_enabled: bool,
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
        starting: false,
        restarting: false,
        pid: None,
        version: None,
        build: None,
        started_at_ms: None,
        uptime_seconds: None,
        keep_running: None,
        manager: None,
        environment: None,
        unit: installed_unit(options, config).map(|unit| unit.path),
        boards: None,
        in_flight: None,
        stopping: None,
        config_matches: None,
        in_process_board: false,
        enabled: config.service.enabled,
        configured_enabled: config.service.configured_enabled,
        socket: paths.socket.clone(),
        log: paths.log.clone(),
    };
    if let Ok(ControlReply::Status(status)) =
        terminal_client::control(&paths.socket, Control::Status).await
    {
        view.running = true;
        view.answering = true;
        view.source = Some("socket");
        view.pid = Some(status.pid);
        view.version = Some(status.version);
        view.build = Some(status.build);
        view.started_at_ms = Some(status.started_at_ms);
        view.uptime_seconds = Some(now_ms().saturating_sub(status.started_at_ms) / 1000);
        view.keep_running = Some(status.keep_running);
        view.manager = status.manager;
        view.environment = status.environment;
        view.boards = Some(status.boards);
        view.in_flight = Some(status.in_flight);
        view.stopping = status.stopping;
        view.config_matches = Some(status.config == fingerprint);
        return view;
    }
    if lock_held_settled(&paths).await {
        view.running = true;
        view.source = Some("state file");
        let state = read_state(&paths.state);
        let coming = coming_up(&paths);
        view.restarting = coming
            .as_ref()
            .is_some_and(|state| state.phase == Phase::Restarting);
        view.starting = state.is_none() || (coming.is_some() && !view.restarting);
        if let Some(state) = state {
            view.in_process_board = state.in_process_board;
            view.pid = Some(state.pid);
            view.version = Some(state.version);
            view.build = Some(state.build);
            view.uptime_seconds = Some(now_ms().saturating_sub(state.started_at_ms) / 1000);
            view.keep_running = Some(state.keep_running);
            view.manager = Some(state.manager);
            view.environment = state.environment;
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
    let unit_note = view.unit.as_ref().map_or_else(String::new, |unit| {
        format!(", login unit {}", unit.display())
    });
    if !view.running {
        return format!("info service: not running ({mode}{unit_note})");
    }
    let pid = view
        .pid
        .map_or_else(|| "unknown".into(), |pid| pid.to_string());
    if view.in_process_board {
        return format!(
            "warning service: a board running in-process (pid {pid}) holds the service lock; boards use the service once it quits"
        );
    }
    if view.starting {
        return format!("info service: starting (pid {pid}); boards connect once it answers");
    }
    if view.restarting {
        return format!(
            "info service: restarting in place (pid {pid}); boards reconnect once it answers"
        );
    }
    if !view.answering {
        return format!(
            "warning service: pid {pid} holds the service lock but does not answer; run `wt service restart`"
        );
    }
    if let Some(stopping) = view.stopping {
        return format!(
            "info service: stopping, pid {pid}: {}{}",
            stopping.describe(),
            finishing(view.in_flight)
        );
    }
    let build = view.build.as_deref().unwrap_or("unknown");
    let this_build = build == wt_app_core::build_info::build_id();
    let (build_ok, build_note) = build_note(build);
    // Another build may fingerprint the same file differently, so only a
    // service of this build can be said to have loaded another configuration.
    let config_note = if !this_build || view.config_matches == Some(true) {
        ""
    } else {
        ", loaded another configuration (restart wt to pick it up)"
    };
    format!(
        "{} service: running, pid {pid}, {build_note}, manager {}{unit_note}, environment: {}, keep_running {}, {} board(s){config_note}; {mode}{}",
        if config_note.is_empty() && build_ok {
            "ok"
        } else {
            "warning"
        },
        manager_name(view.manager.unwrap_or(ServiceManager::None)),
        view.environment.as_deref().unwrap_or("unknown"),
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
        ServiceCommand::Run { .. } => unreachable!("run composes the engine"),
        ServiceCommand::Install { force } => install(options, config, &paths, *force).await,
        ServiceCommand::Uninstall => uninstall(options, config, &paths).await,
        ServiceCommand::Reconcile => unreachable!("reconcile runs before configuration loads"),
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
            if let Ok(ControlReply::Status(status)) =
                terminal_client::control(&paths.socket, Control::Status).await
            {
                if status.stopping.is_none() {
                    println!(
                        "wt service already running: pid {}, wt {} ({})",
                        status.pid, status.version, status.build
                    );
                    return Ok(0);
                }
                if status.stopping == Some(GoodbyeReason::Restart) {
                    // Restarting in place: its successor is the next one.
                    if let Some(next) = wait_for_successor(&paths, &status).await? {
                        println!(
                            "wt service running: pid {}, wt {} ({})",
                            next.pid, next.version, next.build
                        );
                        return Ok(0);
                    }
                } else {
                    // On its way out: start the next one once it is gone.
                    wait_released(&paths).await?;
                }
            }
            start_and_wait(options, config, &paths).await
        }
        ServiceCommand::Stop => {
            if let Some(unit) = installed_unit(options, config) {
                // Through the manager: stopped any other way, it would
                // start the service straight back.
                unit.stop(&Processes::new()).await?;
                // A service a board started before the unit was installed.
                if lock_held_settled(&paths).await {
                    stop_with(&paths, Control::Shutdown).await?;
                }
                println!(
                    "wt service stopped ({}); it stays stopped until the next login or `wt service start` (a board that starts also starts it)",
                    unit.manager_name()
                );
                return Ok(0);
            }
            if !lock_held_settled(&paths).await {
                println!("wt service is not running");
                return Ok(0);
            }
            stop_with(&paths, Control::Shutdown).await?;
            println!("wt service stopped");
            Ok(0)
        }
        ServiceCommand::Restart => {
            if let Some(unit) = installed_unit(options, config) {
                let before = running_status(options, config)
                    .await
                    .map(|status| status.started_at_ms);
                let asked = ask_managed(
                    &options.home,
                    &unit,
                    &Processes::new(),
                    UnitAsk::Restart,
                    LockWait::Wait,
                )
                .await?;
                // Gone: uninstalled while this waited; restart it as without one.
                if asked != ManagedStart::Gone {
                    let status = wait_answer(&paths, Some(&unit), |status| {
                        Some(status.started_at_ms) != before
                    })
                    .await?;
                    println!(
                        "wt service restarted by {}: pid {}, wt {} ({})",
                        unit.manager_name(),
                        status.pid,
                        status.version,
                        status.build
                    );
                    return Ok(0);
                }
            }
            // Stop, then start from this shell: the new service takes this
            // shell's environment, which an in-place restart would not.
            // Boards hear a restart, since this command starts the next one.
            if lock_held_settled(&paths).await {
                stop_with(
                    &paths,
                    Control::Replace {
                        reason: "wt service restart".into(),
                    },
                )
                .await?;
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

/// How long `wt service reconcile` waits for the services it restarted to
/// serve on the installed build. One still draining accepted work past it
/// restarts onto that build when the work is done.
const RECONCILE_WAIT: Duration = Duration::from_secs(60);

/// `wt service reconcile` and `wt events reconcile`, run by a freshly
/// installed build (and by builds before this one, which call the events
/// form after an update): retire the legacy GitHub events launch agent and
/// restart in place each wt service of this user that runs from this
/// install on another build. Prints one line per thing it did and nothing
/// when everything is current. Needs no configuration for the services; the
/// agent's ownership proof needs this repository's.
pub(crate) async fn reconcile(options: &LoadOptions, token: &CancellationToken) -> Result<i32> {
    let config_options = options.clone();
    match tokio::task::spawn_blocking(move || Config::load(&config_options)).await? {
        Ok(config) => {
            let processes = wt_platform::process::ProcessRunner::with_budget(
                wt_platform::process::ProcessBudget::application(),
            );
            let agent = wt_ops::events::Agent {
                config: &config,
                home: &options.home,
                cwd: &options.cwd,
                processes: &processes,
                cancellation: token,
            };
            if !config.service.enabled {
                // No service hosts the listener: an installed agent stays
                // and moves onto the installed build, as before the service.
                match wt_ops::events::reconcile(&agent).await {
                    Ok(
                        wt_ops::events::Reconciled::NotInstalled
                        | wt_ops::events::Reconciled::Current,
                    ) => {}
                    Ok(wt_ops::events::Reconciled::Foreign) => println!(
                        "GitHub events agent belongs to another configuration; run `wt events restart` there"
                    ),
                    Ok(wt_ops::events::Reconciled::Restarted { build }) => {
                        match wt_ops::events::running_daemon(&agent).await {
                            Some(daemon) => println!(
                                "restarted GitHub events daemon on build {build}: {daemon}"
                            ),
                            None => println!("restarted GitHub events daemon on build {build}"),
                        }
                    }
                    Err(error) => {
                        eprintln!("could not move the GitHub events launch agent: {error:#}")
                    }
                }
            } else {
                match wt_ops::events::retire_legacy_agent(&agent).await {
                    Ok(wt_ops::events::Retired::Absent) => {}
                    Ok(wt_ops::events::Retired::Removed(plist)) => println!(
                        "retired the GitHub events launch agent ({}); the listener runs inside the wt service now",
                        plist.display()
                    ),
                    Ok(wt_ops::events::Retired::Foreign(plist)) => println!(
                        "left the GitHub events launch agent at {} alone: it belongs to another configuration; run `wt events uninstall` there",
                        plist.display()
                    ),
                    Err(error) => {
                        eprintln!("could not retire the GitHub events launch agent: {error:#}")
                    }
                }
            }
        }
        // Outside a repository: only the services are this command's.
        Err(error) => {
            tracing::debug!(%error, "no configuration; the legacy agent is left for later")
        }
    }
    let Ok(install) = wt_ops::updates::install_paths(options) else {
        return Ok(0);
    };
    let Some(installed) = installed_build(install.root()) else {
        return Ok(0);
    };
    // The service names its root as its canonical executable path does.
    let root = install
        .root()
        .canonicalize()
        .unwrap_or_else(|_| install.root().to_owned())
        .to_string_lossy()
        .into_owned();
    let Ok(entries) = std::fs::read_dir(services_root(&options.home)) else {
        return Ok(0);
    };
    // Every restart is asked for first, then all are waited for together:
    // one service draining long work must not use up another's wait.
    let mut asked = Vec::new();
    for entry in entries.flatten() {
        let paths = ServicePaths::from_dir(entry.path());
        let Ok(ControlReply::Status(status)) =
            terminal_client::control(&paths.socket, Control::Status).await
        else {
            continue;
        };
        match service_lifecycle::reconcile(
            &status.build,
            status.install_root.as_deref(),
            status.stopping.is_some(),
            &installed,
            &root,
        ) {
            service_lifecycle::Reconcile::Current | service_lifecycle::Reconcile::Stopping => {}
            service_lifecycle::Reconcile::NotThisInstall => println!(
                "left the wt service (pid {}) on build {}: it does not run from this install",
                status.pid, status.build
            ),
            service_lifecycle::Reconcile::Restart { from, to } => {
                match ask_restart(&paths, &format!("wt was updated to build {to}")).await {
                    AskedRestart::Restarting(before) => asked.push((paths, before, from, to)),
                    AskedRestart::Stopping => println!(
                        "the wt service (pid {}) is stopping; the next board starts it on build {to}",
                        status.pid
                    ),
                    AskedRestart::NotAnswering | AskedRestart::Refused => println!(
                        "the wt service (pid {}) did not take the restart; it stays on build {from} until `wt service restart` or a board starts",
                        status.pid
                    ),
                }
            }
        }
    }
    let waits = asked.into_iter().map(|(paths, before, from, to)| async move {
        let restarted =
            tokio::time::timeout(RECONCILE_WAIT, wait_for_successor(&paths, &before)).await;
        match restarted {
            Ok(Ok(Some(next))) if next.build == to => println!(
                "restarted the wt service (pid {}) in place: build {from} -> {to}",
                next.pid
            ),
            Ok(Ok(Some(next))) => println!(
                "restarted the wt service (pid {}), but it runs build {}, not {to}",
                next.pid, next.build
            ),
            Ok(Ok(None)) => println!(
                "the wt service (pid {}) stopped instead of restarting; the next board starts it on build {to}",
                before.pid
            ),
            Ok(Err(error)) => eprintln!("the wt service (pid {}): {error:#}", before.pid),
            // It took the restart, so it runs the installed build once its
            // accepted work has drained.
            Err(_) => println!(
                "the wt service (pid {}) is finishing accepted work; it restarts on build {to} when that is done",
                before.pid
            ),
        }
    });
    futures_util::future::join_all(waits).await;
    Ok(0)
}

/// After `wt rollback` activated `build`, which has no wt service: unload
/// and remove every login unit that runs this install's launcher (its
/// manager would only restart a command that build lacks), then stop every
/// service still running from this install. Boards started from now on run
/// their own engine again. Says what it did; a failure is reported and the
/// rest still runs.
pub(crate) async fn retire_for_rollback(
    options: &LoadOptions,
    install: &wt_update::InstallPaths,
    build: &str,
) {
    let launcher = install.launcher();
    let root = install
        .root()
        .canonicalize()
        .unwrap_or_else(|_| install.root().to_owned())
        .to_string_lossy()
        .into_owned();
    let Ok(entries) = std::fs::read_dir(services_root(&options.home)) else {
        return;
    };
    let config_home = options
        .env
        .get("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let processes = Processes::new();
    for entry in entries.flatten() {
        let paths = ServicePaths::from_dir(entry.path());
        let Some(digest) = paths.dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(unit) = Unit::new(
            &options.home,
            config_home.as_deref(),
            digest,
            launcher.clone(),
            PathBuf::new(),
            BTreeMap::new(),
            paths.log.clone(),
        )
        .filter(Unit::installed)
            && unit.runs_launcher(&processes, &launcher).await
        {
            let removed = async {
                let _lock = lock_units(options).await?;
                unit.unload(&processes).await?;
                std::fs::remove_file(&unit.path)
                    .with_context(|| format!("remove {}", unit.path.display()))?;
                unit.forget(&processes).await
            };
            match removed.await {
                Ok(()) => println!(
                    "removed the wt service unit {}: build {build} has no wt service",
                    unit.path.display()
                ),
                Err(error) => eprintln!(
                    "could not remove the wt service unit {}: {error:#}",
                    unit.path.display()
                ),
            }
        }
        let Ok(ControlReply::Status(status)) =
            terminal_client::control(&paths.socket, Control::Status).await
        else {
            continue;
        };
        if status.install_root.as_deref() != Some(root.as_str()) {
            continue;
        }
        match stop_with(&paths, Control::Shutdown).await {
            Ok(()) => println!(
                "stopped the wt service (pid {}): build {build} has no wt service; quit its boards and start wt again",
                status.pid
            ),
            Err(error) => eprintln!(
                "could not stop the wt service (pid {}): {error:#}",
                status.pid
            ),
        }
    }
}

/// The running service's own account of itself, when it answers.
pub(crate) async fn running_status(
    options: &LoadOptions,
    config: &Config,
) -> Option<ControlStatus> {
    let paths = ServicePaths::of(options, config);
    match terminal_client::control(&paths.socket, Control::Status).await {
        Ok(ControlReply::Status(status)) => Some(status),
        _ => None,
    }
}

/// `wt events restart`: restart the service in place, so the listener it
/// hosts starts again; start it when it does not run.
pub(crate) async fn restart_for_events(options: &LoadOptions, config: &Config) -> Result<i32> {
    let paths = ServicePaths::of(options, config);
    match restart_in_place(&paths, "wt events restart").await? {
        Some(status) => {
            println!(
                "restarted the wt service in place: pid {}, wt {} ({})",
                status.pid, status.version, status.build
            );
            Ok(0)
        }
        None => start_and_wait(options, config, &paths).await,
    }
}

/// `wt service start`, for commands that need the service running.
pub(crate) async fn ensure_running(options: &LoadOptions, config: &Config) -> Result<i32> {
    command(options, config, &ServiceCommand::Start).await
}

/// Spawn the service and wait until it answers.
async fn start_and_wait(
    options: &LoadOptions,
    config: &Config,
    paths: &ServicePaths,
) -> Result<i32> {
    // Another starter's service, or one restarting in place, holds the lock
    // before it answers: wait for it rather than start a second (which
    // would exit at once on the lock) or call it hung.
    if lock_held_settled(paths).await {
        let status = await_answer(paths, None).await?;
        println!(
            "wt service running: pid {}, wt {} ({})",
            status.pid, status.version, status.build
        );
        return Ok(0);
    }
    if let Some(unit) = installed_unit(options, config)
        // Gone: uninstalled while this waited; spawn it as without one.
        && ask_managed(
            &options.home,
            &unit,
            &Processes::new(),
            UnitAsk::Start,
            LockWait::Wait,
        )
        .await?
            != ManagedStart::Gone
    {
        let status = wait_answer(paths, Some(&unit), |_| true).await?;
        println!(
            "wt service started by {}: pid {}, wt {} ({})",
            unit.manager_name(),
            status.pid,
            status.version,
            status.build
        );
        return Ok(0);
    }
    let child = Spawner::new(options, config).spawn().await?;
    let status = await_answer(paths, Some(&child)).await?;
    println!(
        "wt service started: pid {}, wt {} ({})",
        status.pid, status.version, status.build
    );
    Ok(0)
}

/// Wait for the service to answer its status: the one `child` is, or
/// whichever holds the lock (another starter's, which `child` lost the
/// lock to). Waited for past the start wait while it says it is coming up;
/// a holder that says it serves but does not answer is hung.
async fn await_answer(paths: &ServicePaths, child: Option<&Spawned>) -> Result<ControlStatus> {
    let mut deadline = Instant::now() + start_wait();
    loop {
        if let Ok(ControlReply::Status(status)) =
            terminal_client::control(&paths.socket, Control::Status).await
        {
            return Ok(status);
        }
        // A board running in-process holds the lock for its lifetime.
        if read_state(&paths.state).is_some_and(|state| state.in_process_board)
            && lock_held_settled(paths).await
        {
            bail!("{}", unanswering_holder(paths));
        }
        if child.is_some_and(|child| !child.running()) && !lock_held_settled(paths).await {
            bail!(
                "the wt service exited as it started; see {}",
                paths.log.display()
            );
        }
        if Instant::now() >= deadline {
            if coming_up(paths).is_some() {
                deadline = Instant::now() + Duration::from_secs(1);
                continue;
            }
            if lock_held_settled(paths).await {
                bail!("{}", unanswering_holder(paths));
            }
            bail!(
                "the wt service did not answer within {}s; see {}",
                start_wait().as_secs(),
                paths.log.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until the service answers its status, not stopping, as `accept`
/// wants it. A service a manager starts reads the login shell's
/// environment first, so it gets that bound more.
async fn wait_answer(
    paths: &ServicePaths,
    unit: Option<&Unit>,
    accept: impl Fn(&ControlStatus) -> bool,
) -> Result<ControlStatus> {
    let bound = start_wait() + unit.map_or(Duration::ZERO, |_| super::service_env::CAPTURE_BOUND);
    let deadline = Instant::now() + bound;
    loop {
        if let Ok(ControlReply::Status(status)) =
            terminal_client::control(&paths.socket, Control::Status).await
            && status.stopping.is_none()
            && accept(&status)
        {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let by = unit.map_or_else(String::new, |unit| {
                format!(" under {}", unit.manager_name())
            });
            bail!(
                "the wt service did not answer{by} within {}s; see {}",
                bound.as_secs(),
                paths.log.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The lock that serializes unit installs and removals for this user.
const UNITS_LOCK: &str = "service-units";

async fn lock_units(options: &LoadOptions) -> Result<FileLock> {
    Ok(FileLock::acquire(
        &options.home.join(".cache/wt"),
        UNITS_LOCK,
        "install the wt service unit",
        &CancellationToken::new(),
    )
    .await?)
}

/// Refuse a unit file this repository cannot prove is its own.
fn require_owned(unit: &Unit, ownership: Ownership) -> Result<()> {
    match ownership {
        Ownership::Owned => Ok(()),
        Ownership::Foreign(why) => bail!(
            "{} belongs to another wt configuration ({why}); left it alone",
            unit.path.display()
        ),
        Ownership::Unidentifiable(why) => bail!(
            "cannot tell whether {} is this repository's wt service unit ({why}); left it alone. Remove it yourself if it is stale",
            unit.path.display()
        ),
    }
}

/// A login service while boards run their own engine would be a second
/// engine beside each of them: automations, wakes and merge retries twice.
/// The configured value decides, not `WT_SERVICE`: the variable sets one
/// run, and boards run without it keep their own engine.
fn require_enabled(service: &wt_config::ServiceConfig) -> Result<()> {
    if !service.configured_enabled {
        bail!(
            "the wt service is disabled for this repository ([service] enabled = false), so boards run the engine in their own process and a service started at login would run a second one beside them. Remove that setting or set it to true first, then run wt service install"
        );
    }
    Ok(())
}

/// `wt service install`.
async fn install(
    options: &LoadOptions,
    config: &Config,
    paths: &ServicePaths,
    force: bool,
) -> Result<i32> {
    let Some(unit) = unit_for(options, config) else {
        bail!("wt service install supports launchd (macOS) and systemd (Linux) only");
    };
    require_enabled(&config.service)?;
    // The unit outlives this executable: only the install's stable
    // launcher follows updates, and a development binary would be run at
    // every login whatever it has become.
    if !unit.launcher.is_file() {
        bail!(
            "no installed wt to run at login: {} is missing. The unit runs an install's stable launcher, never a development binary or a versions/ path; install wt first",
            unit.launcher.display()
        );
    }
    let processes = Processes::new();
    let _lock = lock_units(options).await?;
    let rendered = unit.render();
    if unit.installed() {
        require_owned(&unit, unit.ownership(&processes).await)?;
        let current =
            std::fs::read_to_string(&unit.path).ok().as_deref() == Some(rendered.as_str());
        if current && !force {
            unit.ensure(&processes).await?;
            let status = wait_answer(paths, Some(&unit), |_| true).await?;
            println!(
                "{} is installed and current; the wt service runs under {} (pid {})",
                unit.path.display(),
                unit.manager_name(),
                status.pid
            );
            return Ok(0);
        }
        unit.unload(&processes).await?;
    }
    // The file first: from then on boards ask the manager rather than
    // spawning a service beside it.
    private_dir(&paths.dir)?;
    let dir = unit
        .path
        .parent()
        .context("the unit path has no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut file, rendered.as_bytes())?;
    file.persist(&unit.path)
        .with_context(|| format!("write {}", unit.path.display()))?;
    // A service a board started holds the lock the manager's needs. Its
    // boards hear a restart: the manager starts the next one.
    if lock_held_settled(paths).await {
        stop_with(
            paths,
            Control::Replace {
                reason: "wt service install".into(),
            },
        )
        .await?;
    }
    unit.load(&processes).await?;
    let status = wait_answer(paths, Some(&unit), |_| true).await?;
    println!(
        "installed {}: {} starts the wt service at login and after a crash; pid {} serves ({})",
        unit.path.display(),
        unit.manager_name(),
        status.pid,
        status
            .environment
            .as_deref()
            .unwrap_or("environment unknown")
    );
    Ok(0)
}

/// `wt service uninstall`.
async fn uninstall(options: &LoadOptions, config: &Config, paths: &ServicePaths) -> Result<i32> {
    let Some(unit) = unit_for(options, config) else {
        bail!("wt service uninstall supports launchd (macOS) and systemd (Linux) only");
    };
    if !unit.installed() {
        println!(
            "no wt service unit is installed for this repository ({})",
            unit.path.display()
        );
        return Ok(0);
    }
    let processes = Processes::new();
    let _lock = lock_units(options).await?;
    require_owned(&unit, unit.ownership(&processes).await)?;
    unit.unload(&processes).await?;
    wait_released(paths).await?;
    std::fs::remove_file(&unit.path).with_context(|| format!("remove {}", unit.path.display()))?;
    unit.forget(&processes).await?;
    println!(
        "removed {}; the wt service stopped. wt or `wt service start` starts it again, without a service manager",
        unit.path.display()
    );
    Ok(0)
}

/// What a stopping service still finishes before it exits.
fn finishing(in_flight: Option<usize>) -> String {
    match in_flight {
        Some(count) if count > 0 => format!("; finishing {count} accepted action(s) first"),
        _ => String::new(),
    }
}

fn print_status(view: &StatusView) {
    if !view.running {
        println!("wt service: not running");
    } else if view.in_process_board {
        println!(
            "wt service: not running; a board running in-process holds its lock, so none starts beside it"
        );
    } else if let (true, Some(stopping)) = (view.answering, view.stopping) {
        println!(
            "wt service: stopping ({}){}",
            stopping.describe(),
            finishing(view.in_flight)
        );
    } else if view.answering {
        println!("wt service: running (answered on its socket)");
    } else if view.starting {
        println!("wt service: starting (holds its lock, not answering yet)");
    } else if view.restarting {
        println!("wt service: restarting in place (holds its lock, not answering yet)");
    } else {
        println!(
            "wt service: holds its lock but does not answer (from its state file); run `wt service restart`"
        );
    }
    if let Some(pid) = view.pid {
        println!("  pid            {pid}");
    }
    if let (Some(version), Some(build)) = (&view.version, &view.build) {
        let this = if build == wt_app_core::build_info::build_id() {
            " (this build)".to_owned()
        } else if view.in_process_board {
            " (not this build)".to_owned()
        } else {
            let (_, note) = build_note(build);
            format!(
                " ({})",
                note.trim_start_matches(&format!("build {build}, "))
            )
        };
        println!("  version        wt {version}, build {build}{this}");
    }
    if let Some(uptime) = view.uptime_seconds {
        println!("  uptime         {}", duration_text(uptime));
    }
    // A board running the engine in-process records itself in the
    // service's state file; what follows describes services only.
    let service = !view.in_process_board;
    if let (true, Some(keep)) = (service, view.keep_running) {
        println!("  keep_running   {keep}");
    }
    if let (true, Some(manager)) = (service, view.manager) {
        println!("  manager        {}", manager_name(manager));
    }
    if let Some(environment) = &view.environment {
        println!("  environment    {environment}");
    }
    if let Some(unit) = &view.unit {
        println!("  login unit     {}", unit.display());
    }
    if let Some(boards) = view.boards {
        println!("  boards         {boards}");
    }
    if let Some(in_flight) = view.in_flight {
        println!("  in flight      {in_flight}");
    }
    if let Some(stopping) = view.stopping {
        println!("  stopping       {}", stopping.describe());
    }
    let same_build = view.build.as_deref() == Some(wt_app_core::build_info::build_id());
    if let (true, Some(matches)) = (service && same_build, view.config_matches) {
        println!(
            "  config         {}",
            if matches {
                "same as this invocation's"
            } else {
                "differs from this invocation's (restart wt to pick it up)"
            }
        );
    }
    println!(
        "  boards use it  {}",
        match (view.enabled, view.configured_enabled) {
            (true, true) => "yes ([service] enabled)",
            (true, false) => "yes (WT_SERVICE=on overrides [service] enabled = false)",
            (false, true) => "no (in-process boards; WT_SERVICE=off)",
            (false, false) => "no (in-process boards; [service] enabled = false)",
        }
    );
    println!("  socket         {}", view.socket.display());
    println!("  log            {}", view.log.display());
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
        let exe = root_path.join("versions/old/bin/wt");
        assert_eq!(install_root_of(&exe).as_deref(), Some(root_path.as_path()));
        assert_eq!(
            installed_target(&root_path),
            Some(Target::Installed("newbuild".into()))
        );
        // A development binary belongs to no install: it never relaunches
        // and restarts in place as itself.
        assert_eq!(install_root_of(&root_path.join("target/debug/wt")), None);
    }

    /// `WT_SERVICE=on` resolves `enabled` for one run; the configured
    /// value still refuses, and the refusal offers no way around it.
    #[test]
    fn install_refuses_while_the_service_is_disabled() {
        let service = |enabled, configured_enabled| wt_config::ServiceConfig {
            enabled,
            configured_enabled,
            keep_running: true,
            keep_awake: None,
        };
        let error = require_enabled(&service(false, false))
            .unwrap_err()
            .to_string();
        assert!(error.contains("[service] enabled = false"), "{error}");
        assert!(!error.contains("WT_SERVICE"), "{error}");
        assert!(require_enabled(&service(true, false)).is_err());
        assert!(require_enabled(&service(true, true)).is_ok());
        // WT_SERVICE=off for one run does not refuse a configured service.
        assert!(require_enabled(&service(false, true)).is_ok());
    }

    /// A board asks the manager only under the unit lock, after checking the
    /// unit is still there: never behind uninstall's back, never waiting.
    #[tokio::test]
    async fn a_board_asks_the_manager_only_for_a_unit_still_installed() {
        struct Ok0;
        impl super::super::service_unit::Commands for Ok0 {
            async fn run(
                &self,
                _: &'static str,
                _: Vec<String>,
            ) -> Result<super::super::service_unit::Output> {
                Ok(super::super::service_unit::Output {
                    ok: true,
                    ..Default::default()
                })
            }
        }
        let home = tempfile::tempdir().unwrap();
        let unit = Unit {
            kind: ServiceManager::Systemd,
            name: "wt-host-x.service".into(),
            path: home.path().join("wt-host-x.service"),
            launcher: PathBuf::from("/x/bin/wt"),
            main_clone: PathBuf::from("/x/repo"),
            environment: BTreeMap::new(),
            log: PathBuf::from("/x/service.log"),
            uid: 501,
        };
        assert_eq!(
            start_managed(home.path(), &unit, &Ok0).await.unwrap(),
            ManagedStart::Gone
        );
        std::fs::write(&unit.path, "unit").unwrap();
        assert_eq!(
            start_managed(home.path(), &unit, &Ok0).await.unwrap(),
            ManagedStart::Asked
        );
        let held = FileLock::try_acquire(&home.path().join(".cache/wt"), UNITS_LOCK, "test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            start_managed(home.path(), &unit, &Ok0).await.unwrap(),
            ManagedStart::Busy
        );
        drop(held);
    }

    /// A restart, and a `wt service` start, go through the same unit lock
    /// as install and uninstall: a board's never runs under a held lock, a
    /// command's waits for it and then finds the unit gone if uninstall
    /// removed it meanwhile.
    #[tokio::test]
    async fn restarts_and_command_starts_take_the_unit_lock() {
        #[derive(Default)]
        struct Recorded(std::sync::Mutex<Vec<String>>);
        impl super::super::service_unit::Commands for Recorded {
            async fn run(
                &self,
                program: &'static str,
                args: Vec<String>,
            ) -> Result<super::super::service_unit::Output> {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("{program} {}", args.join(" ")));
                Ok(super::super::service_unit::Output {
                    ok: true,
                    ..Default::default()
                })
            }
        }
        let home = tempfile::tempdir().unwrap();
        let unit = Unit {
            kind: ServiceManager::Systemd,
            name: "wt-host-x.service".into(),
            path: home.path().join("wt-host-x.service"),
            launcher: PathBuf::from("/x/bin/wt"),
            main_clone: PathBuf::from("/x/repo"),
            environment: BTreeMap::new(),
            log: PathBuf::from("/x/service.log"),
            uid: 501,
        };
        std::fs::write(&unit.path, "unit").unwrap();
        let commands = Recorded::default();
        let held = FileLock::try_acquire(&home.path().join(".cache/wt"), UNITS_LOCK, "uninstall")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ask_managed(
                home.path(),
                &unit,
                &commands,
                UnitAsk::Restart,
                LockWait::Never
            )
            .await
            .unwrap(),
            ManagedStart::Busy
        );
        assert!(commands.0.lock().unwrap().is_empty());
        // Uninstall removes the file and releases the lock while a command
        // waits for it.
        let path = unit.path.clone();
        let uninstall = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::fs::remove_file(path).unwrap();
            drop(held);
        });
        for ask in [UnitAsk::Restart, UnitAsk::Start] {
            assert_eq!(
                ask_managed(home.path(), &unit, &commands, ask, LockWait::Wait)
                    .await
                    .unwrap(),
                ManagedStart::Gone
            );
        }
        uninstall.await.unwrap();
        assert!(commands.0.lock().unwrap().is_empty());
        std::fs::write(&unit.path, "unit").unwrap();
        assert_eq!(
            ask_managed(
                home.path(),
                &unit,
                &commands,
                UnitAsk::Restart,
                LockWait::Wait
            )
            .await
            .unwrap(),
            ManagedStart::Asked
        );
        assert!(
            commands
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|call| call.contains("restart")),
            "{:?}",
            commands.0.lock().unwrap()
        );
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
        assert_eq!(state.phase, Phase::Serving, "an older service is serving");
    }

    /// A session pinned to an older build is not told to restart the
    /// service onto its own build: the installed build is what it would
    /// get, and what is already right.
    #[test]
    fn the_build_note_says_what_is_true_for_the_caller() {
        let installed = || Target::Installed("new".into());
        assert_eq!(
            build_note_for("old", "old", installed()),
            (true, "this build".into())
        );
        let (ok, note) = build_note_for("new", "old", installed());
        assert!(ok && note.contains("the installed one"), "{note}");
        let (ok, note) = build_note_for("older", "old", installed());
        assert!(
            !ok && note.contains("not the installed build new"),
            "{note}"
        );
        let (ok, note) = build_note_for("other", "dev", Target::Development);
        assert!(
            !ok && note.contains("replaces it with this build"),
            "{note}"
        );
    }
}
