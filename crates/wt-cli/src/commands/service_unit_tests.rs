use super::*;
use std::sync::Mutex;

fn unit(kind: ServiceManager, dir: &Path) -> Unit {
    let (name, path) = match kind {
        ServiceManager::Systemd => (
            "wt-host-0123456789abcdef.service".to_owned(),
            dir.join("wt-host-0123456789abcdef.service"),
        ),
        _ => (
            "com.wt.host.0123456789abcdef".to_owned(),
            dir.join("com.wt.host.0123456789abcdef.plist"),
        ),
    };
    Unit {
        kind,
        name,
        path,
        launcher: PathBuf::from("/home/a/.local/share/wt/bin/wt"),
        main_clone: PathBuf::from("/home/a/src/repo"),
        environment: [
            ("HOME", "/home/a"),
            ("WT_CONFIG", "/home/a/.config/wt/config.toml"),
            ("WT_REPO_CONFIG", ""),
            ("XDG_CONFIG_HOME", "/home/a/.config"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect(),
        log: PathBuf::from("/home/a/.local/state/wt/service/0123456789abcdef/service.log"),
        uid: 501,
    }
}

#[test]
fn the_launch_agent_renders_these_keys() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        unit(ServiceManager::Launchd, dir.path()).render(),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>com.wt.host.0123456789abcdef</string>
	<key>ProgramArguments</key>
	<array>
		<string>/home/a/.local/share/wt/bin/wt</string>
		<string>service</string>
		<string>run</string>
		<string>--manager</string>
		<string>launchd</string>
	</array>
	<key>WorkingDirectory</key>
	<string>/home/a/src/repo</string>
	<key>EnvironmentVariables</key>
	<dict>
		<key>HOME</key>
		<string>/home/a</string>
		<key>WT_CONFIG</key>
		<string>/home/a/.config/wt/config.toml</string>
		<key>WT_REPO_CONFIG</key>
		<string></string>
		<key>XDG_CONFIG_HOME</key>
		<string>/home/a/.config</string>
	</dict>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>ExitTimeOut</key>
	<integer>70</integer>
	<key>StandardOutPath</key>
	<string>/home/a/.local/state/wt/service/0123456789abcdef/service.log</string>
	<key>StandardErrorPath</key>
	<string>/home/a/.local/state/wt/service/0123456789abcdef/service.log</string>
</dict>
</plist>
"#
    );
}

#[test]
fn the_systemd_unit_renders_these_keys() {
    let dir = tempfile::tempdir().unwrap();
    let mut unit = unit(ServiceManager::Systemd, dir.path());
    unit.environment
        .insert("WT_INSTALL_ROOT".into(), "/opt/wt 100% $5".into());
    unit.launcher = PathBuf::from("/home/a/$wt/bin/wt");
    assert_eq!(
        unit.render(),
        r#"[Unit]
Description=wt service for /home/a/src/repo

[Service]
Type=simple
ExecStart="/home/a/$$wt/bin/wt" "service" "run" "--manager" "systemd"
WorkingDirectory=/home/a/src/repo
Environment="HOME=/home/a"
Environment="WT_CONFIG=/home/a/.config/wt/config.toml"
Environment="WT_INSTALL_ROOT=/opt/wt 100%% $5"
Environment="WT_REPO_CONFIG="
Environment="XDG_CONFIG_HOME=/home/a/.config"
Restart=on-failure
RestartSec=2
KillMode=process
TimeoutStopSec=70
StandardOutput=append:/home/a/.local/state/wt/service/0123456789abcdef/service.log
StandardError=append:/home/a/.local/state/wt/service/0123456789abcdef/service.log

[Install]
WantedBy=default.target
"#
    );
}

/// What `plutil -convert json` prints for a plist.
fn plist_json(unit: &Unit) -> serde_json::Value {
    serde_json::json!({
        "Label": unit.name,
        "ProgramArguments": std::iter::once(unit.launcher.to_string_lossy().into_owned())
            .chain(unit.arguments().map(str::to_owned)).collect::<Vec<_>>(),
        "EnvironmentVariables": unit.environment,
        "StandardOutPath": unit.log,
    })
}

