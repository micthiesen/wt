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
        key("KeepAlive", "<true/>".into());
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
                    systemd_quote(&format!("{name}={value}"))
                )
            })
            .collect::<String>();
        let log = systemd_specifiers(&self.log.to_string_lossy());
        format!(
            "[Unit]\nDescription=wt service for {clone}\n\n[Service]\nType=simple\nExecStart={exec}\nWorkingDirectory={clone}\n{environment}Restart=always\nRestartSec=2\nTimeoutStopSec={timeout}\nStandardOutput=append:{log}\nStandardError=append:{log}\n\n[Install]\nWantedBy=default.target\n",
            clone = systemd_specifiers(&self.main_clone.to_string_lossy()),
            timeout = EXIT_TIMEOUT.as_secs(),
        )
    }

    /// Whether the unit file on disk provably runs this repository's
    /// service. Reads the plist with `plutil` (through `commands`), the unit
    /// file directly.
    pub async fn ownership(&self, commands: &impl Commands) -> Ownership {
        match self.kind {
            ServiceManager::Systemd => match std::fs::read_to_string(&self.path) {
                Ok(text) => systemd_ownership(&text, self),
                Err(error) => Ownership::Unidentifiable(format!("cannot read it: {error}")),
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
                        Ok(parsed) => plist_ownership(&parsed, self),
                        Err(error) => {
                            Ownership::Unidentifiable(format!("unreadable plist: {error}"))
                        }
                    },
                    Ok(output) => Ownership::Unidentifiable(format!(
                        "plutil could not read it: {}",
                        output.stderr.trim()
                    )),
                    Err(error) => Ownership::Unidentifiable(format!("{error:#}")),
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
            _ if self.loaded(commands).await? => {
                self.launchctl(commands, &["bootout", &self.target()]).await
            }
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
                    self.launchctl(commands, &["bootout", &self.target()])
                        .await?;
                }
                if self.loaded(commands).await? {
                    bail!(
                        "launchd still lists {} after bootout; {} was left in place",
                        self.name,
                        self.path.display()
                    );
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

fn plist_ownership(parsed: &serde_json::Value, expected: &Unit) -> Ownership {
    let Some(label) = parsed.get("Label").and_then(serde_json::Value::as_str) else {
        return Ownership::Unidentifiable("it has no Label".into());
    };
    let Some(arguments) = parsed
        .get("ProgramArguments")
        .and_then(serde_json::Value::as_array)
        .map(|arguments| {
            arguments
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
        })
    else {
        return Ownership::Unidentifiable("it has no ProgramArguments".into());
    };
    let environment = parsed
        .get("EnvironmentVariables")
        .and_then(serde_json::Value::as_object);
    let log = parsed
        .get("StandardOutPath")
        .and_then(serde_json::Value::as_str);
    decide(
        label,
        &arguments,
        |name| {
            environment
                .and_then(|environment| environment.get(name))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        },
        log,
        expected,
    )
}

fn systemd_ownership(text: &str, expected: &Unit) -> Ownership {
    let mut exec = None;
    let mut environment = BTreeMap::new();
    let mut log = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("ExecStart=") {
            exec = Some(systemd_words(value));
        } else if let Some(value) = line.strip_prefix("Environment=") {
            for assignment in systemd_words(value) {
                if let Some((name, value)) = assignment.split_once('=') {
                    environment.insert(name.to_owned(), value.to_owned());
                }
            }
        } else if let Some(value) = line.strip_prefix("StandardOutput=append:") {
            log = Some(value.replace("%%", "%"));
        }
    }
    let Some(exec) = exec else {
        return Ownership::Unidentifiable("it has no ExecStart".into());
    };
    let arguments: Vec<&str> = exec.iter().map(String::as_str).collect();
    decide(
        &expected.name,
        &arguments,
        |name| environment.get(name).cloned(),
        log.as_deref(),
        expected,
    )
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

/// One double-quoted word for `ExecStart=` or `Environment=`, where
/// systemd also expands `$` variables.
fn systemd_quote(value: &str) -> String {
    let mut quoted = String::from("\"");
    for character in value.chars() {
        match character {
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '%' => quoted.push_str("%%"),
            '$' => quoted.push_str("$$"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

/// The words of a line [`systemd_quote`] wrote (and unquoted ones).
fn systemd_words(line: &str) -> Vec<String> {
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
        words.push(word.replace("%%", "%").replace("$$", "$"));
    }
}

#[cfg(test)]
#[path = "service_unit_tests.rs"]
mod tests;
