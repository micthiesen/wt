//! The wt service's lifecycle decisions, kept pure so each is decided in
//! one place and tested as a table: what a board does about the service it
//! reached (skew), how a board that lost the service gets it back
//! (reconnect), and when an idle service leaves. The processes, sockets and
//! timers that act on them live in `wt_host::terminal_client` and
//! `wt_cli::commands::service`. See docs/architecture.md ("Terminal
//! service").

use std::time::Duration;

use crate::terminal_protocol::ServiceManager;

/// The build a board should be: the one `wt` starts now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The board runs from an install, whose current build is this.
    Installed(String),
    /// A development binary: its own build is the target.
    Development,
}

impl Target {
    pub fn build<'a>(&'a self, own: &'a str) -> &'a str {
        match self {
            Self::Installed(build) => build,
            Self::Development => own,
        }
    }
}

/// What a board knows when the service answers it.
#[derive(Clone, Copy, Debug)]
pub struct SkewInput<'a> {
    pub board_build: &'a str,
    pub service_build: &'a str,
    pub target: &'a Target,
    /// The board is starting, not reconnecting.
    pub starting: bool,
    pub board_config: &'a str,
    pub service_config: &'a str,
    pub manager: ServiceManager,
}

/// What the board does about the service it reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skew {
    /// Use it.
    Connect,
    /// Ask it to restart, then start it on this build and configuration.
    Restart(RestartReason),
    /// A managed service runs another build and this is a development
    /// binary: restarting it would put the development build under the
    /// manager. Run in-process instead (`WT_SERVICE=off`).
    RefuseManaged { service_build: String },
    /// This board is not the build `wt` starts now (`wt update` ran):
    /// the board should become the target build.
    Reexec { target_build: String },
    /// A reconnecting board on the target build found another build
    /// serving: two builds must not take turns restarting the service.
    OtherBuild,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartReason {
    Configuration,
    Build,
}

impl RestartReason {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Configuration => "a board started with another configuration",
            Self::Build => "a board started on another build",
        }
    }
}

/// The skew rules. Only a starting board changes the service; a
/// reconnecting one adapts to it or stays away.
pub fn decide(input: SkewInput<'_>) -> Skew {
    let target = input.target.build(input.board_build);
    if input.service_build == input.board_build {
        if input.starting && input.service_config != input.board_config {
            return Skew::Restart(RestartReason::Configuration);
        }
        return Skew::Connect;
    }
    if input.board_build != target {
        return Skew::Reexec {
            target_build: target.to_owned(),
        };
    }
    if !input.starting {
        return Skew::OtherBuild;
    }
    if input.manager != ServiceManager::None && *input.target == Target::Development {
        return Skew::RefuseManaged {
            service_build: input.service_build.to_owned(),
        };
    }
    Skew::Restart(RestartReason::Build)
}

/// The first wait after a lost connection, doubled up to [`BACKOFF_MAX`].
pub const BACKOFF_FIRST: Duration = Duration::from_millis(100);
pub const BACKOFF_MAX: Duration = Duration::from_secs(2);
/// How long a board waits for whoever restarted the service to start it
/// again before it starts the service itself. Also the least time between
/// two starts by one board, so a service that cannot start is not spawned
/// in a loop.
pub const START_AFTER: Duration = Duration::from_secs(10);
/// How long a board waits after a restart goodbye before it starts the
/// service itself. A restart in place execs the stable launcher, which may
/// probe a freshly installed build for up to its probe timeout before the
/// successor binds the socket.
pub const RESTART_GRACE: Duration = Duration::from_secs(wt_launcher::PROBE_TIMEOUT.as_secs() + 5);

/// How the connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loss {
    /// No goodbye: the service crashed or was killed.
    Crashed,
    /// `Goodbye { Restart }`: whoever asked starts it again.
    Restarting,
    /// `Goodbye { Shutdown }`: someone stopped it on purpose.
    Stopped,
}