#[test]
fn ownership_is_proven_by_arguments_log_and_selectors() {
    let dir = tempfile::tempdir().unwrap();
    let ours = unit(ServiceManager::Launchd, dir.path());
    assert_eq!(plist_ownership(&plist_json(&ours), &ours), Ownership::Owned);
    // A moved install is still ours: install rewrites the launcher.
    let mut moved = plist_json(&ours);
    moved["ProgramArguments"][0] = "/elsewhere/bin/wt".into();
    assert_eq!(plist_ownership(&moved, &ours), Ownership::Owned);
    let foreign = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut plist = plist_json(&ours);
        edit(&mut plist);
        plist_ownership(&plist, &ours)
    };
    for edit in [
        &|plist: &mut serde_json::Value| plist["Label"] = "com.wt.host.other".into(),
        &|plist: &mut serde_json::Value| {
            plist["ProgramArguments"] = serde_json::json!(["/bin/wt", "events", "serve"])
        },
        &|plist: &mut serde_json::Value| plist["StandardOutPath"] = "/elsewhere/service.log".into(),
        &|plist: &mut serde_json::Value| {
            plist["EnvironmentVariables"]["WT_CONFIG"] = "/other/config.toml".into()
        },
        &|plist: &mut serde_json::Value| {
            plist["EnvironmentVariables"]["WT_REPO_CONFIG"] = "/other/.wt.toml".into()
        },
    ] as [&dyn Fn(&mut serde_json::Value); 5]
    {
        assert!(
            matches!(foreign(edit), Ownership::Foreign(_)),
            "{:?}",
            foreign(edit)
        );
    }
    for unreadable in [
        serde_json::json!({}),
        serde_json::json!({"Label": ours.name}),
    ] {
        assert!(matches!(
            plist_ownership(&unreadable, &ours),
            Ownership::Unidentifiable(_)
        ));
    }
    // A unit file reads the same way, through its own quoting.
    let unit = unit(ServiceManager::Systemd, dir.path());
    assert_eq!(systemd_ownership(&unit.render(), &unit), Ownership::Owned);
    let other = unit.render().replace("config.toml", "other.toml");
    assert!(matches!(
        systemd_ownership(&other, &unit),
        Ownership::Foreign(_)
    ));
    assert!(matches!(
        systemd_ownership("[Service]\n", &unit),
        Ownership::Unidentifiable(_)
    ));
}

/// A rollback to a build without the service retires a unit by the
/// launcher it runs, whatever configuration it selects.
#[test]
fn a_rollback_retires_units_by_the_launcher_they_run() {
    let dir = tempfile::tempdir().unwrap();
    let ours = unit(ServiceManager::Launchd, dir.path());
    let runs = |plist: &serde_json::Value, launcher: &str| {
        job_runs_launcher(&plist_job(plist).unwrap(), &ours, Path::new(launcher))
    };
    let mut other_config = plist_json(&ours);
    other_config["EnvironmentVariables"]["WT_CONFIG"] = "/other/config.toml".into();
    assert!(runs(&other_config, "/home/a/.local/share/wt/bin/wt"));
    assert!(!runs(&plist_json(&ours), "/elsewhere/bin/wt"));
    let mut events = plist_json(&ours);
    events["ProgramArguments"] =
        serde_json::json!(["/home/a/.local/share/wt/bin/wt", "events", "serve"]);
    assert!(!runs(&events, "/home/a/.local/share/wt/bin/wt"));
    let unit = unit(ServiceManager::Systemd, dir.path());
    assert!(job_runs_launcher(
        &systemd_job(&unit.render()).unwrap(),
        &unit,
        Path::new("/home/a/.local/share/wt/bin/wt")
    ));
}

