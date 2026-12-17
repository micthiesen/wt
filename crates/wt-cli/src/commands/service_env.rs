//! The environment of a wt service that launchd starts.
//!
//! A service a board spawns inherits that board's environment. One a
//! service manager starts gets the manager's minimal environment (on macOS
//! PATH=/usr/bin:/bin:/usr/sbin:/sbin and no shell exports), so before its
//! runtime or any thread starts it reads the user's login-shell environment
//! once and adopts it. See docs/architecture.md ("Terminal service").

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How long the login shell may take. An interactive login shell with a
/// heavy rc (oh-my-zsh, nvm, conda) takes well under two seconds; five
/// covers a slow one on a machine busy logging in, and keeps an rc that
/// hangs (on a network mount, a prompt) from holding the service, whose
/// starters wait about ten seconds for it to answer.
pub(crate) const CAPTURE_BOUND: Duration = Duration::from_secs(5);
/// What the shell prints is bounded too: an environment is kilobytes.
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
const BEGIN: &str = "__WT_LOGIN_ENVIRONMENT_BEGIN__";
const END: &str = "__WT_LOGIN_ENVIRONMENT_END__";
/// Carries how the environment was made across a restart in place, which
/// keeps the process environment: the successor adopts it instead of
/// asking the shell again.
const MARKER_ENV: &str = "WT_SERVICE_ENVIRONMENT";

/// Where the service's environment came from, as status and doctor say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// Spawned by a board or a shell: their environment, unchanged.
    Inherited,
    LoginShell,
    /// The capture failed; the manager's environment with the launcher's
    /// directory on PATH.
    Minimal(String),
}

impl Source {
    pub fn describe(&self) -> String {
        match self {
            Self::Inherited => "inherited from whoever started it".into(),
            Self::LoginShell => "login shell".into(),
            Self::Minimal(why) => format!("minimal (capture failed: {why})"),
        }
    }

    fn encode(&self) -> String {
        match self {
            Self::Inherited => "inherited".into(),
            Self::LoginShell => "login".into(),
            Self::Minimal(why) => format!("minimal:{why}"),
        }
    }

    fn decode(text: &str) -> Self {
        match text {
            "login" => Self::LoginShell,
            "inherited" => Self::Inherited,
            other => Self::Minimal(
                other
                    .strip_prefix("minimal:")
                    .unwrap_or("unknown")
                    .to_owned(),
            ),
        }
    }
}

static SOURCE: OnceLock<Source> = OnceLock::new();

/// This process's environment source.
pub(crate) fn source() -> Source {
    SOURCE.get().cloned().unwrap_or(Source::Inherited)
}

/// The variable a successor started in place needs to keep this source.
pub(crate) fn successor_marker() -> Option<(&'static str, String)> {
    SOURCE.get().map(|source| (MARKER_ENV, source.encode()))
}

/// Read the login shell's environment and adopt it, or fall back to the
/// manager's with the launcher's directory on PATH. Once per process start;
/// a restart in place adopts what its predecessor found.
///
/// # Safety
/// No other thread may exist: the process environment is not synchronized.
pub(crate) unsafe fn adopt_login_environment() {
    if let Some(marker) = std::env::var_os(MARKER_ENV) {
        // SAFETY: the caller guarantees a single thread.
        unsafe { std::env::remove_var(MARKER_ENV) };
        let _ = SOURCE.set(Source::decode(&marker.to_string_lossy()));
        return;
    }
    let current: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let shell = login_shell(&current);
    let captured = capture(&shell, &base(&current, &shell), CAPTURE_BOUND)
        .and_then(|captured| usable(captured, &shell));
    let source = match captured {
        Ok(captured) => {
            for (name, value) in imports(&captured) {
                // SAFETY: the caller guarantees a single thread.
                unsafe { std::env::set_var(name, value) };
            }
            Source::LoginShell
        }
        Err(why) => {
            let path = fallback_path(
                std::env::var_os("PATH").as_deref(),
                launcher_dir().as_deref(),
            );
            // SAFETY: the caller guarantees a single thread.
            unsafe { std::env::set_var("PATH", path) };
            Source::Minimal(why)
        }
    };
    // service.log is this process's stderr: what it runs with, for whoever
    // wonders why a tool is or is not found.
    eprintln!(
        "wt service: environment: {} ({}); PATH={}",
        source.describe(),
        shell.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _ = SOURCE.set(source);
}

/// A capture without a PATH (an `env` that printed nothing) would leave
/// the service with less than the minimal environment: a failure.
fn usable(
    captured: Vec<(OsString, OsString)>,
    shell: &Path,
) -> Result<Vec<(OsString, OsString)>, String> {
    if captured
        .iter()
        .any(|(name, value)| name == "PATH" && !value.is_empty())
    {
        Ok(captured)
    } else {
        Err(format!("{} printed no PATH", shell.display()))
    }
}

/// The user's login shell: `SHELL`, else the password database's.
fn login_shell(current: &[(OsString, OsString)]) -> PathBuf {
    if let Some((_, shell)) = current
        .iter()
        .find(|(name, value)| name == "SHELL" && !value.is_empty())
    {
        return PathBuf::from(shell);
    }
    passwd_field(|entry| entry.pw_shell)
        .filter(|shell| !shell.is_empty())
        .map_or_else(|| PathBuf::from("/bin/sh"), PathBuf::from)
}

fn passwd_field(field: impl Fn(&libc::passwd) -> *mut libc::c_char) -> Option<OsString> {
    // SAFETY: getpwuid returns null or a pointer to a static entry, read at
    // once on the only thread; the field is a NUL-terminated string.
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() {
            return None;
        }
        let value = field(&*entry);
        if value.is_null() {
            return None;
        }
        Some(OsStr::from_bytes(std::ffi::CStr::from_ptr(value).to_bytes()).to_owned())
    }
}

