use std::{collections::BTreeMap, fs, path::Path};

use wt_config::{Config, LoadOptions};

fn options(cwd: &Path, home: &Path, env: &[(&str, &str)]) -> LoadOptions {
    LoadOptions::new(
        cwd,
        home,
        env.iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn minimal_config(extra: &str) -> String {
    format!(
        "[paths]\nmain_clone = '/repo'\nworktree_root = '/repo/worktrees'\n\n[branch]\nprefix = 'm'\n{extra}"
    )
}

#[test]
fn a_process_loads_its_selected_remote_config_without_mutating_another_selection() {
    let temp = tempfile::tempdir().unwrap();
    let first_path = temp.path().join("first.toml");
    let second_path = temp.path().join("second.toml");
    fs::write(
        &first_path,
        minimal_config("\n[[remotes]]\nhost = 'buildbox'\nconfig = '/etc/wt/first.toml'\n"),
    )
    .unwrap();
    fs::write(
        &second_path,
        minimal_config("\n[[remotes]]\nhost = 'buildbox'\nconfig = '/etc/wt/second.toml'\n"),
    )
    .unwrap();

    let first = Config::load(&options(
        temp.path(),
        temp.path(),
        &[("WT_CONFIG", first_path.to_str().unwrap())],
    ))
    .unwrap();
    let second = Config::load(&options(
        temp.path(),
        temp.path(),
        &[("WT_CONFIG", second_path.to_str().unwrap())],
    ))
    .unwrap();

    assert_eq!(first.remotes[0].host, "buildbox");
    assert_eq!(second.remotes[0].host, "buildbox");
    assert_eq!(
        first.remotes[0].config.as_deref(),
        Some("/etc/wt/first.toml")
    );
    assert_eq!(
        second.remotes[0].config.as_deref(),
        Some("/etc/wt/second.toml")
    );
    assert_ne!(first.remotes[0].key(), second.remotes[0].key());
}

#[test]
fn remote_key_and_defaults_are_preserved() {
    let root = tempfile::tempdir().unwrap();
    let raw = toml::from_str(&minimal_config("\n[[remotes]]\nhost = 'worker-alias'\n")).unwrap();
    let config = Config::from_raw(raw, &options(root.path(), root.path(), &[])).unwrap();

    let remote = &config.remotes[0];
    assert_eq!(remote.host, "worker-alias");
    assert_eq!(remote.label, "worker-alias");
    assert_eq!(remote.wt_path, "~/.wt/bin/wt");
    assert_eq!(remote.config, None);
    assert_eq!(remote.key(), "worker-alias");
}

/// The singular `[remote]` table is no longer read; a leftover one is
/// ignored like any unknown table rather than failing the load.
#[test]
fn a_leftover_singular_remote_table_is_ignored() {
    let root = tempfile::tempdir().unwrap();
    let raw = toml::from_str(&minimal_config(
        "\n[remote]\nhost = 'legacy'\n\n[[remotes]]\nhost = 'one'\nconfig = '~/one.toml'\n",
    ))
    .unwrap();
    let config = Config::from_raw(raw, &options(root.path(), root.path(), &[])).unwrap();

    assert_eq!(
        config
            .remotes
            .iter()
            .map(|remote| remote.host.as_str())
            .collect::<Vec<_>>(),
        ["one"]
    );
}

#[test]
fn duplicate_ssh_destinations_are_rejected_even_when_config_differs() {
    let root = tempfile::tempdir().unwrap();
    let raw = toml::from_str(&minimal_config(
        "\n[[remotes]]\nhost = 'worker'\nconfig = '/one.toml'\n\n[[remotes]]\nhost = 'worker'\nconfig = '/two.toml'\n",
    ))
    .unwrap();
    let error = Config::from_raw(raw, &options(root.path(), root.path(), &[])).unwrap_err();

    assert!(error.to_string().contains("duplicates SSH host"));
}

#[test]
fn option_like_or_whitespace_hosts_and_relative_or_control_paths_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    for (host, config) in [
        ("-oProxyCommand=bad", "/etc/wt.toml"),
        ("user@host name", "/etc/wt.toml"),
        ("worker", "relative.toml"),
        ("worker", "/etc/wt/\u{7f}bad.toml"),
    ] {
        let raw = toml::Value::Table({
            let mut table = toml::map::Map::new();
            table.insert(
                "paths".into(),
                toml::Value::Table(toml::map::Map::from_iter([
                    ("main_clone".into(), toml::Value::String("/repo".into())),
                    (
                        "worktree_root".into(),
                        toml::Value::String("/repo/worktrees".into()),
                    ),
                ])),
            );
            table.insert(
                "branch".into(),
                toml::Value::Table(toml::map::Map::from_iter([(
                    "prefix".into(),
                    toml::Value::String("m".into()),
                )])),
            );
            table.insert(
                "remotes".into(),
                toml::Value::Array(vec![toml::Value::Table(toml::map::Map::from_iter([
                    ("host".into(), toml::Value::String(host.into())),
                    ("config".into(), toml::Value::String(config.into())),
                ]))]),
            );
            table
        });
        assert!(
            Config::from_raw(raw, &options(root.path(), root.path(), &[])).is_err(),
            "accepted host={host:?} config={config:?}"
        );
    }
}

#[test]
fn managed_remote_derives_its_worker_layout_from_repository_identity() {
    let root = tempfile::tempdir().unwrap();
    let raw = toml::from_str(&minimal_config(
        "\n[[remotes]]\nhost = 'beast'\nmanaged = true\n\n[[remotes]]\nhost = 'plain'\n\n[managed.env]\nCLOUDFLARE_API_TOKEN = 'op read op://dev/cf/token'\n",
    ))
    .unwrap();
    let config = Config::from_raw(raw, &options(root.path(), root.path(), &[])).unwrap();

    let managed = &config.remotes[0];
    let root_dir = format!(".local/share/wt/managed/{}", config.repo_id);
    assert!(managed.managed);
    assert_eq!(managed.managed_root.as_deref(), Some(root_dir.as_str()));
    assert_eq!(
        managed.config.as_deref(),
        Some(format!("~/{root_dir}/config.toml").as_str())
    );
    assert_eq!(managed.wt_path, format!("~/{root_dir}/bin/wt"));
    assert_eq!(
        managed.env_file().as_deref(),
        Some(format!("~/{root_dir}/env.sh").as_str())
    );

    let plain = &config.remotes[1];
    assert!(!plain.managed);
    assert_eq!(plain.env_file(), None);
    assert_eq!(plain.config, None);
    assert_eq!(
        config.managed.env["CLOUDFLARE_API_TOKEN"],
        "op read op://dev/cf/token"
    );
}

#[test]
fn managed_files_resolve_controller_sources_and_reject_unsafe_destinations() {
    let root = tempfile::tempdir().unwrap();
    let raw = toml::from_str(&minimal_config("\n[managed.files]\n'scripts/helper.py' = '~/.dotfiles/helper.py'\n'data/file' = 'assets/file'\n")).unwrap();
    let config = Config::from_raw(raw, &options(root.path(), root.path(), &[])).unwrap();
    assert_eq!(
        config.managed.files["scripts/helper.py"],
        root.path().join(".dotfiles/helper.py")
    );
    assert_eq!(
        config.managed.files["data/file"],
        Path::new("/repo/assets/file")
    );
    for destination in [
        "../escape",
        "/absolute",
        "./relative",
        "a/../b",
        "a//b",
        ".wt-tree-files",
        "line\nbreak",
    ] {
        let mut raw: toml::Value = toml::from_str(&minimal_config("")).unwrap();
        raw.as_table_mut().unwrap().insert(
            "managed".into(),
            toml::Value::Table(toml::Table::from_iter([(
                "files".into(),
                toml::Value::Table(toml::Table::from_iter([(
                    destination.into(),
                    toml::Value::String("source".into()),
                )])),
            )])),
        );
        let error = Config::from_raw(raw, &options(root.path(), root.path(), &[]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("managed.files"), "{destination}: {error}");
    }
    for extra in [
        "\n[managed.files]\n'a' = 'source'\n'a/b' = 'source'",
        "\n[managed.files]\n'a' = ''",
        "\n[managed.env]\nWT_MANAGED_FILES = 'echo nope'",
    ] {
        let raw = toml::from_str(&minimal_config(extra)).unwrap();
        assert!(Config::from_raw(raw, &options(root.path(), root.path(), &[])).is_err());
    }
}

#[test]
fn managed_remote_rejects_hand_selected_config_and_reserved_variables() {
    let root = tempfile::tempdir().unwrap();
    let raw = toml::from_str(&minimal_config(
        "\n[[remotes]]\nhost = 'beast'\nmanaged = true\nconfig = '/etc/wt.toml'\n\n[managed.env]\nCODEX_HOME = 'echo x'\nlower = 'echo y'\nEMPTY = ' '\n",
    ))
    .unwrap();
    let error = Config::from_raw(raw, &options(root.path(), root.path(), &[]))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("managed remotes generate their worker config"),
        "{error}"
    );
    assert!(
        error.contains("managed.env.CODEX_HOME: wt owns this variable"),
        "{error}"
    );
    assert!(
        error.contains("managed.env.lower: names must be uppercase"),
        "{error}"
    );
    assert!(
        error.contains("managed.env.EMPTY: the command is empty"),
        "{error}"
    );
}

#[test]
fn managed_services_preserve_literal_argv_and_reject_invalid_allowlists() {
    let root = tempfile::tempdir().unwrap();
    let make_raw = |name: &str, argv: Vec<&str>| {
        let mut raw: toml::Value = toml::from_str(&minimal_config("")).unwrap();
        raw.as_table_mut().unwrap().insert(
            "managed".into(),
            toml::Value::Table(toml::Table::from_iter([(
                "services".into(),
                toml::Value::Table(toml::Table::from_iter([(
                    name.into(),
                    toml::Value::Array(
                        argv.into_iter()
                            .map(|arg| toml::Value::String(arg.into()))
                            .collect(),
                    ),
                )])),
            )])),
        );
        raw
    };
    let config = Config::from_raw(
        make_raw(
            "tracker-v2",
            vec![
                "/path with spaces/bridge",
                "$HOME",
                "$(touch /tmp/not-executed)",
                "",
            ],
        ),
        &options(root.path(), root.path(), &[]),
    )
    .unwrap();
    assert_eq!(
        config.managed.services["tracker-v2"],
        [
            "/path with spaces/bridge",
            "$HOME",
            "$(touch /tmp/not-executed)",
            ""
        ]
    );
    for (name, argv) in [
        ("", vec!["bridge"]),
        ("has space", vec!["bridge"]),
        ("__wt_status", vec!["bridge"]),
        ("__wt_future", vec!["bridge"]),
        ("a/b", vec!["bridge"]),
        ("tracker", vec![]),
        ("tracker", vec!["  "]),
        ("tracker", vec!["bridge", "nul\0byte"]),
    ] {
        let error = Config::from_raw(
            make_raw(name, argv),
            &options(root.path(), root.path(), &[]),
        )
        .unwrap_err();
        assert!(error.to_string().contains("managed.services"), "{error}");
    }
}
