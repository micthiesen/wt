//! Starting the wt service at login: a per-repository launchd agent
//! (macOS) or systemd user unit (Linux) that runs the stable launcher with
//! `service run --manager <kind>`, and the manager operations the service
//! lifecycle uses once one is installed. See docs/architecture.md
//! ("Terminal service").

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;
use wt_app_core::terminal_protocol::ServiceManager;
use wt_platform::process::{CommandSpec, ProcessRunner};

/// How long a manager may take to stop the job: launchd's `ExitTimeOut`
/// and systemd's `TimeoutStopSec`. The service drains accepted work before
/// it exits, the same minute `wt service stop` waits for, plus margin;
/// the managers' defaults (20 s and 90 s) would kill a launchd drain early.
pub(crate) const EXIT_TIMEOUT: Duration = Duration::from_secs(70);
/// Bounds every manager command. `bootout`, `stop` and `restart` wait
/// for the job to exit, so this outlasts [`EXIT_TIMEOUT`].
const COMMAND_TIMEOUT: Duration = Duration::from_secs(90);
/// Beyond [`EXIT_TIMEOUT`], how long launchd may take to drop a job it
/// killed at that timeout.
const UNLOAD_MARGIN: Duration = Duration::from_secs(10);
const UNLOAD_POLL: Duration = Duration::from_millis(200);

/// One repository's unit, whether or not it is installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unit {
    pub kind: ServiceManager,
    /// The launchd label, or the systemd unit name.
    pub name: String,
    /// The plist or unit file.
    pub path: PathBuf,
    pub launcher: PathBuf,
    pub main_clone: PathBuf,
    pub environment: BTreeMap<String, String>,
    pub log: PathBuf,
    pub uid: u32,
}

