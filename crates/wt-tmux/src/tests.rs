use std::{path::PathBuf, time::Duration};

use tempfile::tempdir;
use tokio_util::sync::CancellationToken;
use wt_platform::process::ProcessRunner;

use crate::{
    CreateSession, CreateWindow, OptionScope, PaneTarget, SESSION_SOURCE, TmuxClient, TmuxServer,
    WindowTarget, exact_pane_target, exact_session_target, exact_window_target, parse_panes,
    parse_sessions, parse_windows, save_terminal_palette, shell_quote, terminal_palette,
    terminal_palette_config, write_terminal_palette_config,
};

#[test]
fn pane_title_transport_preserves_activity_and_paths_without_controls() {
    let panes = parse_panes(
        "%1\tmanager-codex\t@1\t0\t0\t1\t42\t80\t24\t0\t⠋\\ task:\\ project\t/tmp/a:b\n",
    )
    .unwrap();
    assert_eq!(panes[0].title, "⠋ task: project");
    assert_eq!(panes[0].current_path, PathBuf::from("/tmp/a:b"));
    assert_eq!(
        crate::decode_title(r"\[\ !\ \]\ Action\ Required"),
        "[ ! ] Action Required"
    );
    assert!(!crate::decode_title(r"line\012next").contains('\n'));
}

#[test]
fn server_shutdown_errors_do_not_prove_session_absence() {
    assert!(crate::tmux_server_definitely_absent(
        "no server running on /tmp/test.sock"
    ));
    assert!(crate::tmux_server_definitely_absent(
        "error connecting to /tmp/test.sock (No such file or directory)"
    ));
    for error in [
        "server exited unexpectedly",
        "Permission denied",
        "Connection refused",
    ] {
        assert!(!crate::tmux_server_definitely_absent(error));
    }
}

#[test]
fn parsers_accept_empty_output_and_keep_unusual_names() {
    assert!(parse_sessions("").unwrap().is_empty());
    assert!(parse_windows("").unwrap().is_empty());
    assert!(parse_panes("").unwrap().is_empty());

    let sep = ':';
    let session = format!(
        "space ; '$ Ω{sep}$7{sep}123{sep}0{sep}1{sep}thread-1{sep}\nother{sep}$8{sep}124{sep}0{sep}1{sep}{sep}1800000000000/12-34\n"
    );
    let parsed = parse_sessions(&session).unwrap();
    assert_eq!(parsed[0].name, "space ; '$ Ω");
    assert_eq!(parsed[0].harness_session_id.as_deref(), Some("thread-1"));
    assert_eq!(parsed[0].close_requested_at, None);
    assert_eq!(parsed[1].harness_session_id, None);
    assert_eq!(parsed[1].close_requested_at, Some(1_800_000_000_000));
    assert_eq!(parsed[1].close_owner.as_deref(), Some("12-34"));
    assert_eq!(parsed[0].close_owner, None);

    let window = format!("@4{sep}0{sep}1{sep}2{sep}window: Ω\n");
    assert_eq!(parse_windows(&window).unwrap()[0].name, "window: Ω");

    let pane = format!(
        "%9{sep}session{sep}@4{sep}0{sep}1{sep}1{sep}55{sep}80{sep}24{sep}0{sep}/tmp/a:b c\n"
    );
    let parsed = parse_panes(&pane).unwrap();
    assert_eq!(parsed[0].id, "%9");
    assert_eq!(parsed[0].current_path, PathBuf::from("/tmp/a:b c"));
}

#[test]
fn exact_targets_and_shell_quoting_are_structural() {
    assert_eq!(exact_session_target("a weird;name"), "=a weird;name");
    assert_eq!(exact_pane_target("a weird;name"), "=a weird;name:");
    assert_eq!(exact_window_target("a weird;name"), "=a weird;name:");
    assert_eq!(exact_window_target("session:2"), "=session:2");
    assert_eq!(exact_window_target("@4"), "@4");
    assert_eq!(PaneTarget::active_session_pane("demo").as_str(), "=demo:");
    assert_eq!(shell_quote("a'b $(touch nope)"), "'a'\\''b $(touch nope)'");
}

#[test]
fn production_palette_config_uses_only_valid_observations() {
    let colors = serde_json::json!({
        "defaultForeground": "#CDd6F4",
        "defaultBackground": "#1E1E2E",
        "futureField": {"keptByCaller": true}
    });
    assert_eq!(
        terminal_palette(&colors).unwrap().default_foreground,
        "#cdd6f4"
    );
    assert_eq!(
        terminal_palette_config(&colors),
        "set -g window-style 'fg=#cdd6f4,bg=#1e1e2e'\nset -g window-active-style 'fg=#cdd6f4,bg=#1e1e2e'\n"
    );
    assert!(
        terminal_palette_config(&serde_json::json!({"defaultBackground":"#000000"})).is_empty()
    );
    assert!(
        terminal_palette_config(&serde_json::json!({
            "defaultForeground":"#zzzzzz",
            "defaultBackground":"#000000"
        }))
        .is_empty()
    );

    let temp = tempdir().unwrap();
    let cache = temp.path().join("cache");
    let home = temp.path().join("home with spaces");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        cache.join("terminal-palette.json"),
        serde_json::to_vec(&colors).unwrap(),
    )
    .unwrap();
    let config = write_terminal_palette_config(&cache, &home).unwrap();
    let rendered = std::fs::read_to_string(&config).unwrap();
    assert!(rendered.starts_with("source-file -q '"));
    assert!(rendered.contains(&home.to_string_lossy().to_string()));
    assert!(rendered.contains("window-active-style 'fg=#cdd6f4,bg=#1e1e2e'"));

    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::named("isolated").with_config_file(&config),
    );
    assert!(
        client
            .create_session_args(&CreateSession {
                name: "palette".into(),
                cwd: home,
                command: vec!["cat".into()],
                width: None,
                height: None,
            })
            .iter()
            .any(|arg| arg == config.as_os_str())
    );
}

