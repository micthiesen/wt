//! Bounded, cancellable subprocess execution.
//!
//! A permit covers admission through process reaping and pipe cleanup. The
//! run timeout starts at admission; waiting for it has its own bound.
//! Every command owns a Unix process group so cancellation also reaches children
//! that inherited stdout/stderr. Intentional daemons must detach themselves.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use crate::admission::{Admission, Permit};
pub use crate::admission::{ProcessBudget, ProcessClass};
use crate::lock::{LockError, MachineSlot, MachineSlots};

/// Set on every `git` wt runs. The `git` shim in agent sessions asks wt
/// before `stash`, `checkout`, `switch`, `restore` and `reset`; wt's own
/// calls (a restack, `wt next`) are not an agent's and pass unasked.
pub const GIT_GUARD_ENV: &str = "WT_GIT_GUARD";

const TERMINATION_GRACE: Duration = Duration::from_millis(500);
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);
/// A subprocess that waited or ran this long is logged at info.
const SLOW_ADMISSION: Duration = Duration::from_secs(1);
const SLOW_RUN: Duration = Duration::from_secs(5);
/// The longest a whole-fleet read waits for its machine-wide turn before it
/// reads without one. A holder can be suspended, and waiters in different
/// processes are served in no order, so the wait must end on its own.
const FLEET_SCAN_WAIT: Duration = Duration::from_secs(10);
/// The longest a heavy command waits for a machine-wide slot before it runs
/// without one. Long enough to queue behind installs that take minutes.
const HEAVY_SLOT_WAIT: Duration = Duration::from_secs(10 * 60);
type StreamObserver = Arc<dyn Fn(ProcessStream, &[u8]) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct CommandSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    /// `None` removes a variable from the inherited environment.
    pub env: Vec<(OsString, Option<OsString>)>,
    pub input: Option<Vec<u8>>,
    /// Execution and output collection, counted from admission. With
    /// `run_to_completion`, this bounds admission only.
    pub timeout: Duration,
    /// The longest wait for admission. `None` uses the class default, a
    /// minute (fifteen for bulk work), so a command queued behind others
    /// fails only when the queue itself is stuck. A `heavy()` command also
    /// wants a machine-wide slot, for at most this long or ten minutes,
    /// after which it runs without one; each wait for the local permit in
    /// between has this bound of its own.
    pub admission_timeout: Option<Duration>,
    pub output_limit: usize,
    /// Explicit ownership transfer for desktop launchers/clipboard providers.
    /// Only a successful leader exit with closed pipes releases its children.
    /// Errors, cancellation and timeouts still terminate the entire group.
    pub preserve_children_on_success: bool,
}

impl CommandSpec {
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            input: None,
            timeout: Duration::from_secs(45),
            admission_timeout: None,
            output_limit: 16 * 1024 * 1024,
            preserve_children_on_success: false,
        }
    }

    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }
}

#[derive(Debug)]
pub struct ProcessOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// True when a streaming caller's bounded in-memory capture omitted bytes.
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub elapsed: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessStream {
    Stdout,
    Stderr,
}

impl ProcessOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// Nonzero exit is data until a caller requires success (for example,
    /// `git merge-base --is-ancestor` deliberately uses exit status as an answer).
    pub fn checked(self, program: impl AsRef<OsStr>) -> Result<Self, ProcessError> {
        if self.status.success() {
            Ok(self)
        } else {
            Err(ProcessError::Exit {
                program: program.as_ref().to_string_lossy().into_owned(),
                code: self.status.code(),
                stderr: self.stderr_text(),
                stdout: self.stdout_text(),
            })
        }
    }
}

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("{}", io_words(program, operation, source))]
    Io {
        program: String,
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("{program}: cancelled")]
    Cancelled { program: String },
    /// The run exceeded its timeout, or admission exceeded its bound; the
    /// duration is the bound that was reached.
    #[error("{program}: timed out after {timeout:?}")]
    Timeout { program: String, timeout: Duration },
    #[error("{program}: {stream} exceeded the {limit}-byte capture limit")]
    OutputLimit {
        program: String,
        stream: &'static str,
        limit: usize,
    },
    #[error("{program}: output pipes remained open after the process exited")]
    PipeDrain { program: String },
    #[error("{program}: streaming observer panicked")]
    ObserverPanicked { program: String },
    #[error("{program} exited {}: {stderr}", exit_words(*.code))]
    Exit {
        program: String,
        code: Option<i32>,
        stderr: String,
        stdout: String,
    },
}