#[test]
fn systemd_words_read_back_what_was_quoted() {
    for value in ["/a b/c", "x\"y\\z", "100% $HOME", ""] {
        assert_eq!(systemd_words(&systemd_quote(value)), [value]);
        assert_eq!(
            systemd_words_with(&systemd_quote_environment(value), false),
            [value]
        );
    }
    // Environment= does not expand `$`: it is written once, and read back
    // as written.
    assert_eq!(systemd_quote_environment("A=$x"), "\"A=$x\"");
}

/// The unit's own environment with a `$` in a selector still proves the
/// unit ours.
#[test]
fn a_dollar_in_the_environment_reads_back_as_owned() {
    let dir = tempfile::tempdir().unwrap();
    let mut unit = unit(ServiceManager::Systemd, dir.path());
    unit.environment
        .insert("WT_CONFIG".into(), "/home/a/$cfg/config.toml".into());
    assert_eq!(systemd_ownership(&unit.render(), &unit), Ownership::Owned);
}

/// launchctl and systemctl as the manager branches see them.
#[derive(Default)]
struct Fake {
    loaded: Mutex<bool>,
    calls: Mutex<Vec<String>>,
}

impl Fake {
    fn loaded(loaded: bool) -> Self {
        Self {
            loaded: Mutex::new(loaded),
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl Commands for Fake {
    async fn run(&self, program: &'static str, args: Vec<String>) -> Result<Output> {
        let line = format!("{program} {}", args.join(" "));
        let mut loaded = self.loaded.lock().unwrap();
        let ok = match args.first().map(String::as_str) {
            Some("print") => *loaded,
            Some("bootstrap") => !std::mem::replace(&mut *loaded, true),
            Some("bootout") => std::mem::replace(&mut *loaded, false),
            _ => true,
        };
        if args.first().map(String::as_str) != Some("print") {
            self.calls.lock().unwrap().push(line);
        }
        Ok(Output {
            ok,
            ..Output::default()
        })
    }
}

#[tokio::test]
async fn launchd_branches_load_start_stop_and_restart_through_the_gui_domain() {
    let dir = tempfile::tempdir().unwrap();
    let unit = unit(ServiceManager::Launchd, dir.path());
    let plist = unit.path.to_string_lossy().into_owned();
    let target = "gui/501/com.wt.host.0123456789abcdef";
    // Not loaded (stopped until the next login): start and restart load it.
    let fake = Fake::loaded(false);
    unit.start(&fake).await.unwrap();
    assert_eq!(
        fake.calls(),
        [format!("launchctl bootstrap gui/501 {plist}")]
    );
    unit.start(&fake).await.unwrap();
    assert_eq!(fake.calls(), [format!("launchctl kickstart {target}")]);
    // A restart stops through bootout, which lets the service drain.
    unit.restart(&fake).await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            format!("launchctl bootout {target}"),
            format!("launchctl bootstrap gui/501 {plist}")
        ]
    );
    unit.stop(&fake).await.unwrap();
    assert_eq!(fake.calls(), [format!("launchctl bootout {target}")]);
    // Stopping what is not loaded does nothing; restarting loads it.
    unit.stop(&fake).await.unwrap();
    assert!(fake.calls().is_empty());
    unit.restart(&fake).await.unwrap();
    assert_eq!(
        fake.calls(),
        [format!("launchctl bootstrap gui/501 {plist}")]
    );
    unit.unload(&fake).await.unwrap();
    assert_eq!(fake.calls(), [format!("launchctl bootout {target}")]);
    unit.load(&fake).await.unwrap();
    assert_eq!(
        fake.calls(),
        [format!("launchctl bootstrap gui/501 {plist}")]
    );
}

#[tokio::test]
async fn systemd_branches_use_the_user_manager() {
    let dir = tempfile::tempdir().unwrap();
    let unit = unit(ServiceManager::Systemd, dir.path());
    let fake = Fake::default();
    let name = "wt-host-0123456789abcdef.service";
    unit.load(&fake).await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            "systemctl --user daemon-reload".to_owned(),
            format!("systemctl --user enable --now {name}")
        ]
    );
    unit.start(&fake).await.unwrap();
    unit.stop(&fake).await.unwrap();
    unit.restart(&fake).await.unwrap();
    unit.unload(&fake).await.unwrap();
    unit.forget(&fake).await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            format!("systemctl --user start {name}"),
            format!("systemctl --user stop {name}"),
            format!("systemctl --user restart {name}"),
            format!("systemctl --user disable --now {name}"),
            "systemctl --user daemon-reload".to_owned(),
        ]
    );
}