impl Unit {
    /// This platform's unit for the service whose state directory digest is
    /// `digest`; `None` where no manager is supported.
    pub fn new(
        home: &Path,
        config_home: Option<&Path>,
        digest: &str,
        launcher: PathBuf,
        main_clone: PathBuf,
        environment: BTreeMap<String, String>,
        log: PathBuf,
    ) -> Option<Self> {
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let (kind, name, path) = if cfg!(target_os = "macos") {
            let label = format!("com.wt.host.{digest}");
            let path = home
                .join("Library/LaunchAgents")
                .join(format!("{label}.plist"));
            (ServiceManager::Launchd, label, path)
        } else if cfg!(target_os = "linux") {
            let name = format!("wt-host-{digest}.service");
            let dir = config_home.map_or_else(|| home.join(".config"), Path::to_owned);
            let path = dir.join("systemd/user").join(&name);
            (ServiceManager::Systemd, name, path)
        } else {
            return None;
        };
        Some(Self {
            kind,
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

    pub fn manager_name(&self) -> &'static str {
        match self.kind {
            ServiceManager::Systemd => "systemd",
            _ => "launchd",
        }
    }

    /// What the job runs after the launcher.
    fn arguments(&self) -> [&'static str; 4] {
        ["service", "run", "--manager", self.manager_name()]
    }

    /// The unit file as `install` writes it.
    pub fn render(&self) -> String {
        match self.kind {
            ServiceManager::Systemd => self.render_systemd(),
            _ => self.render_plist(),
        }
    }

    fn render_plist(&self) -> String {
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

    fn render_systemd(&self) -> String {
        let exec = std::iter::once(self.launcher.to_string_lossy().into_owned())
            .chain(self.arguments().map(str::to_owned))
            .map(|word| systemd_quote(&word))
            .collect::<Vec<_>>()
            .join(" ");
        let environment = self
            .environment
            .iter()
            .map(|(name, value)| {
                format!(
                    "Environment={}\n",
                    systemd_quote_environment(&format!("{name}={value}"))
                )
            })
            .collect::<String>();
        let log = systemd_specifiers(&self.log.to_string_lossy());
        // KillMode=process: stopping or restarting the unit signals the
        // service alone. wt's tmux server, when this service cold-started
        // it, stays in the unit's cgroup despite daemonizing; the default
        // control-group mode would kill it and every agent session in it on
        // each restart, reinstall, uninstall and logout.
        // Restart=on-failure: as KeepAlive SuccessfulExit=false on launchd,
        // a deliberate exit 0 stays down.
        format!(
            "[Unit]\nDescription=wt service for {clone}\n\n[Service]\nType=simple\nExecStart={exec}\nWorkingDirectory={clone}\n{environment}Restart=on-failure\nRestartSec=2\nKillMode=process\nTimeoutStopSec={timeout}\nStandardOutput=append:{log}\nStandardError=append:{log}\n\n[Install]\nWantedBy=default.target\n",
            clone = systemd_specifiers(&self.main_clone.to_string_lossy()),
            timeout = EXIT_TIMEOUT.as_secs(),
        )
    }

    /// Whether the unit file on disk provably runs this repository's
    /// service. Reads the plist with `plutil` (through `commands`), the unit
    /// file directly.
    pub async fn ownership(&self, commands: &impl Commands) -> Ownership {
        match self.job(commands).await {
            Ok(job) => job_ownership(&job, self),
            Err(why) => Ownership::Unidentifiable(why),
        }
    }

    /// Whether the unit file on disk is this service directory's job and
    /// runs `launcher`, whatever configuration it selects: a rollback to
    /// a build without the service retires every such unit, since the
    /// manager would only restart a command that build does not have.
    pub async fn runs_launcher(&self, commands: &impl Commands, launcher: &Path) -> bool {
        self.job(commands)
            .await
            .is_ok_and(|job| job_runs_launcher(&job, self, launcher))
    }

    async fn job(&self, commands: &impl Commands) -> Result<Job, String> {
        match self.kind {
            ServiceManager::Systemd => match std::fs::read_to_string(&self.path) {
                Ok(text) => systemd_job(&text),
                Err(error) => Err(format!("cannot read it: {error}")),
            },
            _ => {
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
        }
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self) -> String {
        format!("gui/{}/{}", self.uid, self.name)
    }

    /// Whether launchd has the job loaded (always true for systemd, whose
    /// commands need no load state).
    pub async fn loaded(&self, commands: &impl Commands) -> Result<bool> {
        if self.kind == ServiceManager::Systemd {
            return Ok(true);
        }
        let output = commands
            .run("launchctl", vec!["print".into(), self.target()])
            .await?;
        Ok(output.ok)
    }

    /// Make the manager run the service now: load it if needed, else start
    /// it. Starting a running job does nothing.
    pub async fn start(&self, commands: &impl Commands) -> Result<()> {
        match self.kind {
            ServiceManager::Systemd => self.systemctl(commands, &["start", &self.name]).await,
            _ if !self.loaded(commands).await? => self.bootstrap(commands).await,
            _ => {
                self.launchctl(commands, &["kickstart", &self.target()])
                    .await
            }
        }
    }

    /// Have an installed unit enabled and running, as `install` leaves it,
    /// without unloading it.
    pub async fn ensure(&self, commands: &impl Commands) -> Result<()> {
        match self.kind {
            ServiceManager::Systemd => self.load(commands).await,
            _ => self.start(commands).await,
        }
    }

    /// Stop the service so the manager does not bring it back: until the
    /// next login, or until [`Self::start`].
    pub async fn stop(&self, commands: &impl Commands) -> Result<()> {
        match self.kind {
            ServiceManager::Systemd => self.systemctl(commands, &["stop", &self.name]).await,
            _ if self.loaded(commands).await? => self.bootout(commands).await,
            _ => Ok(()),
        }
    }

    /// Stop the service and have the manager start it again.
    pub async fn restart(&self, commands: &impl Commands) -> Result<()> {
        match self.kind {
            ServiceManager::Systemd => self.systemctl(commands, &["restart", &self.name]).await,
            // Not `kickstart -k`, which kills the job outright: `bootout`
            // sends SIGTERM and allows `ExitTimeOut`, so the service drains
            // accepted work first.
            _ => {
                self.stop(commands).await?;
                self.start(commands).await
            }
        }
    }

    /// Load a freshly written unit and start it.
    pub async fn load(&self, commands: &impl Commands) -> Result<()> {
        match self.kind {
            ServiceManager::Systemd => {
                self.systemctl(commands, &["daemon-reload"]).await?;
                self.systemctl(commands, &["enable", "--now", &self.name])
                    .await
            }
            _ => self.bootstrap(commands).await,
        }
    }

    /// Stop the service and forget the unit, before its file is rewritten
    /// or removed.
    pub async fn unload(&self, commands: &impl Commands) -> Result<()> {
        match self.kind {
            ServiceManager::Systemd => {
                self.systemctl(commands, &["disable", "--now", &self.name])
                    .await
            }
            _ => {
                if self.loaded(commands).await? {
                    self.bootout(commands)
                        .await
                        .with_context(|| format!("{} was left in place", self.path.display()))?;
                }
                Ok(())
            }
        }
    }

    /// After the unit file is removed.
    pub async fn forget(&self, commands: &impl Commands) -> Result<()> {
        if self.kind == ServiceManager::Systemd {
            self.systemctl(commands, &["daemon-reload"]).await?;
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
        self.kind == ServiceManager::Launchd
            && commands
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

    async fn systemctl(&self, commands: &impl Commands, args: &[&str]) -> Result<()> {
        let args: Vec<&str> = std::iter::once("--user")
            .chain(args.iter().copied())
            .collect();
        checked(commands, "systemctl", &args).await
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

/// Runs `launchctl`, `systemctl` and `plutil`; tests stand in for them.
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

/// What a unit file runs, read the same from either format. A systemd
/// unit names no label: its file name is its name.
struct Job {
    label: Option<String>,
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
        label: Some(label.to_owned()),
        arguments,
        environment,
        log,
    })
}

fn systemd_job(text: &str) -> Result<Job, String> {
    let mut exec = None;
    let mut environment = BTreeMap::new();
    let mut log = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("ExecStart=") {
            exec = Some(systemd_words(value));
        } else if let Some(value) = line.strip_prefix("Environment=") {
            for assignment in systemd_words_with(value, false) {
                if let Some((name, value)) = assignment.split_once('=') {
                    environment.insert(name.to_owned(), value.to_owned());
                }
            }
        } else if let Some(value) = line.strip_prefix("StandardOutput=append:") {
            log = Some(value.replace("%%", "%"));
        }
    }
    let Some(arguments) = exec else {
        return Err("it has no ExecStart".into());
    };
    Ok(Job {
        label: None,
        arguments,
        environment,
        log,
    })
}

fn job_runs_launcher(job: &Job, expected: &Unit, launcher: &Path) -> bool {
    let same = |path: &str| canonical(path) == canonical(&launcher.to_string_lossy());
    job.label
        .as_deref()
        .is_none_or(|label| label == expected.name)
        && job.arguments.len() == 5
        && same(&job.arguments[0])
        && job.arguments[1..] == expected.arguments()
        && job.log.as_deref() == Some(expected.log.to_string_lossy().as_ref())
}

fn job_ownership(job: &Job, expected: &Unit) -> Ownership {
    decide(
        job.label.as_deref().unwrap_or(&expected.name),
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

#[cfg(test)]
fn systemd_ownership(text: &str, expected: &Unit) -> Ownership {
    systemd_job(text).map_or_else(Ownership::Unidentifiable, |job| {
        job_ownership(&job, expected)
    })
}

/// The proof, read the same from either file: the job runs a wt launcher
/// with `service run --manager <kind>`, logs to this repository's service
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
    for selector in ["WT_CONFIG", "WT_REPO_CONFIG"] {
        let wanted = expected
            .environment
            .get(selector)
            .cloned()
            .unwrap_or_default();
        let found = environment(selector).unwrap_or_default();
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

/// systemd expands `%` specifiers in these values.
fn systemd_specifiers(value: &str) -> String {
    value.replace('%', "%%")
}

/// One double-quoted word for `ExecStart=`, where systemd also expands
/// `$` variables.
fn systemd_quote(value: &str) -> String {
    quote_systemd(value, true)
}

/// One double-quoted assignment for `Environment=`, which expands `%`
/// specifiers but not `$`: a doubled `$` would reach the service as `$$`.
fn systemd_quote_environment(value: &str) -> String {
    quote_systemd(value, false)
}

fn quote_systemd(value: &str, dollars: bool) -> String {
    let mut quoted = String::from("\"");
    for character in value.chars() {
        match character {
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '%' => quoted.push_str("%%"),
            '$' if dollars => quoted.push_str("$$"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

/// The words of a line [`systemd_quote`] wrote (and unquoted ones).
fn systemd_words(line: &str) -> Vec<String> {
    systemd_words_with(line, true)
}

/// `dollars`: whether the line doubled `$` (`ExecStart=`, not
/// `Environment=`).
fn systemd_words_with(line: &str, dollars: bool) -> Vec<String> {
    let mut words = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let Some(&first) = chars.peek() else {
            return words;
        };
        let mut word = String::new();
        if first == '"' {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => word.extend(chars.next()),
                    other => word.push(other),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                word.push(c);
            }
        }
        let word = word.replace("%%", "%");
        words.push(if dollars {
            word.replace("$$", "$")
        } else {
            word
        });
    }
}

#[cfg(test)]
#[path = "service_unit_tests.rs"]
mod tests;