fn io_words(program: &str, operation: &str, source: &io::Error) -> String {
    // The OS reports a missing program as ENOENT from spawn; a missing
    // working directory is reworded at the spawn site before it gets here.
    if operation == "spawn"
        && source.kind() == io::ErrorKind::NotFound
        && source.raw_os_error().is_some()
    {
        return missing_program(program);
    }
    format!("{program}: {operation}: {source}")
}

/// A program that could not be found, named as a person fixes it.
pub fn missing_program(program: &str) -> String {
    if program.contains('/') {
        return format!("{program} does not exist");
    }
    let hint = match program {
        "tmux" => "install it with your package manager (for example brew install tmux)",
        "gh" => "install the GitHub CLI (https://cli.github.com), then run gh auth login",
        "git" => "install Git with your package manager",
        _ => "install it or add its directory to PATH",
    };
    format!("{program} is not installed: {hint}")
}

/// Why a program could not start, for spawns outside [`ProcessRunner`].
pub fn spawn_error_words(
    program: &str,
    cwd: Option<&std::path::Path>,
    error: &io::Error,
) -> String {
    match missing_cwd(cwd, error) {
        Some(error) => format!("{program}: {error}"),
        None => io_words(program, "spawn", error),
    }
}

/// Spawn reports a missing working directory with the same ENOENT as a
/// missing program; say which it was.
fn missing_cwd(cwd: Option<&std::path::Path>, error: &io::Error) -> Option<io::Error> {
    let cwd = cwd?;
    (error.kind() == io::ErrorKind::NotFound && !cwd.exists()).then(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("working directory {} does not exist", cwd.display()),
        )
    })
}

/// An exit as a person reads it. No code means a signal ended the process.
fn exit_words(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("with status {code}"),
        None => "on a signal".into(),
    }
}

/// A handle on one subprocess budget. Clones and `with_class` handles share
/// the budget; the class says whose turn it is when the budget is contended.
#[derive(Clone)]
pub struct ProcessRunner {
    admission: Arc<Admission>,
    class: ProcessClass,
    /// Also take one of the budget's machine-wide heavy slots.
    heavy: bool,
}

impl ProcessRunner {
    /// One undivided FIFO pool of `max_active` subprocesses.
    pub fn new(max_active: std::num::NonZeroUsize) -> Self {
        Self::with_budget(ProcessBudget::flat(max_active))
    }

    /// A budget shared between classes. The handle starts as `Background`.
    pub fn with_budget(budget: ProcessBudget) -> Self {
        Self {
            admission: Admission::new(budget),
            class: ProcessClass::Background,
            heavy: false,
        }
    }

    /// The same budget, admitted as `class`.
    pub fn with_class(&self, class: ProcessClass) -> Self {
        Self {
            admission: Arc::clone(&self.admission),
            class,
            heavy: false,
        }
    }

    pub fn class(&self) -> ProcessClass {
        self.class
    }

    /// The handle for a long command that is light on the machine or already
    /// serialized elsewhere (an origin fetch): `Bulk`, so it holds one of the
    /// few bulk slots and never a reader's. Work a person is waiting on
    /// keeps its place.
    pub fn bulk(&self) -> Self {
        match self.class {
            ProcessClass::Interactive => self.clone(),
            _ => self.with_class(ProcessClass::Bulk),
        }
    }