#[test]
fn palette_observations_are_atomic_validated_and_preserve_last_known_value() {
    let temp = tempdir().unwrap();
    let cache = temp.path().join("cache");
    assert!(save_terminal_palette(&cache, "#CDD6F4", "#1E1E2E").unwrap());
    let path = cache.join("terminal-palette.json");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r##"{"defaultForeground":"#cdd6f4","defaultBackground":"#1e1e2e"}"##
    );
    assert!(save_terminal_palette(&cache, "rgb:cdcd/d6d6/f4f4", "rgb:1e1e/1e1e/2e2e").unwrap());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r##"{"defaultForeground":"#cdd6f4","defaultBackground":"#1e1e2e"}"##
    );
    assert!(!save_terminal_palette(&cache, "default", "#000000").unwrap());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r##"{"defaultForeground":"#cdd6f4","defaultBackground":"#1e1e2e"}"##
    );
    assert_eq!(
        std::fs::read_dir(&cache).unwrap().count(),
        1,
        "atomic temporary files should be cleaned"
    );
}

#[test]
fn create_and_attach_commands_keep_user_values_in_argv() {
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at("/tmp/wt-tmux-test.sock").with_config_file("/dev/null"),
    );
    let session = CreateSession {
        name: "feature ; x".to_owned(),
        cwd: PathBuf::from("/tmp/dir with spaces"),
        command: vec![
            "printf".to_owned(),
            "%s\n".to_owned(),
            "$(touch /tmp/nope);'".to_owned(),
        ],
        width: Some(80),
        height: Some(24),
    };
    let args = client.create_session_args(&session);
    let args = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        args[0..4],
        ["-S", "/tmp/wt-tmux-test.sock", "-f", "/dev/null"]
    );
    assert_eq!(args[4], "new-session");
    assert_eq!(args[6], "-s");
    assert_eq!(args[7], "feature ; x");
    assert!(args.last().unwrap().contains("'$(touch /tmp/nope);'\\'''"));
    let attach = client.attach_session_args("feature ; x", crate::SessionShortcut::Harness);
    assert_eq!(attach.last().unwrap(), "=feature ; x");
}

#[test]
fn attach_marks_each_session_with_its_own_return_key() {
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at("/tmp/unused-shortcut-test.sock"),
    );
    use crate::SessionShortcut::{Diff, Harness, Shell};
    for (name, shortcut, kind) in [
        ("task-shell", Shell, "shell"),
        ("task-diff", Diff, "diff"),
        ("task-codex", Harness, "harness"),
        ("task-claude~review", Harness, "harness"),
        // A worktree named `fix-shell` owns an agent session of that exact
        // name; its kind comes from the caller, not the suffix.
        ("fix-shell", Harness, "harness"),
        ("fix-shell-shell", Shell, "shell"),
        ("fix-diff", Harness, "harness"),
    ] {
        let args = client.attach_session_args(name, shortcut);
        let option = args.iter().position(|arg| arg == "@wt-shortcut").unwrap();
        assert_eq!(args[option + 1], kind);
        assert_eq!(args[option - 1].to_string_lossy(), format!("={name}:"));
        let attach = args.iter().position(|arg| arg == "attach-session").unwrap();
        assert!(option < attach);
    }
}

#[test]
fn session_environment_is_per_client_and_kept_in_session_argv() {
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at("/tmp/wt-tmux-test.sock").with_config_file("/dev/null"),
    )
    .with_session_environment([
        ("PATH".into(), "/private/bin:/usr/bin:/bin".into()),
        ("WT_CONFIG".into(), "/private/config.toml".into()),
        ("WT_REPO_CONFIG".into(), String::new()),
    ]);
    let args = client
        .create_session_args(&CreateSession {
            name: "env".into(),
            cwd: PathBuf::from("/tmp"),
            command: vec!["sh".into(), "-c".into(), "true".into()],
            width: None,
            height: None,
        })
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        &args[4..12],
        [
            "new-session",
            "-d",
            "-s",
            "env",
            "-c",
            "/tmp",
            "-e",
            "PATH=/private/bin:/usr/bin:/bin"
        ]
    );
    assert_eq!(
        &args[12..],
        [
            "-e",
            "WT_CONFIG=/private/config.toml",
            "-e",
            "WT_REPO_CONFIG=",
            "'/usr/bin/env' 'PATH=/private/bin:/usr/bin:/bin' 'WT_CONFIG=/private/config.toml' 'WT_REPO_CONFIG=' 'sh' '-c' 'true'"
        ]
    );
}

#[cfg(unix)]
#[test]
fn session_source_file_supplies_secrets_without_argv() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("secrets.sh");
    std::fs::write(&source, "export WT_TEST_SECRET='s3cret'\n").unwrap();
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at("/tmp/wt-tmux-test.sock").with_config_file("/dev/null"),
    )
    .with_session_environment([
        ("PATH".into(), "/usr/bin:/bin".into()),
        (SESSION_SOURCE.into(), source.to_string_lossy().into_owned()),
    ]);
    let args = client.create_session_args(&CreateSession {
        name: "secret".into(),
        cwd: PathBuf::from("/tmp"),
        command: vec![
            "sh".into(),
            "-c".into(),
            "printf %s \"$WT_TEST_SECRET\"".into(),
        ],
        width: None,
        height: None,
    });
    let command = args.last().unwrap().to_string_lossy().into_owned();
    assert!(
        !args
            .iter()
            .any(|arg| arg.to_string_lossy().contains("s3cret"))
    );
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", &command])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "s3cret");
}

