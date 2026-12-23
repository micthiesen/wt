//! Starting the wt service at login: a per-repository launchd agent that
//! runs the stable launcher with `service run --manager launchd`, and the
//! launchd operations the service lifecycle uses once one is installed. From
//! then on only launchd starts the service: one a board spawned would hold
//! the lock launchd's needs.
//!
//! macOS's privacy controls (TCC) hold a service launchd starts responsible
//! for itself: access to Desktop, Documents, Downloads or iCloud Drive and
//! control of a browser are granted to the wt binary, not the terminal.
//! Releases are only ad-hoc signed, which macOS identifies by hash, so a grant
//! does not survive an update.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;
use wt_platform::process::{CommandSpec, ProcessRunner};

/// How long launchd may take to stop the job (`ExitTimeOut`). The service
/// drains accepted work before it exits, the same minute `wt service stop`
/// waits for, plus margin; launchd's default (20 s) would kill a drain early.
pub(crate) const EXIT_TIMEOUT: Duration = Duration::from_secs(70);
/// Bounds every launchd command. `bootout` waits for the job to exit, so this outlasts [`EXIT_TIMEOUT`].
const COMMAND_TIMEOUT: Duration = Duration::from_secs(90);
/// Beyond [`EXIT_TIMEOUT`], how long launchd may take to drop a job it
/// killed at that timeout.
const UNLOAD_MARGIN: Duration = Duration::from_secs(10);
const UNLOAD_POLL: Duration = Duration::from_millis(200);

/// One repository's unit, whether or not it is installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unit {
    /// The launchd label.
    pub name: String,
    /// The plist.
    pub path: PathBuf,
    pub launcher: PathBuf,
    pub main_clone: PathBuf,
    pub environment: BTreeMap<String, String>,
    pub log: PathBuf,
    pub uid: u32,
}

impl Unit {
    /// The unit for the service whose state directory digest is `digest`;
    /// `None` off macOS.
    pub fn new(
        home: &Path,
        digest: &str,
        launcher: PathBuf,
        main_clone: PathBuf,
        environment: BTreeMap<String, String>,
        log: PathBuf,
    ) -> Option<Self> {
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        if !cfg!(target_os = "macos") {
            return None;
        }
        let name = format!("com.wt.host.{digest}");
        let path = home
            .join("Library/LaunchAgents")
            .join(format!("{name}.plist"));
        Some(Self {
            name,
            path,
            launcher,
            main_clone,
            environment,
            log,
            uid,
        })
    }

    pub fn installed(&self) -> bool {
        self.path.is_file()
    }

    /// What the job runs after the launcher.
    fn arguments(&self) -> [&'static str; 4] {
        ["service", "run", "--manager", "launchd"]
    }