    /// The handle for a long command that loads the machine (a checkout, a
    /// dependency install, a large delete): `bulk()`, and one of the heavy
    /// slots shared by every wt process when the budget has them. Each
    /// process has a budget of its own, so only those slots bound how many
    /// such commands run at once. Work a person is waiting on is exempt.
    pub fn heavy(&self) -> Self {
        match self.class {
            ProcessClass::Interactive => self.clone(),
            _ => Self {
                heavy: true,
                ..self.with_class(ProcessClass::Bulk)
            },
        }
    }

    /// Bound `heavy()` commands across every process sharing `slots`. Applies
    /// to every handle on this budget. The first setting stays.
    pub fn with_heavy_slots(self, slots: MachineSlots) -> Self {
        self.admission.set_heavy(slots);
        self
    }

    /// Bound whole-fleet reads across every process sharing `slots`. See
    /// [`Self::fleet_scan`]. Applies to every handle on this budget.
    pub fn with_fleet_scan_slots(self, slots: MachineSlots) -> Self {
        self.admission.set_fleet_scans(slots);
        self
    }

    /// Take a turn for one read of every checkout (a status per worktree),
    /// and hold the returned guard until the read ends. Each wt process has
    /// its own subprocess budget, so without this turn several agents
    /// listing the fleet at once multiply the load. A read someone is
    /// waiting on (`Interactive`, `Confirming`) never waits here, and neither
    /// does a budget with no fleet-scan slots. `None` also when cancelled
    /// (the read then fails on the same token) and when no turn came within
    /// ten seconds: the read then goes ahead without one.
    pub async fn fleet_scan(&self, cancellation: &CancellationToken) -> Option<MachineSlot> {
        if matches!(
            self.class,
            ProcessClass::Interactive | ProcessClass::Confirming
        ) {
            return None;
        }
        let slots = self.admission.fleet_scans()?;
        let started = Instant::now();
        let slot = match slots.acquire_within(FLEET_SCAN_WAIT, cancellation).await {
            Ok(slot) => slot,
            Err(LockError::Cancelled) => None,
            Err(error) => {
                tracing::warn!(target: "wt::process", %error, "fleet-scan slots unavailable; scanning without one");
                None
            }
        };
        let waited = started.elapsed();
        if waited >= SLOW_ADMISSION {
            tracing::info!(
                target: "wt::process",
                class = self.class.as_str(),
                wait_ms = waited.as_millis() as u64,
                acquired = slot.is_some(),
                "waited for a fleet-scan turn"
            );
        }
        slot
    }