#[cfg(unix)]
#[tokio::test]
async fn distinct_session_environments_work_on_one_existing_server() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let socket = temp.path().join("shared.sock");
    let cancellation = CancellationToken::new();
    let base = TmuxServer::at(&socket)
        .with_cwd(temp.path())
        .with_config_file("/dev/null");
    let mut sessions = Vec::new();

    for name in ["one", "two"] {
        let bin = temp.path().join(name).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let wt = bin.join("wt");
        std::fs::write(&wt, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o700)).unwrap();
        let observed = temp.path().join(format!("{name}.txt"));
        let path_result = temp.path().join(format!("{name}.path"));
        let client = TmuxClient::new(ProcessRunner::default(), base.clone())
            .with_session_environment([
                ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
                (
                    "WT_CONFIG".into(),
                    temp.path()
                        .join(format!("{name}.toml"))
                        .display()
                        .to_string(),
                ),
                (
                    "WT_REPO_CONFIG".into(),
                    temp.path()
                        .join(format!("{name}.wt.toml"))
                        .display()
                        .to_string(),
                ),
            ]);
        let script = "command -v wt > \"$1\"; wt > /dev/null; printf '%s\\n%s\\n' \"$WT_CONFIG\" \"$WT_REPO_CONFIG\" > \"$2.tmp\"; mv \"$2.tmp\" \"$2\"; sleep 30";
        let session = CreateSession {
            name: name.into(),
            cwd: temp.path().to_path_buf(),
            command: vec![
                "sh".into(),
                "-c".into(),
                script.into(),
                "_".into(),
                path_result.display().to_string(),
                observed.display().to_string(),
            ],
            width: None,
            height: None,
        };
        client
            .create_session(&session, &cancellation)
            .await
            .unwrap();
        sessions.push((client, name.to_owned(), wt, path_result, observed));
    }

    for _ in 0..100 {
        if sessions
            .iter()
            .all(|(_, _, _, path, observed)| path.exists() && observed.exists())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let observed_values = sessions
        .iter()
        .map(|(_, name, wt, path_result, observed)| {
            (
                name.clone(),
                wt.display().to_string(),
                std::fs::read_to_string(path_result),
                std::fs::read_to_string(observed),
            )
        })
        .collect::<Vec<_>>();
    for (client, name, _, _, _) in sessions {
        client.kill_session(&name, &cancellation).await.unwrap();
    }
    for (name, expected_wt, path_result, observed) in observed_values {
        assert_eq!(
            path_result.unwrap().trim(),
            expected_wt,
            "{name} must resolve and execute wt from its session PATH"
        );
        let values = observed.unwrap();
        assert!(values.contains(&format!("/{name}.toml\n")));
        assert!(values.contains(&format!("/{name}.wt.toml\n")));
    }
}

#[tokio::test]
async fn session_options_use_exact_session_scope_with_prefix_collisions() {
    let temp = tempdir().unwrap();
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(temp.path().join("server.sock"))
            .with_cwd(temp.path())
            .with_config_file("/dev/null"),
    );
    let cancel = CancellationToken::new();
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        for name in ["fixture", "fixture-long"] {
            client
                .create_session(
                    &CreateSession {
                        name: name.into(),
                        cwd: temp.path().into(),
                        command: vec!["cat".into()],
                        width: Some(80),
                        height: Some(24),
                    },
                    &cancel,
                )
                .await?;
        }
        let scope = OptionScope::Session("fixture".into());
        let sibling = OptionScope::Session("fixture-long".into());
        client
            .set_option(
                &scope,
                "@wt-harness-session-id",
                Some("thread-short"),
                &cancel,
            )
            .await?;
        client
            .set_option(
                &sibling,
                "@wt-harness-session-id",
                Some("thread-long"),
                &cancel,
            )
            .await?;
        assert_eq!(
            client
                .get_option(&scope, "@wt-harness-session-id", &cancel)
                .await?,
            Some("thread-short".into())
        );
        assert_eq!(
            client
                .get_option(&sibling, "@wt-harness-session-id", &cancel)
                .await?,
            Some("thread-long".into())
        );
        let rows = client.list_sessions(&cancel).await?;
        assert_eq!(
            rows.iter()
                .find(|row| row.name == "fixture")
                .unwrap()
                .harness_session_id
                .as_deref(),
            Some("thread-short")
        );
        client
            .set_option(&scope, "@wt-harness-session-id", None, &cancel)
            .await?;
        assert_eq!(
            client
                .get_option(&scope, "@wt-harness-session-id", &cancel)
                .await?,
            None
        );
        assert!(
            client
                .set_option(
                    &OptionScope::Session("fixtur".into()),
                    "@wt-harness-session-id",
                    Some("wrong"),
                    &cancel
                )
                .await
                .is_err()
        );
        assert_eq!(
            client
                .get_option(&sibling, "@wt-harness-session-id", &cancel)
                .await?,
            Some("thread-long".into())
        );
        Ok::<(), crate::TmuxError>(())
    })
    .await;
    client.kill_server(&CancellationToken::new()).await.unwrap();
    result.expect("session option fixture timed out").unwrap();
}