    /// The plist as `install` writes it.
    pub fn render(&self) -> String {
        let string = |value: &str| format!("<string>{}</string>", xml_escape(value));
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n",
        );
        let mut key = |name: &str, value: String| {
            out.push_str(&format!("\t<key>{name}</key>\n\t{value}\n"));
        };
        key("Label", string(&self.name));
        let arguments = std::iter::once(self.launcher.to_string_lossy().into_owned())
            .chain(self.arguments().map(str::to_owned))
            .map(|argument| format!("\t\t{}\n", string(&argument)))
            .collect::<String>();
        key(
            "ProgramArguments",
            format!("<array>\n{arguments}\t</array>"),
        );
        key(
            "WorkingDirectory",
            string(&self.main_clone.to_string_lossy()),
        );
        let environment = self
            .environment
            .iter()
            .map(|(name, value)| {
                format!(
                    "\t\t<key>{}</key>\n\t\t{}\n",
                    xml_escape(name),
                    string(value)
                )
            })
            .collect::<String>();
        key(
            "EnvironmentVariables",
            format!("<dict>\n{environment}\t</dict>"),
        );
        key("RunAtLoad", "<true/>".into());
        // Restarted after a crash (a non-zero exit or a signal) only. A
        // deliberate exit 0 (another service holds the lock, its state
        // directory is gone, a Shutdown) would otherwise be restarted every
        // 10 s, each start running the login shell first.
        key(
            "KeepAlive",
            "<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>".into(),
        );
        // Boards wait on this process for every action: launchd must not
        // throttle it as background work.
        key("ProcessType", string("Interactive"));
        // Only the GUI login session, whose privacy context and keychain
        // the user's own terminal shares.
        key("LimitLoadToSessionType", string("Aqua"));
        key(
            "ExitTimeOut",
            format!("<integer>{}</integer>", EXIT_TIMEOUT.as_secs()),
        );
        key("StandardOutPath", string(&self.log.to_string_lossy()));
        key("StandardErrorPath", string(&self.log.to_string_lossy()));
        out.push_str("</dict>\n</plist>\n");
        out
    }

    /// Whether the plist on disk provably runs this repository's service.
    /// Reads it with `plutil` (through `commands`).
    pub async fn ownership(&self, commands: &impl Commands) -> Ownership {
        match self.job(commands).await {
            Ok(job) => job_ownership(&job, self),
            Err(why) => Ownership::Unidentifiable(why),
        }
    }

    async fn job(&self, commands: &impl Commands) -> Result<Job, String> {
        let output = commands
            .run(
                "plutil",
                vec![
                    "-convert".into(),
                    "json".into(),
                    "-o".into(),
                    "-".into(),
                    self.path.to_string_lossy().into_owned(),
                ],
            )
            .await;
        match output {
            Ok(output) if output.ok => match serde_json::from_str(&output.stdout) {
                Ok(parsed) => plist_job(&parsed),
                Err(error) => Err(format!("unreadable plist: {error}")),
            },
            Ok(output) => Err(format!(
                "plutil could not read it: {}",
                output.stderr.trim()
            )),
            Err(error) => Err(format!("{error:#}")),
        }
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self) -> String {
        format!("gui/{}/{}", self.uid, self.name)
    }

    /// Whether launchd has the job loaded.
    pub async fn loaded(&self, commands: &impl Commands) -> Result<bool> {
        let output = commands
            .run("launchctl", vec!["print".into(), self.target()])
            .await?;
        Ok(output.ok)
    }

    /// Make the manager run the service now: load it if needed, else start
    /// it. Starting a running job does nothing.
    pub async fn start(&self, commands: &impl Commands) -> Result<()> {
        if self.loaded(commands).await? {
            self.launchctl(commands, &["kickstart", &self.target()])
                .await
        } else {
            self.bootstrap(commands).await
        }
    }

    /// Have an installed unit loaded and running, as `install` leaves it,
    /// without unloading it.
    pub async fn ensure(&self, commands: &impl Commands) -> Result<()> {
        self.start(commands).await
    }

    /// Stop the service so the manager does not bring it back: until the
    /// next login, or until [`Self::start`].
    pub async fn stop(&self, commands: &impl Commands) -> Result<()> {
        if self.loaded(commands).await? {
            self.bootout(commands).await
        } else {
            Ok(())
        }
    }

    /// Stop the service and have the manager start it again.
    pub async fn restart(&self, commands: &impl Commands) -> Result<()> {
        // Not `kickstart -k`, which kills the job outright: `bootout` sends
        // SIGTERM and allows `ExitTimeOut`, so the service drains accepted
        // work first.
        self.stop(commands).await?;
        self.start(commands).await
    }

    /// Load a freshly written unit and start it.
    pub async fn load(&self, commands: &impl Commands) -> Result<()> {
        self.bootstrap(commands).await
    }

    /// Stop the service and forget the unit, before its file is rewritten
    /// or removed.
    pub async fn unload(&self, commands: &impl Commands) -> Result<()> {
        if self.loaded(commands).await? {
            self.bootout(commands)
                .await
                .with_context(|| format!("{} was left in place", self.path.display()))?;
        }
        Ok(())
    }

    /// Unload the job and wait until launchd has let it go. `bootout`
    /// returns at once while the job drains (up to `ExitTimeOut`), and
    /// launchd refuses to bootstrap, and ignores a kickstart of, a job it
    /// still lists: a restart, reinstall or uninstall that went on at once
    /// would leave the service stopped or fail.
    async fn bootout(&self, commands: &impl Commands) -> Result<()> {
        if let Err(error) = self.launchctl(commands, &["bootout", &self.target()]).await {
            // Gone between the caller's check and the bootout (exit 3):
            // unloaded is what was asked.
            if self.loaded(commands).await? {
                return Err(error);
            }
        }
        self.wait_unloaded(commands, UNLOAD_POLL).await
    }

    async fn wait_unloaded(&self, commands: &impl Commands, poll: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + EXIT_TIMEOUT + UNLOAD_MARGIN;
        while self.loaded(commands).await? {
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "launchd still lists {} {}s after bootout",
                    self.name,
                    (EXIT_TIMEOUT + UNLOAD_MARGIN).as_secs()
                );
            }
            tokio::time::sleep(poll).await;
        }
        Ok(())
    }

    /// Whether launchd has no GUI session for this user to load the unit
    /// into (a login over ssh with nobody logged in at the screen). The
    /// unit loads only into that session, whose privacy context the user's
    /// own terminal shares, so no manager can start the service then.
    pub async fn no_gui_session(&self, commands: &impl Commands) -> bool {
        commands
            .run("launchctl", vec!["print".into(), self.domain()])
            .await
            .is_ok_and(|output| !output.ok)
    }

    /// Load the job. Another board, or launchd itself at login, may load it
    /// between a caller's check and this call; loaded is what was asked.
    async fn bootstrap(&self, commands: &impl Commands) -> Result<()> {
        let result = self
            .launchctl(
                commands,
                &["bootstrap", &self.domain(), &self.path.to_string_lossy()],
            )
            .await;
        match result {
            Err(_) if self.loaded(commands).await? => Ok(()),
            result => result,
        }
    }

    async fn launchctl(&self, commands: &impl Commands, args: &[&str]) -> Result<()> {
        checked(commands, "launchctl", args).await
    }
}