    pub async fn run(
        &self,
        spec: CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessError> {
        // Pipe capture holds sizeable read buffers across awaits. Keep that
        // state on the heap once, rather than embedding it through every
        // service future up to a small-stack runtime worker.
        Box::pin(self.run_inner(spec, cancellation, None, false)).await
    }

    /// Complete an irreversible local mutation once its process starts.
    /// Admission uses `admission_timeout`, or else the command timeout, and
    /// the cancellation token. After
    /// spawn, neither can interrupt the child. Capture stays bounded and extra
    /// output is drained. The caller must retain this future through completion.
    pub async fn run_to_completion(
        &self,
        spec: CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessError> {
        Box::pin(self.run_inner(spec, cancellation, Some(Arc::new(|_, _| {})), true)).await
    }

    /// Run with bounded in-memory capture while forwarding every read chunk
    /// to a synchronous, non-blocking observer. Once either capture reaches
    /// `output_limit`, the remaining bytes are still drained and streamed but
    /// omitted from the returned buffer; the corresponding truncation flag is
    /// set. The observer must not block on I/O. A bounded `try_send` into an
    /// owned writer task is the intended use; a full queue may drop log chunks
    /// but cannot stall pipe draining or prevent cancellation/reaping.
    pub async fn run_streaming<F>(
        &self,
        spec: CommandSpec,
        cancellation: &CancellationToken,
        observer: F,
    ) -> Result<ProcessOutput, ProcessError>
    where
        F: Fn(ProcessStream, &[u8]) + Send + Sync + 'static,
    {
        Box::pin(self.run_inner(spec, cancellation, Some(Arc::new(observer)), false)).await
    }

    /// Wait for the local permit and, for a heavy command, a machine slot.
    /// Neither is held while waiting for the other: a slot kept idle behind
    /// this process's busy permits is one no other process can use, and a
    /// permit kept behind a full machine blocks this process's fetches. The
    /// slot is only ever tried, or awaited with no permit in hand. Past the
    /// slot bound the command runs on its permit alone.
    async fn admit(
        &self,
        cancellation: &CancellationToken,
        admission_timeout: Duration,
        label: &CommandLabel,
    ) -> Result<(Permit, Option<MachineSlot>), Stopped> {
        let slots = self.admission.heavy().filter(|_| self.heavy);
        let slot_bound = HEAVY_SLOT_WAIT.min(admission_timeout);
        let slot_deadline = Instant::now() + slot_bound;
        loop {
            let permit = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(Stopped::Cancelled),
                _ = tokio::time::sleep(admission_timeout) => return Err(Stopped::TimedOut),
                permit = self.admission.acquire(self.class) => permit,
            };
            let Some(slots) = slots else {
                return Ok((permit, None));
            };
            let unavailable = |error: LockError| {
                // The slots shed load; they guard no data. Unusable slot
                // files must not stop wt from running commands.
                tracing::warn!(target: "wt::process", %error, "machine slots unavailable; running without one");
            };
            match slots.try_acquire() {
                Ok(Some(slot)) => return Ok((permit, Some(slot))),
                Ok(None) => {}
                Err(error) => {
                    unavailable(error);
                    return Ok((permit, None));
                }
            }
            let remaining = slot_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::info!(
                    target: "wt::process",
                    program = %label.program,
                    wait_ms = slot_bound.as_millis() as u64,
                    "no machine slot came free; running the heavy command without one"
                );
                return Ok((permit, None));
            }
            drop(permit);
            match slots.acquire_within(remaining, cancellation).await {
                Ok(Some(slot)) => {
                    if let Some(permit) = self.admission.try_acquire(self.class) {
                        return Ok((permit, Some(slot)));
                    }
                    // The permit went to someone else meanwhile. Give the
                    // slot back and queue for a permit with nothing held.
                }
                Ok(None) => {}
                Err(LockError::Cancelled) => return Err(Stopped::Cancelled),
                Err(error) => unavailable(error),
            }
        }
    }

