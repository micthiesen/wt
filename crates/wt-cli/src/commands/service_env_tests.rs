use super::*;
use std::os::unix::fs::PermissionsExt as _;

fn shell(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("shell");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn names(variables: &[(OsString, OsString)]) -> Vec<String> {
    variables
        .iter()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect()
}

fn value<'a>(variables: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsStr> {
    variables
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_os_str())
}

/// A login shell whose rc prints noise before and after, and exports what
/// the service should and should not take.
#[test]
fn the_login_environment_is_read_past_the_noise_its_rc_prints() {
    let dir = tempfile::tempdir().unwrap();
    // The fake is called as `shell -l -i -c <script>`, like a real one.
    let fake = shell(
        dir.path(),
        r#"echo "Welcome back"
printf 'stray\0bytes\0'
export PATH="/opt/login/bin:$PATH" FROM_RC="a value
with a newline" TERM_PROGRAM=Ghostty TMUX=/tmp/tmux-1/default SSH_AUTH_SOCK=/rc/agent WT_AGENT=claude
eval "$4"
echo "logout noise""#,
    );
    let base = base(&[], &fake);
    let captured = capture(&fake, &base, Duration::from_secs(5)).unwrap();
    assert_eq!(
        value(&captured, "PATH"),
        Some(OsStr::new("/opt/login/bin:/usr/bin:/bin:/usr/sbin:/sbin"))
    );
    assert_eq!(
        value(&captured, "FROM_RC"),
        Some(OsStr::new("a value\nwith a newline"))
    );
    // Started clean: TERM=dumb from the base, nothing of this process's.
    assert_eq!(value(&captured, "TERM"), Some(OsStr::new("dumb")));
    assert!(value(&captured, "CARGO").is_none());
    let taken = imports(&captured);
    let taken_names = names(&taken);
    assert!(taken_names.contains(&"PATH".to_owned()), "{taken_names:?}");
    assert!(taken_names.contains(&"FROM_RC".to_owned()));
    for left in [
        "TERM",
        "TERM_PROGRAM",
        "TMUX",
        "SSH_AUTH_SOCK",
        "WT_AGENT",
        "HOME",
        "SHLVL",
        "PWD",
        "_",
    ] {
        assert!(
            !taken_names.contains(&left.to_owned()),
            "{left} was imported"
        );
    }
}

/// A shell that never finishes is ended at the bound, and says so.
#[test]
fn a_hanging_login_shell_hits_the_bound() {
    let dir = tempfile::tempdir().unwrap();
    let fake = shell(dir.path(), "echo starting; sleep 30");
    let began = Instant::now();
    let error = capture(&fake, &base(&[], &fake), Duration::from_millis(400)).unwrap_err();
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    assert!(error.contains("did not finish within"), "{error}");
}

/// A shell cut off before the end marker gives nothing, not half an
/// environment.
#[test]
fn a_shell_that_exits_early_is_a_failed_capture() {
    let dir = tempfile::tempdir().unwrap();
    let fake = shell(dir.path(), "echo bye; exit 3");
    let error = capture(&fake, &base(&[], &fake), Duration::from_secs(5)).unwrap_err();
    assert!(error.contains("did not print its environment"), "{error}");
    let missing = capture(
        &dir.path().join("absent"),
        &base(&[], &fake),
        Duration::from_secs(5),
    )
    .unwrap_err();
    assert!(missing.contains("could not run"), "{missing}");
}

/// The manager's values for its own session and the unit's selectors stand;
/// what describes a terminal or one wt process is never taken.
#[test]
fn excluded_and_kept_variables_are_not_imported() {
    let captured: Vec<(OsString, OsString)> = [
        ("PATH", "/login"),
        ("EDITOR", "vim"),
        ("SSH_AUTH_SOCK", "/shell/agent"),
        ("TMPDIR", "/shell/tmp"),
        ("XPC_SERVICE_NAME", "shell"),
        ("WT_CONFIG", "/elsewhere.toml"),
        ("WT_REPO_CONFIG", "/elsewhere/.wt.toml"),
        ("WT_INSTALL_ROOT", "/elsewhere"),
        ("HOME", "/elsewhere"),
        ("TERM_SESSION_ID", "x"),
        ("TMUX_PANE", "%1"),
        ("TMUX_TMPDIR", "/shell/tmux"),
        ("SSH_CONNECTION", "a b c d"),
        ("COLUMNS", "80"),
        ("WT_BUILD_ID", "b"),
        ("WT_LAUNCHED_BUILD_ID", "b"),
        ("WT_INSTALL_VERSION", "v"),
        ("WT_SERVICE_ENVIRONMENT", "login"),
    ]
    .into_iter()
    .map(|(name, value)| (name.into(), value.into()))
    .collect();
    assert_eq!(
        names(&imports(&captured)),
        ["PATH", "EDITOR", "TMUX_TMPDIR"]
    );
}

#[test]
fn the_fallback_path_puts_the_launcher_first_once() {
    assert_eq!(
        fallback_path(Some(OsStr::new("/usr/bin:/bin")), Some(Path::new("/i/bin"))),
        OsString::from("/i/bin:/usr/bin:/bin")
    );
    assert_eq!(
        fallback_path(
            Some(OsStr::new("/i/bin:/usr/bin")),
            Some(Path::new("/i/bin"))
        ),
        OsString::from("/i/bin:/usr/bin")
    );
    assert_eq!(
        fallback_path(None, None),
        OsString::from("/usr/bin:/bin:/usr/sbin:/sbin")
    );
}

#[test]
fn a_restart_in_place_keeps_the_source() {
    for source in [
        Source::LoginShell,
        Source::Inherited,
        Source::Minimal("zsh did not finish within 5s".into()),
    ] {
        assert_eq!(Source::decode(&source.encode()), source);
    }
    assert_eq!(
        Source::Minimal("why".into()).describe(),
        "minimal (capture failed: why)"
    );
}

#[test]
fn a_capture_without_a_path_is_a_failure() {
    let shell = Path::new("/bin/fixture");
    assert_eq!(
        usable(Vec::new(), shell),
        Err("/bin/fixture printed no PATH".to_owned())
    );
    let captured: Vec<(OsString, OsString)> = vec![("PATH".into(), "/login".into())];
    assert_eq!(usable(captured.clone(), shell), Ok(captured));
}