async fn checked(commands: &impl Commands, program: &'static str, args: &[&str]) -> Result<()> {
    let output = commands
        .run(program, args.iter().map(|arg| (*arg).to_owned()).collect())
        .await?;
    if !output.ok {
        bail!(
            "{program} {} failed: {}",
            args.join(" "),
            output.stderr.trim()
        );
    }
    Ok(())
}

/// What a manager command printed and whether it succeeded.
#[derive(Clone, Debug, Default)]
pub(crate) struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `launchctl` and `plutil`; tests stand in for them.
pub(crate) trait Commands: Sync {
    fn run(
        &self,
        program: &'static str,
        args: Vec<String>,
    ) -> impl Future<Output = Result<Output>> + Send;
}

/// The real commands, found on PATH.
pub(crate) struct Processes {
    pub runner: ProcessRunner,
    pub cancellation: CancellationToken,
}

impl Processes {
    pub fn new() -> Self {
        Self {
            runner: ProcessRunner::with_budget(wt_platform::process::ProcessBudget::application()),
            cancellation: CancellationToken::new(),
        }
    }
}

impl Commands for Processes {
    async fn run(&self, program: &'static str, args: Vec<String>) -> Result<Output> {
        let mut spec = CommandSpec::new(program).args(args);
        spec.timeout = COMMAND_TIMEOUT;
        let output = self
            .runner
            .run(spec, &self.cancellation)
            .await
            .with_context(|| format!("run {program}"))?;
        Ok(Output {
            ok: output.status.success(),
            stdout: output.stdout_text(),
            stderr: output.stderr_text(),
        })
    }
}