    async fn run_inner(
        &self,
        spec: CommandSpec,
        cancellation: &CancellationToken,
        observer: Option<StreamObserver>,
        complete_after_spawn: bool,
    ) -> Result<ProcessOutput, ProcessError> {
        let started = Instant::now();
        let program = spec.program.to_string_lossy().into_owned();
        let label = CommandLabel::new(&spec, self.class);
        let cancelled = || ProcessError::Cancelled {
            program: program.clone(),
        };
        let admission_timeout = spec.admission_timeout.unwrap_or(if complete_after_spawn {
            spec.timeout
        } else {
            self.class.admission_timeout()
        });
        let admitted = self
            .admit(cancellation, admission_timeout, &label)
            .await
            .map_err(|stopped| match stopped {
                Stopped::Cancelled => cancelled(),
                Stopped::TimedOut => ProcessError::Timeout {
                    program: program.clone(),
                    timeout: admission_timeout,
                },
            });
        let _admitted = match admitted {
            // Cancellation can arrive together with the permit. Do not launch
            // work whose caller already withdrew it.
            Ok(_) if cancellation.is_cancelled() => {
                label.report(started.elapsed(), None, "cancelled");
                return Err(cancelled());
            }
            Ok(admitted) => admitted,
            Err(error) => {
                label.report(started.elapsed(), None, outcome(&error));
                return Err(error);
            }
        };
        let admitted_at = Instant::now();
        let waited = admitted_at.duration_since(started);
        let deadline = admitted_at + spec.timeout;
        let timed_out = || ProcessError::Timeout {
            program: program.clone(),
            timeout: spec.timeout,
        };

        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .stdin(if spec.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        if std::path::Path::new(&spec.program).file_name() == Some(OsStr::new("git")) {
            command.env(GIT_GUARD_ENV, "off");
        }
        for (name, value) in &spec.env {
            if let Some(value) = value {
                command.env(name, value);
            } else {
                command.env_remove(name);
            }
        }
        #[cfg(unix)]
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(source) => {
                label.report(waited, Some(Duration::ZERO), "error");
                return Err(ProcessError::Io {
                    program: program.clone(),
                    operation: "spawn",
                    source: missing_cwd(spec.cwd.as_deref(), &source).unwrap_or(source),
                });
            }
        };
        let mut group = ProcessGroup::new(child.id());
        let stdout = child.stdout.take().expect("stdout requested as pipe");
        let stderr = child.stderr.take().expect("stderr requested as pipe");
        let stdin = child.stdin.take();
        let capture_program = program.clone();
        let stdout_observer = observer.clone();
        let stderr_observer = observer;
        let output_limit = spec.output_limit;
        let captures = async {
            let (stdout, stderr, ()) = tokio::try_join!(
                capture(
                    stdout,
                    output_limit,
                    "stdout",
                    ProcessStream::Stdout,
                    &capture_program,
                    stdout_observer,
                ),
                capture(
                    stderr,
                    output_limit,
                    "stderr",
                    ProcessStream::Stderr,
                    &capture_program,
                    stderr_observer,
                ),
                async {
                    if let (Some(mut stdin), Some(input)) = (stdin, spec.input) {
                        match stdin.write_all(&input).await {
                            // The child closed its input, usually by exiting
                            // early. Its exit status and stderr are the result.
                            Err(source) if source.kind() == io::ErrorKind::BrokenPipe => {}
                            result => result.map_err(|source| ProcessError::Io {
                                program: capture_program.clone(),
                                operation: "write stdin",
                                source,
                            })?,
                        }
                        // Dropping the pipe sends EOF before waiting for the child.
                    }
                    Ok(())
                },
            )?;
            Ok::<_, ProcessError>((stdout, stderr))
        };
        tokio::pin!(captures);
        let mut captured = None;
        let result = loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled(), if !complete_after_spawn => break Err(cancelled()),
                _ = tokio::time::sleep_until(deadline), if !complete_after_spawn => break Err(timed_out()),
                output = &mut captures, if captured.is_none() => {
                    match output {
                        Ok(output) => captured = Some(output),
                        Err(error) => break Err(error),
                    }
                }
                status = child.wait() => {
                    let status = match status {
                        Ok(status) => status,
                        Err(source) => break Err(ProcessError::Io {
                            program: program.clone(), operation: "wait", source,
                        }),
                    };
                    let output = match captured.take() {
                        Some(output) => Ok(output),
                        None => tokio::select! {
                            biased;
                            _ = cancellation.cancelled(), if !complete_after_spawn => Err(cancelled()),
                            _ = tokio::time::sleep_until(deadline), if !complete_after_spawn => Err(timed_out()),
                            output = timeout(PIPE_DRAIN_GRACE, &mut captures) => match output {
                                Ok(output) => output,
                                Err(_) => Err(ProcessError::PipeDrain { program: program.clone() }),
                            },
                        },
                    };
                    break output.map(|((stdout, stdout_truncated), (stderr, stderr_truncated))| ProcessOutput {
                        status, stdout, stderr, stdout_truncated, stderr_truncated,
                        elapsed: started.elapsed(),
                    });
                }
            }
        };
        if result.is_err() {
            terminate(&mut child, &group).await;
        } else if !spec.preserve_children_on_success
            || result.as_ref().is_ok_and(|output| !output.status.success())
        {
            // A leader can exit successfully while background children close
            // their pipes and keep running. They still belong to this command.
            // A service intentionally detached into its own group is unaffected.
            group.signal(libc::SIGKILL);
        }
        group.disarm();
        let ran = admitted_at.elapsed();
        tracing::debug!(
            program,
            wait_ms = waited.as_millis() as u64,
            elapsed_ms = ran.as_millis() as u64,
            success = result.is_ok(),
            "subprocess completed"
        );
        label.report(
            waited,
            Some(ran),
            match &result {
                Ok(output) if output.status.success() => "ok",
                Ok(_) => "exit",
                Err(error) => outcome(error),
            },
        );
        result
    }
}