#[tokio::test]
async fn isolated_server_inventory_paste_options_rename_resize_and_kill() {
    let temp = tempdir().unwrap();
    let socket = temp.path().join("server.sock");
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(&socket)
            .with_cwd(temp.path())
            .with_config_file("/dev/null"),
    );
    let cancellation = CancellationToken::new();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        Box::pin(async {
            assert!(client.list_sessions(&cancellation).await?.is_empty());
            let session = CreateSession {
                name: "unusual ; ' session".to_owned(),
                cwd: temp.path().to_path_buf(),
                command: vec!["cat".into()],
                width: Some(80),
                height: Some(24),
            };
            client.create_session(&session, &cancellation).await?;
            assert!(client.session_exists(&session.name, &cancellation).await?);
            let sessions = client.list_sessions(&cancellation).await?;
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].name, session.name);

            let windows = client.list_windows(&session.name, &cancellation).await?;
            assert_eq!(windows.len(), 1);
            assert!(windows[0].active);
            client
                .set_option(
                    &OptionScope::Window(WindowTarget::id(windows[0].id.clone())),
                    "@wt-window-option",
                    Some("window value"),
                    &cancellation,
                )
                .await?;
            assert_eq!(
                client
                    .get_option(
                        &OptionScope::Window(WindowTarget::id(windows[0].id.clone())),
                        "@wt-window-option",
                        &cancellation,
                    )
                    .await?,
                Some("window value".to_owned())
            );
            let panes = client.list_panes(&session.name, &cancellation).await?;
            assert_eq!(panes.len(), 1);
            assert!(panes[0].active);
            let pane = PaneTarget::id(panes[0].id.clone());
            let title = "⠋ task: project";
            client
                .run(
                    "select-pane",
                    ["select-pane", "-t", pane.as_str(), "-T", title],
                    None,
                    &cancellation,
                )
                .await?;
            assert_eq!(
                client.list_panes(&session.name, &cancellation).await?[0].title,
                title
            );
            assert_eq!(client.list_all_panes(&cancellation).await?[0].title, title);

            client.resize_pane(&pane, 70, 20, &cancellation).await?;
            client
                .set_option(
                    &OptionScope::Pane(PaneTarget::id(panes[0].id.clone())),
                    "@wt-test-option",
                    Some("value with spaces"),
                    &cancellation,
                )
                .await?;
            assert_eq!(
                client
                    .get_option(
                        &OptionScope::Pane(PaneTarget::id(panes[0].id.clone())),
                        "@wt-test-option",
                        &cancellation,
                    )
                    .await?,
                Some("value with spaces".to_owned())
            );
            client
                .set_option(
                    &OptionScope::Pane(PaneTarget::id(panes[0].id.clone())),
                    "@wt-test-option",
                    Some(""),
                    &cancellation,
                )
                .await?;
            assert_eq!(
                client
                    .get_option(
                        &OptionScope::Pane(PaneTarget::id(panes[0].id.clone())),
                        "@wt-test-option",
                        &cancellation,
                    )
                    .await?,
                Some(String::new())
            );
            client
                .set_option(
                    &OptionScope::Pane(PaneTarget::id(panes[0].id.clone())),
                    "@wt-test-option",
                    None,
                    &cancellation,
                )
                .await?;
            assert_eq!(
                client
                    .get_option(
                        &OptionScope::Pane(PaneTarget::id(panes[0].id.clone())),
                        "@wt-test-option",
                        &cancellation,
                    )
                    .await?,
                None
            );

            let poison = temp.path().join("should-not-run");
            let text = "literal $HOME; $(touch should-not-run) Ω";
            client.send_literal(&pane, text, &cancellation).await?;
            let capture = client.capture_pane(&pane, Some(20), &cancellation).await?;
            assert!(capture.contains(text), "captured pane was {capture:?}");
            assert_eq!(capture.matches("literal $HOME").count(), 1);
            assert!(!poison.exists(), "literal pane text executed as a command");
            assert_no_injection_buffers(&client, &cancellation).await?;

            let paste_error = client
                .send_literal(&PaneTarget::id("%999999"), "invalid target", &cancellation)
                .await;
            assert!(paste_error.is_err());
            assert_no_injection_buffers(&client, &cancellation).await?;

            let cancelled = CancellationToken::new();
            cancelled.cancel();
            assert!(
                client
                    .send_literal(&pane, "cancelled load", &cancelled)
                    .await
                    .is_err()
            );
            assert_no_injection_buffers(&client, &cancellation).await?;

            client
                .create_window(
                    &CreateWindow {
                        session: session.name.clone(),
                        name: Some("second window".to_owned()),
                        cwd: Some(temp.path().to_path_buf()),
                        command: vec!["cat".to_owned()],
                    },
                    &cancellation,
                )
                .await?;
            let windows = client.list_windows(&session.name, &cancellation).await?;
            assert_eq!(windows.len(), 2);
            let second_window = WindowTarget::id(windows[1].id.clone());
            client.select_window(&second_window, &cancellation).await?;
            client
                .rename_window(
                    &WindowTarget::active_session_window(&session.name),
                    "renamed: window",
                    &cancellation,
                )
                .await?;
            let windows = client.list_windows(&session.name, &cancellation).await?;
            assert_eq!(
                windows
                    .iter()
                    .find(|window| window.id == windows[1].id)
                    .unwrap()
                    .name,
                "renamed: window"
            );
            client.kill_window(&second_window, &cancellation).await?;
            assert_eq!(
                client
                    .list_windows(&session.name, &cancellation)
                    .await?
                    .len(),
                1
            );
            client
                .rename_session(&session.name, "renamed session", &cancellation)
                .await?;
            assert!(!client.session_exists(&session.name, &cancellation).await?);
            assert!(
                client
                    .session_exists("renamed session", &cancellation)
                    .await?
            );
            let old_id = client.list_sessions(&cancellation).await?[0].id.clone();
            let anchor = CreateSession {
                name: "anchor".into(),
                ..session.clone()
            };
            client.create_session(&anchor, &cancellation).await?;
            assert!(
                client
                    .kill_session("renamed session", &cancellation)
                    .await?
            );
            assert!(
                !client
                    .session_exists("renamed session", &cancellation)
                    .await?
            );
            assert_eq!(client.list_sessions(&cancellation).await?.len(), 1);
            let replacement = CreateSession {
                name: "renamed session".into(),
                ..session.clone()
            };
            client.create_session(&replacement, &cancellation).await?;
            let replacement_id = client
                .list_sessions(&cancellation)
                .await?
                .into_iter()
                .find(|s| s.name == replacement.name)
                .unwrap()
                .id;
            assert_ne!(replacement_id, old_id);
            assert!(!client.kill_session_id(&old_id, &cancellation).await?);
            assert!(
                client
                    .session_exists(&replacement.name, &cancellation)
                    .await?
            );
            assert!(
                client
                    .kill_session_id(&replacement_id, &cancellation)
                    .await?
            );
            assert!(
                client
                    .kill_session_id("renamed session", &cancellation)
                    .await
                    .is_err()
            );
            client.kill_session(&anchor.name, &cancellation).await?;
            Ok::<(), crate::TmuxError>(())
        }),
    )
    .await;
    let cleanup = client.kill_server(&CancellationToken::new()).await;
    cleanup.unwrap();
    result
        .expect("isolated tmux integration timed out")
        .unwrap();
}