/// Whose a unit file is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ownership {
    /// It runs this repository's service, with this configuration.
    Owned,
    /// It runs something else, or this repository with another
    /// configuration.
    Foreign(String),
    /// It cannot be read as a unit wt writes.
    Unidentifiable(String),
}

/// What a plist runs.
struct Job {
    label: String,
    arguments: Vec<String>,
    environment: BTreeMap<String, String>,
    log: Option<String>,
}

fn plist_job(parsed: &serde_json::Value) -> Result<Job, String> {
    let Some(label) = parsed.get("Label").and_then(serde_json::Value::as_str) else {
        return Err("it has no Label".into());
    };
    let Some(arguments) = parsed
        .get("ProgramArguments")
        .and_then(serde_json::Value::as_array)
        .map(|arguments| {
            arguments
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
    else {
        return Err("it has no ProgramArguments".into());
    };
    let environment = parsed
        .get("EnvironmentVariables")
        .and_then(serde_json::Value::as_object)
        .map(|environment| {
            environment
                .iter()
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let log = parsed
        .get("StandardOutPath")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok(Job {
        label: label.to_owned(),
        arguments,
        environment,
        log,
    })
}

fn job_ownership(job: &Job, expected: &Unit) -> Ownership {
    decide(
        &job.label,
        &job.arguments.iter().map(String::as_str).collect::<Vec<_>>(),
        |name| job.environment.get(name).cloned(),
        job.log.as_deref(),
        expected,
    )
}

#[cfg(test)]
fn plist_ownership(parsed: &serde_json::Value, expected: &Unit) -> Ownership {
    plist_job(parsed).map_or_else(Ownership::Unidentifiable, |job| {
        job_ownership(&job, expected)
    })
}

/// The proof: the job runs a wt launcher with `service run --manager
/// launchd`, logs to this repository's service
/// directory, and selects this configuration. The launcher path may differ
/// (an install that moved): `install` rewrites that.
fn decide(
    label: &str,
    arguments: &[&str],
    environment: impl Fn(&str) -> Option<String>,
    log: Option<&str>,
    expected: &Unit,
) -> Ownership {
    if label != expected.name {
        return Ownership::Foreign(format!("its label is {label}"));
    }
    if arguments.len() != 5 || arguments[1..] != expected.arguments() {
        return Ownership::Foreign(format!("it runs {}", arguments.join(" ")));
    }
    if log != Some(expected.log.to_string_lossy().as_ref()) {
        return Ownership::Foreign(format!(
            "it logs to {}, not this repository's service directory",
            log.unwrap_or("nowhere")
        ));
    }
    // A configuration that lists its repositories reads no repository file,
    // and a unit installed before the repository was listed names none: it
    // starts in the main clone, which selects the same repository. One
    // that names another repository was installed before this one was
    // renamed in `[repos]`. The label and log path above already tie it
    // to this one.
    let listed = expected.environment.contains_key(wt_config::REPO_ENV);
    for selector in ["WT_CONFIG", "WT_REPO_CONFIG", wt_config::REPO_ENV] {
        let wanted = expected
            .environment
            .get(selector)
            .cloned()
            .unwrap_or_default();
        let found = environment(selector).unwrap_or_default();
        if listed && (selector == "WT_REPO_CONFIG" || selector == wt_config::REPO_ENV) {
            continue;
        }
        if canonical(&found) != canonical(&wanted) {
            return Ownership::Foreign(format!(
                "it selects {selector}={found}, this configuration {wanted}"
            ));
        }
    }
    Ownership::Owned
}

fn canonical(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    std::fs::canonicalize(path).map_or_else(
        |_| path.to_owned(),
        |path| path.to_string_lossy().into_owned(),
    )
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
#[path = "service_unit_tests.rs"]
mod tests;