/// Why admission ended without admitting.
enum Stopped {
    Cancelled,
    TimedOut,
}

fn outcome(error: &ProcessError) -> &'static str {
    match error {
        ProcessError::Cancelled { .. } => "cancelled",
        ProcessError::Timeout { .. } => "timeout",
        _ => "error",
    }
}

/// What a slow-subprocess record may say about a command: the program that
/// did the work, seen through `nice`, `taskpolicy` and `sh -c`, and one word
/// for what it did. That word is a subcommand or the file name of the script
/// an interpreter ran, and only when it looks like one: paths, refs, URLs,
/// message bodies and every other argument can hold private content and stay
/// out of the log.
struct CommandLabel {
    program: String,
    subcommand: Option<String>,
    class: ProcessClass,
}

impl CommandLabel {
    fn new(spec: &CommandSpec, class: ProcessClass) -> Self {
        let args: Vec<&str> = spec.args.iter().map_while(|arg| arg.to_str()).collect();
        let (program, subcommand) = match spec.program.to_str() {
            Some(program) => describe(program, &args),
            None => (base_name(&spec.program.to_string_lossy()).to_owned(), None),
        };
        Self {
            program,
            subcommand,
            class,
        }
    }

    /// `ran` is `None` for a command that was never admitted.
    fn report(&self, waited: Duration, ran: Option<Duration>, outcome: &'static str) {
        if waited < SLOW_ADMISSION && ran.is_none_or(|ran| ran < SLOW_RUN) {
            return;
        }
        tracing::info!(
            target: "wt::process",
            program = %self.program,
            subcommand = self.subcommand.as_deref(),
            class = self.class.as_str(),
            wait_ms = waited.as_millis() as u64,
            run_ms = ran.map(|ran| ran.as_millis() as u64),
            admitted = ran.is_some(),
            outcome,
            "slow subprocess"
        );
    }
}

/// The program a command line runs and the one word a log may name for it.
/// `args` stops at the first argument that is not UTF-8.
fn describe(program: &str, args: &[&str]) -> (String, Option<String>) {
    let name = base_name(program);
    let mut rest = args.iter().copied();
    // Options of a wrapper that take a separate value.
    let valued: &[&str] = match name {
        "git" => return (name.to_owned(), git_subcommand(args)),
        "nice" => &["-n"],
        "taskpolicy" => &["-d", "-g", "-c", "-t", "-l", "-m", "-j", "-P", "-S", "-p"],
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => {
            while let Some(arg) = rest.next() {
                if arg.starts_with('-') && arg.ends_with('c') && !arg.starts_with("--") {
                    let words: Vec<&str> = rest
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .map(|word| word.trim_matches(['"', '\'']))
                        .skip_while(|word| *word == "exec" || word.contains('='))
                        .collect();
                    return match words.split_first() {
                        Some((first, after)) if script_name(first).is_some() => {
                            describe(first, after)
                        }
                        _ => (name.to_owned(), None),
                    };
                }
                if !arg.starts_with('-') {
                    return (name.to_owned(), script_name(arg));
                }
            }
            return (name.to_owned(), None);
        }
        _ if is_interpreter(name) => {
            let script = rest.find(|arg| !arg.starts_with('-'));
            return (name.to_owned(), script.and_then(script_name));
        }
        _ => {
            let first = args.first().filter(|arg| command_word(arg));
            return (name.to_owned(), first.map(|&arg| arg.to_owned()));
        }
    };
    while let Some(arg) = rest.next() {
        if valued.contains(&arg) {
            rest.next();
        } else if !arg.starts_with('-') {
            let after: Vec<&str> = rest.collect();
            return describe(arg, &after);
        }
    }
    (name.to_owned(), None)
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_interpreter(name: &str) -> bool {
    let family = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    matches!(family, "python" | "node" | "ruby" | "perl" | "bun" | "deno")
}

/// The file name of a script path, when it reads as one.
fn script_name(path: &str) -> Option<String> {
    let name = base_name(path);
    let plain = (1..=64).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    plain.then(|| name.to_owned())
}

/// A subcommand name: short, lowercase, and hyphenated at most.
fn command_word(arg: &str) -> bool {
    arg.len() <= 32
        && !arg.starts_with('-')
        && !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
}

/// The first word after Git's global options, when it looks like a command
/// name. A global option's separate value (`-C <path>`) is skipped unread.
fn git_subcommand(args: &[&str]) -> Option<String> {
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        if matches!(
            arg,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--config-env"
                | "--super-prefix"
                | "--attr-source"
        ) {
            args.next();
        } else if !arg.starts_with('-') {
            return command_word(arg).then(|| arg.to_owned());
        }
    }
    None
}