/// The shell starts clean: its rc files build the environment, nothing the
/// manager set leaks into what is read back.
fn base(current: &[(OsString, OsString)], shell: &Path) -> Vec<(OsString, OsString)> {
    let get = |key: &str| {
        current
            .iter()
            .find(|(name, value)| name == key && !value.is_empty())
            .map(|(_, value)| value.clone())
    };
    let user = get("USER")
        .or_else(|| get("LOGNAME"))
        .or_else(|| passwd_field(|entry| entry.pw_name));
    let home = get("HOME").or_else(|| passwd_field(|entry| entry.pw_dir));
    let mut base = Vec::new();
    if let Some(home) = home {
        base.push(("HOME".into(), home));
    }
    if let Some(user) = user {
        base.push(("USER".into(), user.clone()));
        base.push(("LOGNAME".into(), user));
    }
    base.push(("SHELL".into(), shell.as_os_str().to_owned()));
    base.push(("PATH".into(), SYSTEM_PATH.into()));
    base.push(("TERM".into(), "dumb".into()));
    base
}

/// Run `shell -l -i -c` printing the environment between markers, NUL
/// separated, within `bound`. Noise its rc files print before or after
/// the markers is ignored.
fn capture(
    shell: &Path,
    base: &[(OsString, OsString)],
    bound: Duration,
) -> Result<Vec<(OsString, OsString)>, String> {
    use std::os::unix::process::CommandExt as _;
    // /usr/bin/printf and env: an rc may redefine either name, and a
    // shell's own printf may not write NUL.
    let script = format!(
        "/usr/bin/printf '\\0%s\\0' {BEGIN}; /usr/bin/env -0; /usr/bin/printf '%s\\0' {END}"
    );
    let mut command = std::process::Command::new(shell);
    command
        .args(["-l", "-i", "-c", &script])
        .env_clear()
        .envs(base.iter().map(|(name, value)| (name, value)))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some((_, home)) = base.iter().find(|(name, _)| name == "HOME") {
        command.current_dir(home);
    }
    // SAFETY: setsid is async-signal-safe and touches only the child. A
    // session of its own has no controlling terminal, so an interactive
    // shell cannot stop for one, and its process group is ended whole on
    // a timeout.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not run {}: {error}", shell.display()))?;
    let mut stdout = child.stdout.take().expect("piped");
    let fd = stdout.as_raw_fd();
    // SAFETY: fd is the open pipe this process just took.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let kill = |child: &mut std::process::Child| {
        // SAFETY: the child leads its own process group (setsid).
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = child.wait();
    };
    let deadline = Instant::now() + bound;
    let end = format!("\0{END}\0");
    let mut output = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    let mut eof = false;
    // Done at the end marker, not at EOF: something the rc started in the
    // background may hold the pipe open after the shell has exited.
    while !contains(&output, end.as_bytes()) && !eof {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            kill(&mut child);
            return Err(format!(
                "{} did not finish within {}s",
                shell.display(),
                bound.as_secs()
            ));
        }
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = i32::try_from(left.as_millis().min(100)).unwrap_or(100);
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut poll, 1, wait) };
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(read) => {
                    output.extend_from_slice(&buffer[..read]);
                    if output.len() > OUTPUT_LIMIT {
                        kill(&mut child);
                        return Err(format!(
                            "{} printed more than {} MiB",
                            shell.display(),
                            OUTPUT_LIMIT / (1024 * 1024)
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    kill(&mut child);
                    return Err(format!("reading {}: {error}", shell.display()));
                }
            }
        }
    }
    // A logout script may still run; what it does is not needed.
    let settle = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < settle => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                kill(&mut child);
                break;
            }
        }
    }
    parse(&output).ok_or_else(|| {
        format!(
            "{} did not print its environment (exit before the end marker)",
            shell.display()
        )
    })
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The variables between the markers; `None` when the end marker is
/// missing (the shell was cut off).
fn parse(output: &[u8]) -> Option<Vec<(OsString, OsString)>> {
    let begin = format!("\0{BEGIN}\0");
    let start = output
        .windows(begin.len())
        .rposition(|window| window == begin.as_bytes())?
        + begin.len();
    let mut variables = Vec::new();
    for entry in output[start..].split(|byte| *byte == 0) {
        if entry == END.as_bytes() {
            return Some(variables);
        }
        let Some(equals) = entry.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        if equals == 0 {
            continue;
        }
        variables.push((
            OsStr::from_bytes(&entry[..equals]).to_owned(),
            OsStr::from_bytes(&entry[equals + 1..]).to_owned(),
        ));
    }
    None
}