async fn assert_no_injection_buffers(
    client: &TmuxClient,
    cancellation: &CancellationToken,
) -> Result<(), crate::TmuxError> {
    let output = client
        .run(
            "list-buffers",
            ["list-buffers", "-F", "#{buffer_name}"],
            None,
            cancellation,
        )
        .await?;
    assert!(output.status.success());
    assert!(
        !output
            .stdout_text()
            .lines()
            .any(|name| name.starts_with("wt-tmux-")),
        "a temporary wt paste buffer leaked"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_unchanged_terminal_config_is_not_rewritten() {
    use std::os::unix::fs::MetadataExt;
    let temp = tempdir().unwrap();
    let cache = temp.path().join("cache");
    let config = crate::write_terminal_config(&cache, temp.path(), None).unwrap();
    let first = std::fs::metadata(&config).unwrap().ino();
    assert_eq!(
        crate::write_terminal_config(&cache, temp.path(), None).unwrap(),
        config
    );
    assert_eq!(std::fs::metadata(&config).unwrap().ino(), first);
    // A new palette observation changes the content and replaces the file.
    assert!(crate::save_terminal_palette(&cache, "#ffffff", "#000000").unwrap());
    crate::write_terminal_config(&cache, temp.path(), None).unwrap();
    assert_ne!(std::fs::metadata(&config).unwrap().ino(), first);
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains("fg=#ffffff,bg=#000000")
    );
}

#[tokio::test]
async fn generated_terminal_config_reloads_navigation_without_replacing_sessions() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("empty home");
    std::fs::create_dir_all(&home).unwrap();
    let cache = temp.path().join("cache");
    let config = crate::write_terminal_config(&cache, &home, None).unwrap();
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(temp.path().join("tmux.sock")).with_config_file(&config),
    );
    let cancel = CancellationToken::new();
    let result = async {
        client
            .create_session(
                &CreateSession {
                    name: "retained".into(),
                    cwd: home.clone(),
                    command: vec!["cat".into()],
                    width: Some(80),
                    height: Some(24),
                },
                &cancel,
            )
            .await?;
        let original = client.list_sessions(&cancel).await?;
        let keys = client
            .run("list-keys", ["list-keys", "-T", "root"], None, &cancel)
            .await?;
        assert!(keys.status.success(), "{}", keys.stderr_text());
        for key in ["F10", "F11", "F12"] {
            assert!(
                keys.stdout_text()
                    .lines()
                    .any(|line| line.contains(key) && line.contains("detach-client")),
                "{}",
                keys.stdout_text()
            );
        }
        let options = client
            .run(
                "show-options",
                ["show-options", "-g", "status"],
                None,
                &cancel,
            )
            .await?;
        assert_eq!(options.stdout_text().trim(), "status off");
        crate::write_terminal_config(&cache, &home, Some("set -g status on\n")).unwrap();
        let args = client.attach_session_args("retained", crate::SessionShortcut::Harness);
        let source = args.iter().position(|arg| arg == "source-file").unwrap();
        let attach = args.iter().position(|arg| arg == "attach-session").unwrap();
        assert!(source < attach);
        let setup = client
            .run_os(
                "attach-setup",
                args[source..attach - 1].to_vec(),
                None,
                None,
                &cancel,
            )
            .await?;
        assert!(setup.status.success(), "{}", setup.stderr_text());
        let loaded = client
            .run(
                "source-file",
                ["source-file", args[source + 1].to_str().unwrap()],
                None,
                &cancel,
            )
            .await?;
        assert!(loaded.status.success(), "{}", loaded.stderr_text());
        let options = client
            .run(
                "show-options",
                ["show-options", "-g", "status"],
                None,
                &cancel,
            )
            .await?;
        assert_eq!(options.stdout_text().trim(), "status on");
        assert_eq!(client.list_sessions(&cancel).await?, original);
        Ok::<(), crate::TmuxError>(())
    }
    .await;
    client.kill_server(&cancel).await.unwrap();
    result.unwrap();
}

#[test]
fn empty_terminal_preamble_still_has_palette_and_board_return_keys() {
    let temp = tempdir().unwrap();
    save_terminal_palette(temp.path(), "#ffffff", "#000000").unwrap();
    let config = crate::write_terminal_config(temp.path(), temp.path(), Some("")).unwrap();
    let content = std::fs::read_to_string(config).unwrap();
    assert!(!content.contains("set -g mouse"));
    assert!(content.contains("window-active-style 'fg=#ffffff,bg=#000000'"));
    for (key, kind, code) in [
        ("F10", "shell", 110),
        ("F11", "diff", 111),
        ("F12", "harness", 112),
    ] {
        assert!(content.contains(&format!(
            "bind-key -n {key} if-shell -F '#{{==:#{{@wt-shortcut}},{kind}}}' 'detach-client'"
        )));
        assert!(content.contains(&format!("detach-client -E \"exit {code}\"")));
    }
    assert!(content.contains("remain-on-exit-format"));
}

#[tokio::test]
async fn large_pinned_environment_survives_command_transport_and_retained_retry() {
    let temp = tempdir().unwrap();
    let value = format!(
        "quote'\"\\\t\r\n$HOME; new-session -s injected\n#{}",
        "x".repeat(40_000)
    );
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(temp.path().join("tmux.sock")).with_config_file(PathBuf::from("/dev/null")),
    )
    .with_session_environment([("WT_QA_VALUE".into(), value.clone())])
    .with_failure_retention();
    let cancel = CancellationToken::new();
    let result = async {
        // Exercise both the cold server and an already running server. Each
        // request exceeds tmux's client frame even before its shell command.
        for name in ["~first", "second"] {
            let cwd = temp.path().join(name);
            std::fs::create_dir(&cwd).unwrap();
            client
                .create_session(
                    &CreateSession {
                        name: name.into(),
                        cwd: cwd.clone(),
                        command: vec![
                            "sh".into(),
                            "-c".into(),
                            "printf '%s' \"$WT_QA_VALUE\" > observed; exit 23".into(),
                        ],
                        width: Some(80),
                        height: Some(24),
                    },
                    &cancel,
                )
                .await?;
            for attempt in 0..2 {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                loop {
                    if client
                        .list_panes(name, &cancel)
                        .await?
                        .iter()
                        .any(|pane| pane.dead)
                    {
                        break;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        let panes = client.list_panes(name, &cancel).await?;
                        let command = client.run("display-message", ["display-message", "-p", "-t", name, "#{pane_start_command}"], None, &cancel).await?;
                        let output = client.capture_pane(&PaneTarget::active_session_pane(name), Some(20), &cancel).await?;
                        return Err(crate::TmuxError::MalformedOutput {
                            operation: "retained-pane-test",
                            line: format!("pane was not retained: session={name} attempt={attempt} panes={panes:?} command_len={} output={output:?}", command.stdout.len()),
                        });
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert_eq!(
                    std::fs::read_to_string(cwd.join("observed")).unwrap(),
                    value
                );
                if attempt == 0 {
                    std::fs::remove_file(cwd.join("observed")).unwrap();
                    let target = format!("{}:", exact_session_target(name));
                    let retry = client
                        .run(
                            "respawn-pane",
                            ["respawn-pane", "-t", &target],
                            None,
                            &cancel,
                        )
                        .await?;
                    assert!(retry.status.success(), "{}", retry.stderr_text());
                }
            }
        }
        let sessions = client.list_sessions(&cancel).await?;
        assert_eq!(sessions.len(), 2, "quoted environment injected a command");
        Ok::<(), crate::TmuxError>(())
    }
    .await;
    client.kill_server(&CancellationToken::new()).await.unwrap();
    result.unwrap();
}

#[tokio::test]
async fn creation_records_session_identity_in_the_same_server_request() {
    let temp = tempdir().unwrap();
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(temp.path().join("tmux.sock")),
    );
    let cancel = CancellationToken::new();
    let result = async {
        client
            .create_session_with_options(
                &CreateSession {
                    name: "identity".into(),
                    cwd: temp.path().into(),
                    command: vec!["cat".into()],
                    width: None,
                    height: None,
                },
                &[("@wt-harness-session-id", "session-with-quoted-\"value")],
                &cancel,
            )
            .await?;
        let sessions = client.list_sessions(&cancel).await?;
        assert_eq!(
            sessions[0].harness_session_id.as_deref(),
            Some("session-with-quoted-\"value")
        );
        Ok::<(), crate::TmuxError>(())
    }
    .await;
    client.kill_server(&CancellationToken::new()).await.unwrap();
    result.unwrap();
}