/// What one reconnect attempt found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Attempt {
    /// Nothing listens on the socket.
    Absent,
    /// Something listens but did not serve this board (no answer, a
    /// refusal while it drains).
    Busy,
    /// The service answered; [`decide`] said this about it.
    Answered(Skew),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    /// Try again after this long; first start the service if `start`.
    Retry { after: Duration, start: bool },
    /// Use the connection.
    Adopt,
    /// Give up: stay disconnected, showing this.
    Stay(&'static str),
    /// Stay disconnected, showing this, and become the build `wt` starts
    /// now (re-exec the stable launcher) once no layer holds the terminal.
    Relaunch(&'static str),
}

/// The board's reconnect state after a lost connection. Times are offsets
/// on one monotonic clock, so the rules are tested without waiting.
#[derive(Clone, Debug)]
pub struct Reconnect {
    loss: Loss,
    lost_at: Duration,
    delay: Duration,
    started_at: Option<Duration>,
}

impl Reconnect {
    pub fn new(loss: Loss, now: Duration) -> Self {
        Self {
            loss,
            lost_at: now,
            delay: BACKOFF_FIRST,
            started_at: None,
        }
    }

    pub fn loss(&self) -> Loss {
        self.loss
    }

    /// What the board shows while it reconnects.
    pub fn notice(&self) -> &'static str {
        match self.loss {
            Loss::Crashed => "the wt service stopped unexpectedly; reconnecting",
            Loss::Restarting => "the wt service is restarting; reconnecting",
            Loss::Stopped => "the wt service was stopped (wt service start)",
        }
    }

    pub fn after(&mut self, attempt: Attempt, now: Duration) -> Next {
        match attempt {
            Attempt::Answered(Skew::Connect) => return Next::Adopt,
            Attempt::Answered(Skew::OtherBuild | Skew::RefuseManaged { .. }) => {
                return Next::Stay("the wt service runs another build; restart wt");
            }
            Attempt::Answered(Skew::Reexec { .. }) => {
                return Next::Relaunch(RELAUNCH_NOTICE);
            }
            // A reconnecting board never restarts the service; while the
            // service decides, it is as good as busy.
            Attempt::Answered(Skew::Restart(_)) | Attempt::Busy => {}
            Attempt::Absent => {}
        }
        let start = attempt == Attempt::Absent && self.may_start(now);
        if start {
            self.started_at = Some(now);
        }
        let after = self.delay;
        self.delay = (self.delay * 2).min(BACKOFF_MAX);
        Next::Retry { after, start }
    }

    fn may_start(&self, now: Duration) -> bool {
        let rested = self
            .started_at
            .is_none_or(|at| now.saturating_sub(at) >= START_AFTER);
        match self.loss {
            Loss::Crashed => rested,
            Loss::Restarting => now.saturating_sub(self.lost_at) >= RESTART_GRACE && rested,
            Loss::Stopped => false,
        }
    }
}

/// What a board shows once it knows it must become the installed build.
pub const RELAUNCH_NOTICE: &str = "wt was updated; this board restarts on the new build";
/// What a board shows when it could not become the installed build.
pub const RELAUNCH_FAILED: &str = "wt was updated; quit and start wt again to use the new build";

/// What `wt service reconcile` does about one running service after an
/// install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reconcile {
    /// It runs the installed build already.
    Current,
    /// It was started from a development binary, or from another install:
    /// restarting it would run that again, not the installed build.
    NotThisInstall,
    /// It is stopping on its own; whoever starts it next uses the installed
    /// build.
    Stopping,
    /// Restart it in place; its launcher runs the installed build.
    Restart { from: String, to: String },
}

/// `running` is what the service says of itself; `installed` the build
/// the install now starts and `install_root` that install's root.
pub fn reconcile(
    running_build: &str,
    running_root: Option<&str>,
    stopping: bool,
    installed: &str,
    install_root: &str,
) -> Reconcile {
    if running_build == installed {
        return Reconcile::Current;
    }
    if stopping {
        return Reconcile::Stopping;
    }
    if running_root != Some(install_root) {
        return Reconcile::NotThisInstall;
    }
    Reconcile::Restart {
        from: running_build.to_owned(),
        to: installed.to_owned(),
    }
}

/// Whether a board starts wt's private tmux server itself. Only for a
/// service a manager started: that service runs outside the user's
/// terminal (on macOS, as its own identity to the privacy controls), and a
/// tmux server it started would give every session its context. A board
/// runs in the terminal, so a server it starts carries the terminal's. A
/// spawned service already has the board's context.
pub fn board_starts_tmux(manager: ServiceManager, server_answers: bool) -> bool {
    manager != ServiceManager::None && !server_answers
}

/// Whether the service leaves once idle. A manager would start it straight
/// back (launchd's `KeepAlive`, systemd's `Restart=always`), so a managed
/// service keeps running whatever `keep_running` says.
pub fn keeps_running(keep_running: bool, manager: ServiceManager) -> bool {
    keep_running || manager != ServiceManager::None
}

/// How long a service with `keep_running = false` stays up with no board.
pub const LINGER: Duration = Duration::from_secs(30);

/// When an idle service that need not keep running leaves.
#[derive(Clone, Debug, Default)]
pub struct Idle {
    since: Option<Duration>,
}

impl Idle {
    /// Whether the service should exit now, given what it serves at `now`.
    pub fn observe(
        &mut self,
        keep_running: bool,
        boards: usize,
        in_flight: usize,
        now: Duration,
        linger: Duration,
    ) -> bool {
        if keep_running || boards > 0 || in_flight > 0 {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        now.saturating_sub(since) >= linger
    }
}

/// How often a service checks that its socket and state directory are
/// still its own.
pub const SELF_CHECK_EVERY: Duration = Duration::from_secs(30);

/// What a service sees of the files it serves from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Footing {
    /// The file system identity (device, inode) of what is at the socket
    /// path now, if anything.
    pub socket: Option<(u64, u64)>,
    pub state_dir: bool,
}

/// Why the service must leave, when its footing is gone: a fixture or
/// state directory was deleted, or another service took the socket path.
pub fn lost_footing(now: Footing, bound: (u64, u64)) -> Option<&'static str> {
    if !now.state_dir {
        return Some("its state directory is gone");
    }
    match now.socket {
        None => Some("its socket was removed"),
        Some(identity) if identity != bound => Some("its socket path now names another socket"),
        Some(_) => None,
    }
}

#[cfg(test)]
#[path = "service_lifecycle_tests.rs"]
mod tests;