impl Default for ProcessRunner {
    fn default() -> Self {
        Self::new(std::num::NonZeroUsize::new(8).expect("eight is nonzero"))
    }
}

async fn capture(
    mut reader: impl AsyncRead + Unpin,
    limit: usize,
    stream: &'static str,
    process_stream: ProcessStream,
    program: &str,
    observer: Option<StreamObserver>,
) -> Result<(Vec<u8>, bool), ProcessError> {
    let mut bytes = Vec::with_capacity(limit.min(8192));
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|source| ProcessError::Io {
                program: program.into(),
                operation: stream,
                source,
            })?;
        if read == 0 {
            return Ok((bytes, truncated));
        }
        if let Some(observer) = &observer {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer(process_stream, &buffer[..read]);
            }))
            .map_err(|_| ProcessError::ObserverPanicked {
                program: program.into(),
            })?;
        }
        let remaining = limit.saturating_sub(bytes.len());
        let captured = read.min(remaining);
        bytes.extend_from_slice(&buffer[..captured]);
        if captured < read {
            if observer.is_none() {
                return Err(ProcessError::OutputLimit {
                    program: program.into(),
                    stream,
                    limit,
                });
            }
            truncated = true;
        }
    }
}

struct ProcessGroup {
    pid: Option<u32>,
}

impl ProcessGroup {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }
    fn disarm(&mut self) {
        self.pid = None;
    }
    fn signal(&self, signal: i32) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            // SAFETY: spawn creates a group led by this child. A negative pid
            // targets that owned group. kill does not dereference pointers.
            unsafe {
                libc::kill(-(pid as i32), signal);
            }
        }
        #[cfg(not(unix))]
        let _ = signal;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // Last-resort cleanup when the caller aborts/drops the future, including
        // while graceful cancellation is itself waiting. Child also kills/reaps
        // its direct process through Tokio's kill_on_drop behavior.
        self.signal(libc::SIGKILL);
    }
}