/// Whether a variable describes a terminal, another program's session or
/// one wt process: true of the login shell that printed it, and of the
/// board that spawns a service, never of the service. The engine reads none
/// of them for itself: `WT_AGENT` names the session a CLI runs in, and
/// the launcher's variables describe the build it started (a service that
/// runs through the launcher gets its own).
pub(crate) fn excluded(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "PWD",
        "OLDPWD",
        "SHLVL",
        "_",
        "COLUMNS",
        "LINES",
        "SSH_TTY",
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "WT_AGENT",
        wt_launcher::BUILD_ID_ENV,
        wt_launcher::LAUNCHED_BUILD_ID_ENV,
        wt_launcher::INSTALL_VERSION_ENV,
        wt_launcher::TARGET_ENV,
        wt_launcher::BOOT_ATTEMPT_TOKEN_ENV,
        MARKER_ENV,
    ];
    // TMUX_TMPDIR is configuration, not a terminal's: it says where wt's
    // private tmux server lives, which boards started from the same shell
    // look for in the same place.
    name.starts_with("TERM")
        || (name.starts_with("TMUX") && name != "TMUX_TMPDIR")
        || NAMES.contains(&name)
}

/// Whether the manager's value stands: its agent socket, temporary
/// directory and XPC context belong to this login session, and the unit's
/// pinned selectors name the configuration the unit was installed for.
fn kept(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "SSH_AUTH_SOCK",
        "TMPDIR",
        "HOME",
        "XDG_CONFIG_HOME",
        "WT_CONFIG",
        "WT_REPO_CONFIG",
        wt_config::REPO_ENV,
        wt_launcher::INSTALL_ROOT_ENV,
    ];
    name.starts_with("XPC_") || NAMES.contains(&name)
}

/// What of the captured environment the service takes.
fn imports(captured: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
    captured
        .iter()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            !excluded(&name) && !kept(&name)
        })
        .cloned()
        .collect()
}

/// The launcher's directory, so `wt` itself is found by what the service
/// runs even with the system PATH.
fn launcher_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    // <root>/versions/<version>/bin/wt -> <root>/bin
    let versions = exe.parent()?.parent()?.parent()?;
    if versions.file_name()? == "versions" {
        return Some(versions.parent()?.join("bin"));
    }
    exe.parent().map(Path::to_owned)
}

fn fallback_path(current: Option<&OsStr>, launcher: Option<&Path>) -> OsString {
    let mut seen = std::collections::BTreeSet::new();
    let entries = launcher
        .map(Path::to_owned)
        .into_iter()
        .chain(std::env::split_paths(
            current.unwrap_or(OsStr::new(SYSTEM_PATH)),
        ))
        .filter(|entry| seen.insert(entry.clone()));
    std::env::join_paths(entries).unwrap_or_else(|_| SYSTEM_PATH.into())
}

#[cfg(test)]
#[path = "service_env_tests.rs"]
mod tests;