#[tokio::test]
async fn failed_commands_remain_visible_and_retry_without_killing_live_commands() {
    let temp = tempdir().unwrap();
    let config =
        crate::write_terminal_config(temp.path(), temp.path(), Some("set -g remain-on-exit off"))
            .unwrap();
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(temp.path().join("tmux.sock")).with_config_file(config),
    )
    .with_failure_retention();
    let cancel = CancellationToken::new();
    let result = async {
        client.create_session(&CreateSession {
            name: "failure".into(), cwd: temp.path().into(),
            command: vec!["sh".into(), "-c".into(), "if [ -f retried ]; then exec cat; else touch retried; echo bootstrap-failed; exit 23; fi".into()],
            width: Some(80), height: Some(24),
        }, &cancel).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if client.list_panes("failure", &cancel).await?.iter().any(|pane| pane.dead) { break; }
            assert!(tokio::time::Instant::now() < deadline, "failed pane was not retained");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let output = client.capture_pane(&PaneTarget::active_session_pane("failure"), Some(100), &cancel).await?;
        assert!(output.contains("bootstrap-failed"), "{output}");
        let retry = client.run("if-shell", ["if-shell", "-t", "=failure:", "-F", "#{pane_dead}", "respawn-pane -t =failure:", "send-keys -t =failure: Enter"], None, &cancel).await?;
        assert!(retry.status.success(), "{}", retry.stderr_text());
        let panes = client.list_panes("failure", &cancel).await?;
        assert!(!panes[0].dead);
        let pid = panes[0].pid;
        let enter = client.run("if-shell", ["if-shell", "-t", "=failure:", "-F", "#{pane_dead}", "respawn-pane -t =failure:", "send-keys -t =failure: Enter"], None, &cancel).await?;
        assert!(enter.status.success());
        assert_eq!(client.list_panes("failure", &cancel).await?[0].pid, pid);
        // A successful retry must clear its previous failure retention.
        client.send_keys(&PaneTarget::active_session_pane("failure"), &["C-d"], &cancel).await?;
        await_session_exit(&client, "failure", &cancel).await?;
        client.create_session(&CreateSession {
            name: "success".into(), cwd: temp.path().into(),
            command: vec!["true".into()], width: None, height: None,
        }, &cancel).await?;
        await_session_exit(&client, "success", &cancel).await?;
        let background = TmuxClient::new(ProcessRunner::default(), client.server().clone());
        background.create_session(&CreateSession {
            name: "background".into(), cwd: temp.path().into(),
            command: vec!["false".into()], width: None, height: None,
        }, &cancel).await?;
        await_session_exit(&background, "background", &cancel).await?;
        Ok::<(), crate::TmuxError>(())
    }.await;
    client.kill_server(&cancel).await.unwrap();
    result.unwrap();
}