async fn terminate(child: &mut Child, group: &ProcessGroup) {
    group.signal(libc::SIGTERM);
    let _ = timeout(TERMINATION_GRACE, child.wait()).await;
    // The leader may have exited while descendants are still alive.
    group.signal(libc::SIGKILL);
    let _ = child.start_kill();
    let _ = child.wait().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subcommand(args: &[&str]) -> Option<String> {
        git_subcommand(args)
    }

    fn label(program: &str, args: &[&str]) -> (String, Option<String>) {
        let label = CommandLabel::new(
            &CommandSpec::new(program).args(args.iter().copied()),
            ProcessClass::Background,
        );
        (label.program, label.subcommand)
    }

    #[tokio::test]
    async fn a_missing_program_reads_as_not_installed_and_a_missing_directory_as_itself() {
        let runner = ProcessRunner::default();
        let cancel = CancellationToken::new();
        let missing = runner
            .run(CommandSpec::new("tmux-not-installed-here"), &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            missing.to_string(),
            "tmux-not-installed-here is not installed: install it or add its directory to PATH"
        );
        assert!(missing_program("tmux").starts_with("tmux is not installed: install it"));
        let gone = std::env::temp_dir().join("wt-process-test-no-such-directory");
        let error = runner
            .run(CommandSpec::new("true").cwd(gone.clone()), &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "true: spawn: working directory {} does not exist",
                gone.display()
            )
        );
    }

    #[test]
    fn an_exit_reads_as_a_status_not_as_a_debug_value() {
        let exit = |code| ProcessError::Exit {
            program: "git".into(),
            code,
            stderr: "fatal: invalid reference: nope".into(),
            stdout: String::new(),
        };
        assert_eq!(
            exit(Some(128)).to_string(),
            "git exited with status 128: fatal: invalid reference: nope"
        );
        assert_eq!(
            exit(None).to_string(),
            "git exited on a signal: fatal: invalid reference: nope"
        );
    }

    #[test]
    fn a_slow_subprocess_record_names_the_git_subcommand_and_nothing_else() {
        assert_eq!(
            subcommand(&[
                "-C",
                "/private/checkout",
                "-c",
                "user.name=x",
                "status",
                "--",
                "secret"
            ])
            .as_deref(),
            Some("status")
        );
        assert_eq!(
            subcommand(&["--no-pager", "--git-dir", "private", "merge-base", "a", "b"]).as_deref(),
            Some("merge-base")
        );
        // A value this does not recognise as a command name is not logged.
        assert_eq!(subcommand(&["/private/checkout", "status"]), None);
        assert_eq!(subcommand(&["--version"]), None);
        let label = CommandLabel::new(
            &CommandSpec::new("/opt/private/bin/git")
                .args(["fetch", "https://token@example.invalid/x"]),
            ProcessClass::Bulk,
        );
        assert_eq!(
            (label.program.as_str(), label.subcommand.as_deref()),
            ("git", Some("fetch"))
        );
    }

    #[test]
    fn a_slow_subprocess_record_says_what_ran_through_wrappers_and_shells() {
        let named =
            |program: &str, word: Option<&str>| (program.to_owned(), word.map(str::to_owned));
        assert_eq!(
            label("/usr/bin/gh", &["api", "repos/o/r/actions/secrets"]),
            named("gh", Some("api"))
        );
        assert_eq!(
            label("wt", &["status", "-m", "Private note"]),
            named("wt", Some("status"))
        );
        assert_eq!(
            label(
                "python3",
                &["/Users/someone/scripts/tracker.py", "read", "COZ-1"]
            ),
            named("python3", Some("tracker.py"))
        );
        assert_eq!(
            label(
                "/bin/zsh",
                &[
                    "-lc",
                    r#"TOKEN=abc python3 "${HOME}/scripts/wt-stack.py" destroy"#
                ]
            ),
            named("python3", Some("wt-stack.py"))
        );
        assert_eq!(
            label("zsh", &["-c", "exec pnpm run dev --port 3000"]),
            named("pnpm", Some("run"))
        );
        assert_eq!(
            label(
                "/usr/sbin/taskpolicy",
                &[
                    "-c",
                    "utility",
                    "/usr/bin/nice",
                    "-n",
                    "10",
                    "/bin/rm",
                    "-rf",
                    "/private/x"
                ]
            ),
            named("rm", None)
        );
        assert_eq!(
            label(
                "taskpolicy",
                &["-b", "/usr/bin/nice", "-n", "10", "rift", "gc"]
            ),
            named("rift", Some("gc"))
        );
        // Arguments that are not plainly a word or a script name stay out.
        assert_eq!(
            label("curl", &["https://user:pw@example.invalid/"]),
            named("curl", None)
        );
        assert_eq!(
            label("python3", &["-c", "print('secret')"]),
            named("python3", None)
        );
        assert_eq!(
            label("sh", &["-c", "(cd /private/x && make)"]),
            named("sh", None)
        );
        assert_eq!(
            label("ssh", &["-o", "BatchMode=yes", "host"]),
            named("ssh", None)
        );
    }
}