/// A bootstrap that loses a race with another loader still leaves the job
/// loaded, which is what start asked for.
#[tokio::test]
async fn a_bootstrap_that_lost_a_race_is_a_start() {
    struct Raced {
        prints: Mutex<usize>,
    }
    impl Commands for Raced {
        async fn run(&self, _: &'static str, args: Vec<String>) -> Result<Output> {
            let ok = match args.first().map(String::as_str) {
                // Unloaded when start checks, loaded right after.
                Some("print") => {
                    let mut prints = self.prints.lock().unwrap();
                    *prints += 1;
                    *prints > 1
                }
                _ => false,
            };
            Ok(Output {
                ok,
                stderr: "Bootstrap failed: 5: Input/output error".into(),
                ..Output::default()
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let raced = Raced {
        prints: Mutex::new(0),
    };
    unit(ServiceManager::Launchd, dir.path())
        .start(&raced)
        .await
        .unwrap();
}

/// A failed manager command is an error naming it, never a silent success.
#[tokio::test]
async fn a_failed_manager_command_is_reported() {
    struct Failing;
    impl Commands for Failing {
        async fn run(&self, _: &'static str, _: Vec<String>) -> Result<Output> {
            Ok(Output {
                ok: false,
                stderr: "Bootstrap failed: 5: Input/output error".into(),
                ..Output::default()
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let error = unit(ServiceManager::Launchd, dir.path())
        .start(&Failing)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("launchctl bootstrap"), "{error}");
    assert!(error.to_string().contains("Input/output error"), "{error}");
}

/// The rendered plist is one plutil reads, and it proves itself ours.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn plutil_reads_the_rendered_plist_as_owned() {
    let dir = tempfile::tempdir().unwrap();
    let mut unit = unit(ServiceManager::Launchd, dir.path());
    unit.environment
        .insert("WT_INSTALL_ROOT".into(), "/opt/a&b <c>".into());
    std::fs::write(&unit.path, unit.render()).unwrap();
    assert_eq!(unit.ownership(&Processes::new()).await, Ownership::Owned);
    std::fs::write(&unit.path, "not a plist").unwrap();
    assert!(matches!(
        unit.ownership(&Processes::new()).await,
        Ownership::Unidentifiable(_)
    ));
}

/// launchd as measured on a Mac: `bootout` returns at once while the job
/// drains and `print` still lists it; `bootstrap` fails with exit 5 while
/// it is listed; `kickstart` of a draining job does nothing; `bootout` of a
/// job that is not loaded exits 3.
#[derive(Default)]
struct Draining {
    state: Mutex<DrainState>,
    calls: Mutex<Vec<String>>,
}

#[derive(Default)]
struct DrainState {
    loaded: bool,
    running: bool,
    /// Prints that still list the job after a bootout.
    draining: u32,
}

impl Commands for Draining {
    async fn run(&self, program: &'static str, args: Vec<String>) -> Result<Output> {
        let mut state = self.state.lock().unwrap();
        let ok = match args.first().map(String::as_str) {
            Some("print") if args[1] == "gui/501" => true,
            Some("print") => {
                if state.draining > 0 {
                    state.draining -= 1;
                    if state.draining == 0 {
                        state.loaded = false;
                    }
                    true
                } else {
                    state.loaded
                }
            }
            Some("bootout") if !state.loaded => false,
            Some("bootout") => {
                state.running = false;
                state.draining = 3;
                true
            }
            Some("bootstrap") if state.loaded => false,
            Some("bootstrap") => {
                state.loaded = true;
                state.running = true;
                true
            }
            Some("kickstart") => {
                if state.draining == 0 && state.loaded {
                    state.running = true;
                }
                true
            }
            _ => true,
        };
        if args.first().map(String::as_str) != Some("print") {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{program} {}", args.join(" ")));
        }
        Ok(Output {
            ok,
            ..Output::default()
        })
    }
}

impl Draining {
    fn running() -> Self {
        Self {
            state: Mutex::new(DrainState {
                loaded: true,
                running: true,
                draining: 0,
            }),
            ..Self::default()
        }
    }

    fn now(&self) -> (bool, bool) {
        let state = self.state.lock().unwrap();
        (state.loaded, state.running)
    }
}

/// Restart, reinstall (unload then load) and uninstall each wait for the
/// drained job to be gone before the next step, so each ends as asked.
#[tokio::test]
async fn launchd_steps_wait_out_a_draining_job() {
    let dir = tempfile::tempdir().unwrap();
    let unit = unit(ServiceManager::Launchd, dir.path());
    let fake = Draining::running();
    unit.restart(&fake).await.unwrap();
    assert_eq!(fake.now(), (true, true), "restart left the service stopped");
    let fake = Draining::running();
    unit.unload(&fake).await.unwrap();
    assert_eq!(fake.now(), (false, false));
    unit.load(&fake).await.unwrap();
    assert_eq!(
        fake.now(),
        (true, true),
        "reinstall left the service stopped"
    );
    let fake = Draining::running();
    unit.stop(&fake).await.unwrap();
    assert_eq!(fake.now(), (false, false));
    unit.start(&fake).await.unwrap();
    assert_eq!(fake.now(), (true, true));
}

/// Gone between the check and the bootout: launchd's exit 3 is the
/// unloaded state that was asked for. A bootout that fails while the job is
/// still listed is an error.
#[tokio::test]
async fn a_bootout_of_a_job_already_gone_is_a_stop() {
    struct Vanished {
        prints: Mutex<u32>,
        stuck: bool,
    }
    impl Commands for Vanished {
        async fn run(&self, _: &'static str, args: Vec<String>) -> Result<Output> {
            let ok = match args.first().map(String::as_str) {
                Some("print") => {
                    let mut prints = self.prints.lock().unwrap();
                    *prints += 1;
                    self.stuck || *prints == 1
                }
                _ => false,
            };
            Ok(Output {
                ok,
                stderr: "Boot-out failed: 3: No such process".into(),
                ..Output::default()
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let unit = unit(ServiceManager::Launchd, dir.path());
    let gone = Vanished {
        prints: Mutex::new(0),
        stuck: false,
    };
    unit.stop(&gone).await.unwrap();
    let stuck = Vanished {
        prints: Mutex::new(0),
        stuck: true,
    };
    let error = unit.unload(&stuck).await.unwrap_err();
    assert!(format!("{error:#}").contains("left in place"), "{error:#}");
}

/// No GUI login for this user (ssh with nobody at the screen): launchd has
/// no gui/<uid> domain to load the unit into.
#[tokio::test]
async fn a_missing_gui_domain_is_no_gui_session() {
    struct Domain(bool);
    impl Commands for Domain {
        async fn run(&self, _: &'static str, args: Vec<String>) -> Result<Output> {
            assert_eq!(args, ["print", "gui/501"]);
            Ok(Output {
                ok: self.0,
                ..Output::default()
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let launchd = unit(ServiceManager::Launchd, dir.path());
    assert!(launchd.no_gui_session(&Domain(false)).await);
    assert!(!launchd.no_gui_session(&Domain(true)).await);
    let systemd = unit(ServiceManager::Systemd, dir.path());
    assert!(!systemd.no_gui_session(&Domain(false)).await);
}