async fn await_session_exit(
    client: &TmuxClient,
    name: &str,
    cancel: &CancellationToken,
) -> Result<(), crate::TmuxError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while client.session_exists(name, cancel).await? {
        if tokio::time::Instant::now() >= deadline {
            let target = exact_pane_target(name);
            let detail = client.run("list-panes", ["list-panes", "-t", &target, "-F", "pid=#{pane_pid} dead=#{pane_dead} status=#{pane_dead_status} command=#{pane_current_command}"], None, cancel).await?;
            let screen = client
                .capture_pane(&PaneTarget::active_session_pane(name), None, cancel)
                .await?;
            panic!(
                "session {name} unexpectedly retained: {}\n{screen}",
                detail.stdout_text()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

#[tokio::test]
async fn supervised_terminal_retains_signal_failures_and_preserves_quoted_arguments() {
    let temp = tempdir().unwrap();
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(temp.path().join("tmux.sock")).with_config_file("/dev/null"),
    )
    .with_failure_retention();
    let cancel = CancellationToken::new();
    for (name, command, expected) in [
        ("exit", vec!["sh", "-c", "exit 27"], 27),
        ("signal", vec!["sh", "-c", "kill -TERM $$"], 143),
        ("interrupt", vec!["sh", "-c", "kill -INT $$"], 130),
        (
            "terminal",
            vec![
                "sh",
                "-c",
                "test -t 0 && test -t 1 && printf READY && exec cat",
            ],
            130,
        ),
        (
            "quoted",
            vec![
                "sh",
                "-c",
                "test \"$1\" = 'spaces ; $(false)'",
                "sh",
                "spaces ; $(false)",
            ],
            0,
        ),
    ] {
        client
            .create_session(
                &CreateSession {
                    name: name.into(),
                    cwd: temp.path().into(),
                    command: command.into_iter().map(str::to_owned).collect(),
                    width: None,
                    height: None,
                },
                &cancel,
            )
            .await
            .unwrap();
        if name == "terminal" {
            let target = PaneTarget::active_session_pane(name);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !client
                .capture_pane(&target, Some(10), &cancel)
                .await
                .unwrap()
                .contains("READY")
            {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "foreground command lacks a TTY"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            client.send_keys(&target, &["C-c"], &cancel).await.unwrap();
        }
        if expected == 0 {
            await_session_exit(&client, name, &cancel).await.unwrap();
            continue;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = client
                .run(
                    "display-message",
                    [
                        "display-message",
                        "-p",
                        "-t",
                        &exact_pane_target(name),
                        "#{pane_dead}:#{@wt-terminal-exit-status}",
                    ],
                    None,
                    &cancel,
                )
                .await
                .unwrap();
            if status.stdout_text().trim() == format!("1:{expected}") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{name}: expected {expected}, got {}",
                status.stdout_text()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    client.kill_server(&cancel).await.unwrap();
}

fn probe_output(code: i32, stderr: &str) -> wt_platform::process::ProcessOutput {
    use std::os::unix::process::ExitStatusExt;
    wt_platform::process::ProcessOutput {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
        stdout_truncated: false,
        stderr_truncated: false,
        elapsed: Duration::ZERO,
    }
}

#[tokio::test]
async fn listing_panes_on_a_server_with_no_sessions_is_an_empty_list() {
    let session = || crate::SessionInfo {
        name: "one".into(),
        id: "$1".into(),
        created_at: 0,
        attached_clients: 0,
        window_count: 1,
        harness_session_id: None,
        close_requested_at: None,
        close_owner: None,
    };
    assert!(
        crate::server_without_sessions(&probe_output(1, "no current target\n"), async {
            Ok(vec![])
        })
        .await
        .unwrap()
    );
    assert!(
        !crate::server_without_sessions(&probe_output(1, "no current target"), async {
            Ok(vec![session()])
        })
        .await
        .unwrap()
    );
    assert!(
        !crate::server_without_sessions(&probe_output(1, "Permission denied"), async {
            panic!("other failures must not request inventory")
        })
        .await
        .unwrap()
    );
}

/// Against a real server kept with no sessions.
#[tokio::test]
async fn a_real_empty_server_lists_no_panes() {
    let dir = tempfile::Builder::new()
        .prefix("wt-tx-")
        .tempdir_in("/tmp")
        .unwrap();
    let server = crate::TmuxServer::at(dir.path().join("s"))
        .with_cwd(dir.path())
        .with_config_file("/dev/null");
    let client = crate::TmuxClient::new(wt_platform::process::ProcessRunner::default(), server);
    let cancel = tokio_util::sync::CancellationToken::new();
    let socket = dir.path().join("s");
    let started = std::process::Command::new("tmux")
        .arg("-S")
        .arg(&socket)
        .args([
            "-f",
            "/dev/null",
            "start-server",
            ";",
            "set",
            "-g",
            "exit-empty",
            "off",
        ])
        .status();
    if !started.is_ok_and(|status| status.success()) {
        // CI installs tmux, so there a server that cannot start is a failure.
        assert!(
            std::env::var_os("CI").is_none(),
            "tmux could not start a server at {}",
            socket.display()
        );
        eprintln!("skipping a_real_empty_server_lists_no_panes: tmux could not start a server");
        return;
    }
    let listed = client.list_all_panes(&cancel).await;
    let _ = std::process::Command::new("tmux")
        .arg("-S")
        .arg(&socket)
        .arg("kill-server")
        .status();
    assert_eq!(listed.unwrap(), []);
}

#[tokio::test]
async fn missing_current_target_requires_inventory_and_keeps_exact_identity() {
    for (target, names, expected) in [
        ("=gone", vec![], false),
        ("=gone", vec![("gone-other", "$1")], false),
        ("=gone", vec![("gone", "$1")], true),
        ("$1", vec![("renamed", "$1")], true),
        ("$2", vec![("renamed", "$1")], false),
    ] {
        let mut observed = false;
        let result = crate::session_presence_after_failure(
            &probe_output(1, "no current target\n"),
            target,
            async {
                observed = true;
                Ok(names
                    .into_iter()
                    .map(|(name, id)| crate::SessionInfo {
                        name: name.into(),
                        id: id.into(),
                        created_at: 0,
                        attached_clients: 0,
                        window_count: 1,
                        harness_session_id: None,
                        close_requested_at: None,
                        close_owner: None,
                    })
                    .collect())
            },
        )
        .await
        .unwrap();
        assert!(observed);
        assert_eq!(result, Some(expected));
    }
    let failure = crate::session_presence_after_failure(
        &probe_output(1, "no current target"),
        "=gone",
        async {
            Err(crate::command_error(
                "list-sessions",
                probe_output(1, "Permission denied"),
            ))
        },
    )
    .await;
    assert!(failure.is_err(), "failed inventory is not proof of absence");
    for message in [
        "server exited unexpectedly",
        "Permission denied",
        "no current target\nextra failure",
    ] {
        let result =
            crate::session_presence_after_failure(&probe_output(1, message), "=gone", async {
                panic!("unclassified errors must not request inventory")
            })
            .await
            .unwrap();
        assert_eq!(result, None);
    }
}

/// A board starts the private server with no session: it loads the
/// configuration file a first session would and outlives having none.
#[tokio::test]
async fn an_empty_server_starts_with_its_config_and_stays() {
    if std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .is_err()
    {
        return;
    }
    let temp = tempdir().unwrap();
    let config = temp.path().join("tmux.conf");
    std::fs::write(&config, "set -s @wt-probe loaded\n").unwrap();
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(temp.path().join("tmux.sock")).with_config_file(config),
    );
    let cancel = CancellationToken::new();
    assert!(!client.server_answers(&cancel).await);
    let result = async {
        client.start_empty_server(&cancel).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(client.server_answers(&cancel).await, "the server left");
        assert!(client.list_sessions(&cancel).await?.is_empty());
        assert_eq!(
            client
                .get_option(&crate::OptionScope::Server, "@wt-probe", &cancel)
                .await?
                .as_deref(),
            Some("loaded")
        );
        Ok::<(), crate::TmuxError>(())
    }
    .await;
    client.kill_server(&cancel).await.unwrap();
    result.unwrap();
}

#[tokio::test]
async fn exact_session_probes_and_removal_work_on_a_live_empty_server() {
    if std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .is_err()
    {
        return;
    }
    let temp = tempdir().unwrap();
    let config = temp.path().join("tmux.conf");
    std::fs::write(&config, "set -g exit-empty off\n").unwrap();
    let client = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(temp.path().join("tmux.sock")).with_config_file(config),
    );
    let cancel = CancellationToken::new();
    let result = async {
        client
            .create_session(
                &CreateSession {
                    name: "kept-other".into(),
                    cwd: temp.path().into(),
                    command: vec!["cat".into()],
                    width: None,
                    height: None,
                },
                &cancel,
            )
            .await?;
        assert!(!client.session_exists("kept", &cancel).await?);
        assert!(client.session_exists("kept-other", &cancel).await?);
        assert!(client.kill_session("kept-other", &cancel).await?);
        assert!(client.list_sessions(&cancel).await?.is_empty());
        assert!(!client.session_exists("kept-other", &cancel).await?);
        assert!(!client.kill_session("kept-other", &cancel).await?);
        Ok::<(), crate::TmuxError>(())
    }
    .await;
    client.kill_server(&cancel).await.unwrap();
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn shutdown_read_race_requires_a_new_observation_and_preserves_uncertainty() {
    for (code, stderr) in [
        (0, ""),
        (1, "no server running on /tmp/fixture.sock"),
        (1, "Permission denied"),
    ] {
        let mut replies = std::collections::VecDeque::from([
            probe_output(1, "server exited unexpectedly\n"),
            probe_output(code, stderr),
        ]);
        let result = crate::observe_after_server_exit(
            "has-session",
            Duration::from_secs(1),
            &CancellationToken::new(),
            |_| std::future::ready(Ok(replies.pop_front().expect("only two reads"))),
        )
        .await
        .unwrap();
        assert!(
            replies.is_empty(),
            "transport loss must be followed by an actual read"
        );
        assert_eq!(result.status.code(), Some(code));
        assert_eq!(result.stderr_text(), stderr);
        assert_eq!(
            crate::tmux_server_definitely_absent(&result.stderr_text()),
            stderr.starts_with("no server")
        );
    }
    let mut reads = 0;
    let result = crate::observe_after_server_exit(
        "list-sessions",
        Duration::from_secs(1),
        &CancellationToken::new(),
        |_| {
            reads += 1;
            std::future::ready(Ok(probe_output(1, "server exited unexpectedly")))
        },
    )
    .await
    .unwrap();
    assert_eq!(reads, 3);
    assert!(!crate::tmux_server_definitely_absent(&result.stderr_text()));
    assert!(!result.status.success());
}

#[tokio::test(start_paused = true)]
async fn shutdown_reobservation_never_replays_mutations_and_obeys_budget_and_cancel() {
    for operation in [
        "new-session",
        "respawn-pane",
        "send-keys",
        "set-option",
        "kill-session",
        "kill-server",
    ] {
        let mut attempts = 0;
        crate::observe_after_server_exit(
            operation,
            Duration::from_secs(1),
            &CancellationToken::new(),
            |_| {
                attempts += 1;
                std::future::ready(Ok(probe_output(1, "server exited unexpectedly")))
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts, 1, "must not replay {operation}");
    }
    let mut attempts = 0;
    crate::observe_after_server_exit(
        "has-session",
        Duration::from_millis(10),
        &CancellationToken::new(),
        |_| {
            attempts += 1;
            std::future::ready(Ok(probe_output(1, "server exited unexpectedly")))
        },
    )
    .await
    .unwrap();
    assert_eq!(attempts, 1, "retry must fit the original timeout");
    let cancellation = CancellationToken::new();
    let mut attempts = 0;
    let result = crate::observe_after_server_exit(
        "has-session",
        Duration::from_secs(1),
        &cancellation,
        |_| {
            attempts += 1;
            cancellation.cancel();
            std::future::ready(Ok(probe_output(1, "server exited unexpectedly")))
        },
    )
    .await;
    assert!(matches!(
        result,
        Err(wt_platform::process::ProcessError::Cancelled { .. })
    ));
    assert_eq!(attempts, 1);
}

#[test]
fn workload_prefix_executes_inside_retention_and_preserves_literal_arguments() {
    let temp = tempdir().unwrap();
    let output = temp.path().join("args");
    let prefix = vec![
        "/bin/sh".into(),
        "-c".into(),
        "exec \"$@\"".into(),
        "prefix".into(),
    ];
    let client = TmuxClient::new(ProcessRunner::default(), TmuxServer::named("fixture"))
        .with_command_prefix(prefix);
    let argument = "a '$HOME; touch injected\nsecond line";
    let command = vec![
        "/bin/sh".into(),
        "-c".into(),
        "printf '%s' \"$1\" > \"$2\"".into(),
        "job".into(),
        argument.into(),
        output.to_string_lossy().into_owned(),
    ];
    let session = CreateSession {
        name: "job".into(),
        cwd: temp.path().to_path_buf(),
        command: command.clone(),
        width: None,
        height: None,
    };
    let args = client.create_session_args(&session);
    let result = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(args.last().unwrap())
        .current_dir(temp.path())
        .status()
        .unwrap();
    assert!(result.success());
    assert_eq!(std::fs::read_to_string(&output).unwrap(), argument);
    assert!(!temp.path().join("injected").exists());
    let args = client
        .clone()
        .with_failure_retention()
        .create_session_args(&session);
    let shell = args.last().unwrap().to_string_lossy();
    let supervisor_position = shell.find("@wt-terminal-supervisor").unwrap();
    let workload_position = shell.find("prefix").unwrap();
    assert!(
        supervisor_position < workload_position,
        "the pane supervisor must remain outside the job"
    );
    let window = CreateWindow {
        session: "job".into(),
        name: None,
        cwd: None,
        command,
    };
    let args = client.create_window_args(&window);
    assert!(
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(args.last().unwrap())
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(std::fs::read_to_string(&output).unwrap(), argument);
}
