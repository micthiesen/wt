use std::fs;
use std::path::Path;
use wt_config::{
    ActivityPane, Config, ConfigError, EffectTag, HarnessId, LoadOptions, ReviewBotMode,
};

fn options(cwd: &Path, home: &Path, env: &[(&str, &str)]) -> LoadOptions {
    LoadOptions::new(
        cwd,
        home,
        env.iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect(),
    )
}

fn toml_value(text: &str) -> toml::Value {
    toml::from_str(text).unwrap()
}

fn minimal_config(root: &Path) -> String {
    format!(
        "[paths]\nmain_clone = {:?}\nworktree_root = {:?}\n\n[branch]\nprefix = 'm'\n",
        root.join("main").display().to_string(),
        root.join("worktrees").display().to_string()
    )
}

#[test]
fn only_supported_session_harnesses_are_accepted_and_one_must_remain_visible() {
    let root = tempfile::tempdir().unwrap();
    let opts = options(root.path(), root.path(), &[]);
    let base = minimal_config(root.path());
    let opencode = format!("{base}\n[harness]\nprimary = 'opencode'\nhidden = ['claude']\n");
    assert_eq!(
        Config::from_raw(toml_value(&opencode), &opts)
            .unwrap()
            .harness
            .primary,
        HarnessId::Opencode
    );
    let unsupported = format!("{base}\n[harness]\nprimary = 'unknown-agent'\n");
    assert!(Config::from_raw(toml_value(&unsupported), &opts).is_err());
    let all_hidden = format!("{base}\n[harness]\nhidden = ['claude', 'opencode']\n");
    assert!(Config::from_raw(toml_value(&all_hidden), &opts).is_err());
}

/// Codex and Pi were removed. A configuration that still names them loads
/// with a warning for each, as if they were not there.
#[test]
fn a_removed_harness_in_the_harness_section_warns_instead_of_failing() {
    let root = tempfile::tempdir().unwrap();
    let opts = options(root.path(), root.path(), &[]);
    let base = minimal_config(root.path());
    let retired = format!(
        "{base}\n[harness]\nprimary = 'codex'\nhidden = ['codex', 'opencode', 'pi']\nwt_session = 'pi'\n"
    );
    let config = Config::from_raw(toml_value(&retired), &opts).unwrap();
    assert_eq!(config.harness.primary, HarnessId::Claude);
    assert_eq!(config.harness.hidden, [HarnessId::Opencode].into());
    assert_eq!(config.harness.wt_session, None);
    let warned = |key: &str, value: &str| {
        config
            .warnings
            .iter()
            .filter(|warning| warning.starts_with(&format!("{key}: \"{value}\" is ignored")))
            .count()
    };
    assert_eq!(
        warned("harness.primary", "codex"),
        1,
        "{:?}",
        config.warnings
    );
    assert_eq!(warned("harness.hidden", "codex"), 1);
    assert_eq!(warned("harness.hidden", "pi"), 1);
    assert_eq!(warned("harness.wt_session", "pi"), 1);
    assert_eq!(config.warnings.len(), 4, "{:?}", config.warnings);
}

#[test]
fn wt_session_harness_is_opt_in_validated_and_must_stay_visible() {
    let root = tempfile::tempdir().unwrap();
    let opts = options(root.path(), root.path(), &[]);
    let base = minimal_config(root.path());
    let unset = Config::from_raw(toml_value(&base), &opts).unwrap();
    assert_eq!(unset.harness.wt_session, None);

    let pinned = format!("{base}\n[harness]\nprimary = 'opencode'\nwt_session = 'claude'\n");
    let config = Config::from_raw(toml_value(&pinned), &opts).unwrap();
    assert_eq!(config.harness.primary, HarnessId::Opencode);
    assert_eq!(config.harness.wt_session, Some(HarnessId::Claude));

    let empty = format!("{base}\n[harness]\nwt_session = ''\n");
    assert_eq!(
        Config::from_raw(toml_value(&empty), &opts)
            .unwrap()
            .harness
            .wt_session,
        None
    );

    let unknown = format!("{base}\n[harness]\nwt_session = 'gpt'\n");
    let error = Config::from_raw(toml_value(&unknown), &opts)
        .unwrap_err()
        .to_string();
    assert!(error.contains("harness.wt_session"), "{error}");

    let hidden = format!("{base}\n[harness]\nhidden = ['opencode']\nwt_session = 'opencode'\n");
    let error = Config::from_raw(toml_value(&hidden), &opts)
        .unwrap_err()
        .to_string();
    assert!(error.contains("harness.wt_session"), "{error}");
}

#[test]
fn wt_session_claude_token_command_is_an_optional_argv() {
    let root = tempfile::tempdir().unwrap();
    let opts = options(root.path(), root.path(), &[]);
    let base = minimal_config(root.path());
    let unset = Config::from_raw(toml_value(&base), &opts).unwrap();
    assert_eq!(unset.harness.wt_session_claude_token_command, None);

    let set = format!(
        "{base}\n[harness]\nwt_session = 'claude'\nwt_session_claude_token_command = ['/usr/bin/security', 'find-generic-password', '-s', 'wt-claude', '-w']\n"
    );
    let config = Config::from_raw(toml_value(&set), &opts).unwrap();
    assert_eq!(
        config.harness.wt_session_claude_token_command.as_deref(),
        Some(
            &[
                "/usr/bin/security".to_owned(),
                "find-generic-password".into(),
                "-s".into(),
                "wt-claude".into(),
                "-w".into()
            ][..]
        )
    );
    // The account selector is independent of the harness pin.
    let unpinned = format!("{base}\n[harness]\nwt_session_claude_token_command = ['helper']\n");
    let config = Config::from_raw(toml_value(&unpinned), &opts).unwrap();
    assert_eq!(config.harness.wt_session, None);
    assert!(config.harness.wt_session_claude_token_command.is_some());

    for invalid in ["[]", "['']", "['  ', 'x']"] {
        let raw = format!("{base}\n[harness]\nwt_session_claude_token_command = {invalid}\n");
        let error = Config::from_raw(toml_value(&raw), &opts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("harness.wt_session_claude_token_command"),
            "{invalid}: {error}"
        );
    }
}

#[test]
fn wt_session_claude_args_are_appended_flags_that_leave_identity_to_wt() {
    let root = tempfile::tempdir().unwrap();
    let opts = options(root.path(), root.path(), &[]);
    let base = minimal_config(root.path());
    let unset = Config::from_raw(toml_value(&base), &opts).unwrap();
    assert!(unset.harness.wt_session_claude_args.is_empty());

    let set = format!(
        "{base}\n[harness]\nwt_session_claude_args = ['--permission-mode', 'acceptEdits', '--model=opus']\n"
    );
    let config = Config::from_raw(toml_value(&set), &opts).unwrap();
    assert_eq!(
        config.harness.wt_session_claude_args,
        ["--permission-mode", "acceptEdits", "--model=opus"]
    );

    for invalid in [
        "['--resume', 'x']",
        "['--session-id=x']",
        "['-p']",
        "['--bare']",
    ] {
        let raw = format!("{base}\n[harness]\nwt_session_claude_args = {invalid}\n");
        let error = Config::from_raw(toml_value(&raw), &opts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("harness.wt_session_claude_args cannot include"),
            "{invalid}: {error}"
        );
    }
}

#[test]
fn claude_env_sets_features_but_never_the_account() {
    let root = tempfile::tempdir().unwrap();
    let opts = options(root.path(), root.path(), &[]);
    let base = minimal_config(root.path());
    let unset = Config::from_raw(toml_value(&base), &opts).unwrap();
    assert!(unset.harness.claude_env.is_empty());

    let set = format!("{base}\n[harness.claude_env]\nCLAUDE_CODE_EXPERIMENTAL_CODE_MODE = '1'\n");
    let config = Config::from_raw(toml_value(&set), &opts).unwrap();
    assert_eq!(
        config
            .harness
            .claude_env
            .get("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE"),
        Some(&"1".to_owned())
    );

    for invalid in [
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CONFIG_DIR",
        "PATH",
        "WT_AGENT",
        "lower_case",
    ] {
        let raw = format!("{base}\n[harness.claude_env]\n{invalid} = 'x'\n");
        let error = Config::from_raw(toml_value(&raw), &opts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("harness.claude_env.{invalid}")),
            "{invalid}: {error}"
        );
    }
}

#[test]
fn closing_idle_landed_sessions_is_an_optional_positive_duration() {
    let root = tempfile::tempdir().unwrap();
    let opts = options(root.path(), root.path(), &[]);
    let base = minimal_config(root.path());
    let unset = Config::from_raw(toml_value(&base), &opts).unwrap();
    assert_eq!(unset.harness.close_idle_landed_after, None);

    let set = format!("{base}\n[harness]\nclose_idle_landed_after = '30m'\n");
    let config = Config::from_raw(toml_value(&set), &opts).unwrap();
    assert_eq!(
        config
            .harness
            .close_idle_landed_after
            .map(|after| after.as_ms()),
        Some(30 * 60 * 1000)
    );

    assert!(unset.harness.compact_before_close, "on unless turned off");
    let off = format!("{base}\n[harness]\ncompact_before_close = false\n");
    assert!(
        !Config::from_raw(toml_value(&off), &opts)
            .unwrap()
            .harness
            .compact_before_close
    );

    for invalid in ["'0m'", "'30'", "'soon'", "''", "'-5m'", "30"] {
        let raw = format!("{base}\n[harness]\nclose_idle_landed_after = {invalid}\n");
        let error = Config::from_raw(toml_value(&raw), &opts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("harness") && error.contains("close_idle_landed_after"),
            "{invalid}: {error}"
        );
    }
}

#[test]
fn defaults_are_typed_and_repository_derived() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let main = root.path().join("main");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&main).unwrap();
    let options = options(root.path(), &home, &[]);
    let config = Config::from_raw(toml_value(&minimal_config(root.path())), &options).unwrap();

    assert_eq!(config.branch.prefix, "m");
    assert_eq!(config.branch.base, "main");
    assert_eq!(config.harness.primary, HarnessId::Claude);
    assert!(config.paths.wt_source.is_none());
    assert!(!config.github.reviewers);
    assert_eq!(config.ui.activity_pane, ActivityPane::Column);
    assert_eq!(
        config.ui.rows,
        ["branch", "issue", "dev", "pr", "claude", "git"]
    );
    assert_eq!(config.lifecycle.env_files_to_copy, [".env"]);
    assert_eq!(
        config.diff.command,
        r#"revdiff --vim-motion --compact "$(git merge-base {{base}} HEAD || echo {{base}})""#
    );
    assert_eq!(config.actions.len(), 2);
    assert_eq!(
        config.actions[0].affects,
        Some(vec![EffectTag::Git, EffectTag::Github])
    );
    assert!(config.repo_id.contains("main"));
    assert_eq!(
        config.paths.cache_root,
        config.paths.cache_db.parent().unwrap()
    );
    assert_eq!(
        config.paths.state_db,
        config.paths.cache_root.join("wt.sqlite")
    );
}

#[test]
fn strings_and_arrays_home_expand_and_defaults_replace_explicit_empty() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let text = format!(
        "[paths]\nmain_clone = {:?}\nworktree_root = {:?}\ncache_db = '~/cache/cache.sqlite'\nwt_source = '~/Code/wt'\n\n[branch]\nprefix = 'm'\nkeep_fresh = ['release']\n\n[issue_tracker]\nurl_template = 'https://tasks/{{id}}'\nstatus_command = ['~/bin/status', '{{ids}}']\n\n[review_bot]\nunresolved_via = 'checklist'\nlogin = 'reviewer[bot]'\nsummary_marker = ['one', 'two']\n",
        root.path().join("main").display().to_string(),
        root.path().join("worktrees").display().to_string()
    );
    let opts = options(root.path(), &home, &[]);
    let config = Config::from_raw(toml_value(&text), &opts).unwrap();

    assert_eq!(config.paths.cache_db, home.join("cache/cache.sqlite"));
    assert_eq!(config.paths.wt_source, Some(home.join("Code/wt")));
    assert_eq!(
        config
            .issue_tracker
            .as_ref()
            .unwrap()
            .status_command
            .as_ref()
            .unwrap()[0],
        home.join("bin/status").display().to_string()
    );
    assert_eq!(config.review_bot.unresolved_via, ReviewBotMode::Checklist);
    assert_eq!(config.review_bot.login, "reviewer");
    assert_eq!(config.review_bot.summary_marker, ["one", "two"]);
    assert!(!config.review_bot.gate);

    // A gate is a check that fails on open threads: it needs thread mode
    // and the check's name.
    let base = text.split("[review_bot]").next().unwrap().to_owned();
    let gate = |section: &str| {
        Config::from_raw(toml_value(&format!("{base}[review_bot]\n{section}")), &opts)
    };
    let config = gate("login = 'gatebot'\ncheck_contexts = ['Gate']\ngate = true\n").unwrap();
    assert!(config.review_bot.gate);
    assert!(
        gate("unresolved_via = 'checklist'\nlogin = 'r'\nsummary_marker = 'one'\ngate = true\n")
            .is_err()
    );
    assert!(gate("login = 'gatebot'\ncheck_contexts = []\ngate = true\n").is_err());
}

#[test]
fn user_and_repository_configs_merge_tables_and_replace_arrays() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config_dir = home.join(".config/wt");
    let main = root.path().join("main");
    let worktrees = root.path().join("worktrees");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&main).unwrap();
    fs::create_dir_all(&worktrees).unwrap();
    fs::write(config_dir.join("config.toml"), "[branch]\nprefix = 'personal'\nbase = 'trunk'\nkeep_fresh = ['release', 'main']\n[ui]\nrows = ['pr', 'git']\n").unwrap();
    fs::write(main.join(".wt.toml"), format!("[paths]\nmain_clone = {:?}\nworktree_root = {:?}\n[branch]\nprefix = 'repo'\nkeep_fresh = ['release']\n[ui]\nrows = ['issue']\n", main.display().to_string(), worktrees.display().to_string())).unwrap();
    let opts = options(&main, &home, &[]);
    let config = Config::load(&opts).unwrap();

    assert_eq!(config.branch.prefix, "repo");
    assert_eq!(config.branch.base, "trunk");
    assert_eq!(config.branch.keep_fresh, ["release"]);
    assert_eq!(config.ui.rows, ["issue"]);
    assert_eq!(config.repository_config, Some(main.join(".wt.toml")));
    assert_eq!(config.tmux.socket, format!("wt-{}", config.repo_id));
}

#[test]
fn linked_worktree_uses_main_clone_config_without_inherited_repo_env() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let main = root.path().join("main");
    let wt_root = root.path().join("worktrees");
    let worktree = wt_root.join("feature");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(main.join(".git")).unwrap();
    fs::create_dir_all(worktree.join("subdir")).unwrap();
    let gitdir = main.join(".git/worktrees/feature");
    fs::create_dir_all(&gitdir).unwrap();
    fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", gitdir.display()),
    )
    .unwrap();
    fs::write(gitdir.join("commondir"), "../..\n").unwrap();
    fs::write(
        main.join(".wt.toml"),
        format!(
            "[paths]\nmain_clone = {:?}\nworktree_root = {:?}\n[branch]\nprefix = 'repo'\n",
            main.display().to_string(),
            wt_root.display().to_string()
        ),
    )
    .unwrap();
    // The ignored repository config supplies the required paths, so a fresh
    // environment needs no global config and no inherited WT_REPO_CONFIG.
    let opts = options(&worktree.join("subdir"), &home, &[]);
    let config = Config::load(&opts).unwrap();

    assert_eq!(config.repository_config, Some(main.join(".wt.toml")));
    assert_eq!(config.branch.prefix, "repo");
    assert!(config.repo_id.ends_with("-main"));
}

#[test]
fn missing_required_values_are_reported_together_and_user_file_is_required() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let opts = options(root.path(), &home, &[]);
    let error = Config::from_raw(toml_value(""), &opts)
        .unwrap_err()
        .to_string();
    assert!(error.contains("paths.main_clone is required"));
    assert!(error.contains("paths.worktree_root is required"));
    assert!(error.contains("branch.prefix is required"));
    assert!(error.contains("no .wt.toml was found"));

    let error = Config::load(&opts).unwrap_err();
    assert!(matches!(error, ConfigError::Unconfigured { .. }));
    assert!(error.to_string().contains("wt init --prefix"));
}

#[test]
fn invalid_automation_pairs_and_issue_status_contract_fail_closed() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let mut text = minimal_config(root.path());
    text.push_str("\n[[actions]]\nid='status'\nname='Set status'\nshell='true'\nissue_status='Doing'\n\n[[automations]]\nid='bad'\non='pr.checks.failed'\nrun='builtin:restack'\n");
    let error = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
        .unwrap_err()
        .to_string();
    assert!(error.contains("actions[0].issue_status requires affects = [\"issue\"]"));
    assert!(error.contains("run \"builtin:restack\" requires on = \"stack.parent_merged\""));
}

#[test]
fn the_verified_note_builtin_is_one_rule_on_its_own_trigger() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let load = |rules: &str| {
        let mut text = minimal_config(root.path());
        text.push_str(rules);
        Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
    };
    let rule = "\n[[automations]]\nid='note'\non='status.verification_recorded'\nrun='builtin:pr-verified-note'\n";
    let config = load(rule).unwrap();
    assert_eq!(config.automations[0].run, "builtin:pr-verified-note");
    // An older wt refuses a builtin it does not know on a trigger it does,
    // and with it every command, so the pair is fixed in both directions.
    for wrong in [
        rule.replace("status.verification_recorded", "status.verified"),
        rule.replace("builtin:pr-verified-note", "builtin:notify"),
    ] {
        let error = load(&wrong).unwrap_err().to_string();
        assert!(error.contains("go together"), "{error}");
    }
    let error = load(&format!("{rule}{}", rule.replace("'note'", "'again'")))
        .unwrap_err()
        .to_string();
    assert!(error.contains("only one builtin:pr-verified-note rule is allowed"));
}

#[test]
fn pr_comments_go_to_the_agent_by_one_rule_on_its_own_trigger() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let load = |rules: &str| {
        let mut text = minimal_config(root.path());
        text.push_str(rules);
        Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
    };
    let rule = "\n[[automations]]\nid='comments'\non='pr.commented'\nrun='builtin:pr-comments'\n";
    let config = load(rule).unwrap();
    assert_eq!(config.automations[0].settle_seconds, 60.0);
    for wrong in [
        rule.replace("pr.commented", "review.changes_requested"),
        rule.replace("builtin:pr-comments", "builtin:notify"),
    ] {
        let error = load(&wrong).unwrap_err().to_string();
        assert!(error.contains("go together"), "{error}");
    }
    let error = load(&format!("{rule}{}", rule.replace("'comments'", "'again'")))
        .unwrap_err()
        .to_string();
    assert!(error.contains("only one builtin:pr-comments rule is allowed"));
}

#[test]
fn an_unknown_trigger_skips_its_rule_with_a_warning_instead_of_rejecting_the_config() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let mut text = minimal_config(root.path());
    text.push_str(
        "\n[[automations]]\nid='future'\non='status.from_a_newer_wt'\nrun='builtin:notify'\nbusy='a-newer-policy'\nnew_field=1\n\
         [[automations]]\nid='kept'\non='status.ready'\nrun='builtin:notify'\n",
    );
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();
    assert_eq!(
        config
            .automations
            .iter()
            .map(|rule| rule.id.as_str())
            .collect::<Vec<_>>(),
        ["kept"]
    );
    // The rule's other fields belong to the newer wt, so none is reported.
    assert_eq!(config.warnings.len(), 1, "{:?}", config.warnings);
    assert!(config.warnings[0].contains("\"future\""));
    assert!(config.warnings[0].contains("status.from_a_newer_wt"));

    // A builtin a newer wt added to a trigger this one knows is the same
    // case; a misspelt action id is still an error.
    let mut newer = minimal_config(root.path());
    newer.push_str("\n[[automations]]\nid='later'\non='wt.merged'\nrun='builtin:from-a-newer-wt'\nnew_field=1\n");
    let config = Config::from_raw(toml_value(&newer), &options(root.path(), &home, &[])).unwrap();
    assert!(config.automations.is_empty());
    assert!(
        config.warnings[0].contains("\"later\"")
            && config.warnings[0].contains("builtin:from-a-newer-wt"),
        "{:?}",
        config.warnings
    );
    let error = Config::from_raw(
        toml_value(&newer.replace("builtin:from-a-newer-wt", "no-such-action")),
        &options(root.path(), &home, &[]),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("automations[0]"), "{error}");

    let mut missing = minimal_config(root.path());
    missing.push_str("\n[[automations]]\nid='blank'\nrun='builtin:notify'\n");
    let error = Config::from_raw(toml_value(&missing), &options(root.path(), &home, &[]))
        .unwrap_err()
        .to_string();
    assert!(error.contains("automations[0].on is required"), "{error}");
}

#[test]
fn a_routine_takes_its_settings_from_its_own_keys() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let text = format!(
        "{}\n[[automations]]\nid='docs'\non='schedule'\nschedule=' 0  9 * * mon '\nprompt=' Fix the docs. '\n\
         [[automations]]\nid='tests'\non='schedule'\nschedule='0 6 * * *'\nprompt='Fix a test.'\nmodel='Opus'\nmax_hours=1.5\nauto_merge=true\nmerge_paths=['tests/**']\nmerge_max_lines=80\n",
        minimal_config(root.path())
    );
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();
    assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    let routines: Vec<_> = config.routines().collect();
    let (rule, docs) = routines[0];
    assert_eq!(
        (rule.id.as_str(), rule.run.as_str()),
        ("docs", "builtin:routine")
    );
    assert_eq!(docs.schedule, "0 9 * * mon");
    assert_eq!(docs.prompt, "Fix the docs.");
    assert!(!docs.auto_merge, "a routine merges only when it opts in");
    assert_eq!((docs.max_hours, docs.merge_max_lines), (3.0, 500));
    let (_, tests) = routines[1];
    assert_eq!(tests.model.as_deref(), Some("opus"));
    assert!(tests.auto_merge);
    assert_eq!(tests.merge_paths, ["tests/**"]);
    assert_eq!((tests.max_hours, tests.merge_max_lines), (1.5, 80));
}

/// A routine runs with nobody watching, so a mistake in one says what it is
/// and costs that routine alone.
#[test]
fn a_mistake_in_a_routine_skips_it_and_keeps_the_rest_of_the_config() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let load = |rules: &str| {
        let text = format!(
            "{}\n{rules}\n[[automations]]\nid='kept'\non='status.ready'\nrun='builtin:notify'\n",
            minimal_config(root.path())
        );
        Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap()
    };
    let when = "schedule='0 9 * * *'\n";
    let good = "id='r'\nschedule='0 9 * * *'\nprompt='x'\n";
    for (keys, says) in [
        ("id='r'\nprompt='x'\n".to_owned(), "schedule is required"),
        (
            "id='r'\nschedule='daily'\nprompt='x'\n".to_owned(),
            "schedule ",
        ),
        (
            "id='r'\nschedule='0 9 30 2 *'\nprompt='x'\n".to_owned(),
            "schedule ",
        ),
        (format!("id='r'\n{when}"), "prompt is required"),
        (format!("id='r'\n{when}prompt=' '\n"), "prompt is required"),
        (format!("id='a b'\n{when}prompt='x'\n"), "id must be"),
        (format!("{when}prompt='x'\n"), "id must be"),
        (format!("{good}max_hours=0\n"), "max_hours"),
        (format!("{good}max_hours='3'\n"), "string"),
        (format!("{good}merge_max_lines=0\n"), "merge_max_lines"),
        (
            format!("{good}merge_paths=['a[']\nauto_merge=true\n"),
            "merge_paths",
        ),
        (format!("{good}model='no such model'\n"), "model"),
        (
            format!("{good}run='builtin:notify'\n"),
            "run does not apply",
        ),
        (
            format!("{good}auto_mrege=true\n"),
            "auto_mrege does not apply",
        ),
    ] {
        let config = load(&format!("[[automations]]\non='schedule'\n{keys}"));
        let kept: Vec<_> = config.automations.iter().map(|rule| &rule.id).collect();
        assert_eq!(kept, ["kept"], "{keys}");
        assert!(
            config.warnings.iter().any(|warning| {
                warning.contains("this routine does not run") && warning.contains(says)
            }),
            "{keys}: {:?}",
            config.warnings
        );
    }
    let config =
        load("[[automations]]\nid='r'\non='status.ready'\nrun='builtin:notify'\nauto_merge=true\n");
    assert_eq!(config.automations.len(), 2);
    assert!(
        config.warnings[0].contains("auto_merge only applies to on = \"schedule\""),
        "{:?}",
        config.warnings
    );
}

/// The routines offered in the reference are pasted into configurations.
#[test]
fn the_reference_routines_load() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let source = include_str!("../src/load.rs");
    let start = source.find("Three to start from:").unwrap();
    let block: String = source[start..]
        .lines()
        .skip_while(|line| !line.starts_with("/// ```toml"))
        .skip(1)
        .take_while(|line| !line.starts_with("/// ```"))
        .map(|line| line.trim_start_matches("///").trim_start().to_owned() + "\n")
        .collect();
    let text = format!("{}\n{block}", minimal_config(root.path()));
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();
    assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    assert_eq!(config.routines().count(), 3);
}

/// A key the palettes keep for themselves used to be swapped for another
/// letter without a word. The config still loads, and says so.
#[test]
fn an_action_key_a_palette_keeps_is_said_and_never_silently_replaced() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let action = |id: &str, key: &str, body: &str| {
        format!("\n[[actions]]\nid='{id}'\nname='{id}'\nkey='{key}'\n{body}\n")
    };
    let shell = "shell='true'";
    let load =
        |text: &str| Config::from_raw(toml_value(text), &options(root.path(), &home, &[])).unwrap();
    let mut text = minimal_config(root.path());
    for (id, key) in [("quit", "q"), ("merge", "m"), ("free", "x"), ("again", "x")] {
        text.push_str(&action(id, key, shell));
    }
    // d and s are the palette's only where a dev server is configured.
    text.push_str(&action("deploy", "d", shell));
    // A slot's action is listed on no palette that takes configured keys.
    text.push_str(&action("slot", "q", "prompt='go'\ntarget='slot'"));
    let config = load(&text);
    assert_eq!(config.actions.len(), 6, "a warning never drops an action");
    let warned = |id: &str| {
        config
            .warnings
            .iter()
            .find(|warning| warning.contains(&format!("(\"{id}\")")))
    };
    let quit = warned("quit").expect("q closes the palette");
    assert!(quit.contains("key = \"q\" is not used"), "{quit}");
    assert!(quit.contains("closing the palette"), "{quit}");
    assert!(warned("merge").unwrap().contains("merge when ready"));
    assert!(warned("again").unwrap().contains("\"free\" already has it"));
    let slot = warned("slot").expect("no menu lists it");
    assert!(slot.contains("no menu lists this action"), "{slot}");
    for id in ["free", "deploy"] {
        assert!(warned(id).is_none(), "{id}: {:?}", config.warnings);
    }
    assert_eq!(config.warnings.len(), 4);

    text.push_str("\n[dev_server]\ncommand='true'\n");
    let config = load(&text);
    assert!(
        config
            .warnings
            .iter()
            .any(|warning| warning.contains("(\"deploy\")")
                && warning.contains("starting the dev server")),
        "{:?}",
        config.warnings
    );
}

#[test]
fn action_and_automation_aliases_normalize_with_defaults_and_constraints() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let mut text = minimal_config(root.path());
    text.push_str(
        "\nbase='main'\nkeep_fresh=['release']\n\
         [[actions]]\nid='triage'\nname='Triage issue'\nshell='echo {{issue}}'\n\
         affects=['issue','issue']\nrequires=['issue.tracker','pr.ready']\n\
         issue_status='Doing'\nkey='t'\ngroup='Issues'\nexternal=true\nretry_on_failure=true\n\
         arg_prompt='Issue title'\nlabel_extract='^([A-Z]+-\\d+)'\n\
         [[automations]]\nid='review'\non='review_bot.unresolved'\nrun='triage'\n\
         [[automations]]\nid='needs-human'\non='status.needs_human'\nrun='builtin:notify'\n\
         [[automations]]\nid='advance-release'\non='branch.advanced'\nrun='builtin:notify'\nbranch=' release '\n\
         [[automations]]\nid='overdue'\non='status.verification_overdue'\nrun='builtin:notify'\nafter_days=4\n\
         [[automations]]\nid='dropped'\non='pr.merge_dropped'\nrun='builtin:notify'\n",
    );
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();

    assert_eq!(config.actions.len(), 1);
    let action = &config.actions[0];
    assert_eq!(action.kind, wt_config::ActionKind::Shell);
    assert_eq!(action.affects, Some(vec![EffectTag::Issue]));
    assert_eq!(
        action.requires,
        [
            wt_config::RequireTag::IssueTracker,
            wt_config::RequireTag::PrReady
        ]
    );
    assert_eq!(action.arg_prompt.as_ref().unwrap().label, "Issue title");
    assert_eq!(action.label_extract.as_deref(), Some("^([A-Z]+-\\d+)"));
    assert!(action.external);
    assert!(action.retry_on_failure);
    let prompt = format!(
        "{}\n[[actions]]\nid='p'\nname='P'\nprompt='go'\nretry_on_failure=true\n",
        minimal_config(root.path())
    );
    let error = Config::from_raw(toml_value(&prompt), &options(root.path(), &home, &[]))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("retry_on_failure is only valid on a shell action"),
        "{error}"
    );

    assert_eq!(config.automations.len(), 5);
    assert_eq!(
        config.automations[0].on,
        wt_config::AutomationTrigger::ReviewBotUnresolved
    );
    assert_eq!(config.automations[0].settle_seconds, 120.0);
    assert_eq!(
        config.automations[1].on,
        wt_config::AutomationTrigger::StatusNeedsHuman
    );
    assert_eq!(config.automations[1].settle_seconds, 0.0);
    assert_eq!(config.automations[2].branch.as_deref(), Some("release"));
    assert_eq!(config.automations[2].settle_seconds, 10.0);
    assert_eq!(config.automations[3].after_days, 4.0);
    assert_eq!(config.automations[3].settle_seconds, 0.0);
    assert_eq!(
        config.automations[4].on,
        wt_config::AutomationTrigger::PrMergeDropped
    );
    // GitHub's reads lag an arming; the default settle rides that out.
    assert_eq!(config.automations[4].settle_seconds, 120.0);
}

#[test]
fn action_target_slot_remains_config_compatible() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let text = format!(
        "{}\n[[actions]]\nid='slot-command'\nname='Slot command'\nprompt='Continue current work'\ntarget='slot'\n",
        minimal_config(root.path())
    );
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();
    assert_eq!(config.actions[0].target, wt_config::ActionTarget::Slot);
}

#[test]
fn environment_wins_for_config_path_and_tmux_socket() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let chosen = root.path().join("chosen.toml");
    fs::write(&chosen, minimal_config(root.path())).unwrap();
    let opts = options(
        root.path(),
        &home,
        &[
            ("WT_CONFIG", chosen.to_str().unwrap()),
            ("WT_TMUX_SOCKET", "custom-socket"),
        ],
    );
    let config = Config::load(&opts).unwrap();
    assert_eq!(config.tmux.socket, "custom-socket");
}

/// `[service]` defaults to a service that outlives its boards;
/// `WT_SERVICE=off` runs one board in-process.
#[test]
fn service_section_defaults_and_the_environment_override() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let base = minimal_config(root.path());
    let config = Config::from_raw(toml_value(&base), &options(root.path(), &home, &[])).unwrap();
    assert!(config.service.enabled);
    assert!(config.service.keep_running);
    assert_eq!(config.service.keep_awake, None);

    let text = format!("{base}\n[service]\nkeep_running = false\nkeep_awake = \"90m\"\n");
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();
    assert!(config.service.enabled);
    assert!(!config.service.keep_running);
    assert_eq!(
        config.service.keep_awake.map(wt_core::watch::Delay::as_ms),
        Some(90 * 60_000)
    );
    let bad = format!("{base}\n[service]\nkeep_awake = \"soon\"\n");
    let error = Config::from_raw(toml_value(&bad), &options(root.path(), &home, &[]))
        .unwrap_err()
        .to_string();
    assert!(error.contains("service.keep_awake"), "{error}");
    let off = options(root.path(), &home, &[("WT_SERVICE", "off")]);
    assert!(
        !Config::from_raw(toml_value(&base), &off)
            .unwrap()
            .service
            .enabled
    );
    let odd = options(root.path(), &home, &[("WT_SERVICE", "yes")]);
    let config = Config::from_raw(toml_value(&text), &odd).unwrap();
    assert!(config.service.enabled);
    assert!(
        config
            .warnings
            .iter()
            .any(|warning| warning.contains("WT_SERVICE"))
    );
}

/// Retired settings are ignored like any unknown key, and retired trigger
/// spellings skip their rule with a warning, so an old config still loads.
#[test]
fn retired_settings_load_as_unknown_keys() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let mut text = minimal_config(root.path());
    text.push_str(
        "\n[ai]\nmodel = 'x'\n[codex]\nanimations = false\n[naming]\nharness = 'codex'\n\
         [browser]\nchrome_profile = 'Default'\n[remote]\nhost = 'legacy'\n\
         [[remotes]]\nhost = 'worker'\n[instance]\nrole = 'worker'\n[notify]\ncommand = ['push']\n\
         [github]\ndefault_reviewer = 'ana'\npr_target = 'linear'\nignored_review_repositories = ['o/r']\n[service]\nenabled = false\n\
         [issue_tracker]\n[issue_tracker.linear]\nworkspace = 'acme'\n\
         [[automations]]\nid='old'\non='rabbit.unresolved'\nrun='builtin:notify'\n",
    );
    text = text.replace("[paths]\n", "[paths]\nwezterm_cli = '/bin/wezterm'\n");
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();

    for retired in ["[remote]", "[remotes]", "[instance]", "[notify]"] {
        assert!(
            config
                .warnings
                .iter()
                .any(|warning| warning.starts_with(&format!("{retired} is ignored"))),
            "{retired}: {:?}",
            config.warnings
        );
    }
    assert!(config.service.enabled);
    assert!(!config.github.reviewers);
    assert_eq!(config.issue_tracker.unwrap().url_template, None);
    assert!(config.automations.is_empty());
    assert!(
        config
            .warnings
            .iter()
            .any(|warning| warning.contains("rabbit.unresolved")),
        "{:?}",
        config.warnings
    );
    // Keys that changed behaviour say they are ignored; ones that never
    // did (`[ai]`, `[codex]`) are reported like any key wt does not read.
    for key in [
        "[remote]",
        "issue_tracker.linear",
        "github.default_reviewer",
        "github.pr_target",
        "github.ignored_review_repositories",
        "service.enabled",
    ] {
        assert!(
            config
                .warnings
                .iter()
                .any(|warning| warning.starts_with(&format!("{key} is ignored"))),
            "{key}: {:?}",
            config.warnings
        );
    }
    for section in ["ai", "codex", "naming", "browser"] {
        let warning = format!("[{section}] is not a section and has no effect");
        assert!(config.warnings.contains(&warning), "{:?}", config.warnings);
    }
    assert!(
        config
            .warnings
            .contains(&"[paths] wezterm_cli is not a setting and has no effect".to_owned()),
        "{:?}",
        config.warnings
    );
    assert!(
        !config
            .warnings
            .iter()
            .any(
                |warning| warning.contains("remote]") && warning.contains("not a section")
                    || warning.contains("default_reviewer is not")
                    || warning.contains("linear is not")
                    || warning.contains("enabled is not")
            ),
        "a retired key is said once: {:?}",
        config.warnings
    );
    let mut text = minimal_config(root.path());
    text.push_str(
        "
[ui]
sort = 'status'
owed_sections = true
[stage]
prefix = 'm-'
         [deploy.sst]
state_bucket = 'b'
",
    );
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();
    for key in ["ui.sort", "ui.owed_sections", "[stage]", "deploy.sst"] {
        assert!(
            config
                .warnings
                .iter()
                .any(|warning| warning.starts_with(&format!("{key} is ignored"))),
            "{key}: {:?}",
            config.warnings
        );
    }
}

/// A misspelt key loads as if it were absent, as it always has, and is said
/// with the key it probably meant, at any depth and in every kind of table.
#[test]
fn a_key_no_section_reads_is_said_with_the_nearest_one() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let base = minimal_config(root.path());
    let mut text = base.clone();
    text.push_str(
        "\n[maintenance]\nstate_record = true\n\
         [maintenence]\nenabled = false\n\
         [deploy]\nfoo = 1\n\
         [github]\nreviewers = true\n[github.events]\nport = 9000\nprot = 1\n\
         [environments.staging]\ndeployed = ['true']\nevery_second = 60\n\
         [mcp_servers.tracker]\nurl = 'https://example.com/mcp'\nurll = 'x'\n\
         [harness.claude_env]\nANY_NAME = '1'\n\
         [[actions]]\nid = 'deploy'\nname = 'Deploy'\nshell = 'true'\nnmae = 'x'\nzzz = 1\n",
    );
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();
    let plain = Config::from_raw(toml_value(&base), &options(root.path(), &home, &[])).unwrap();
    assert!(config.maintenance.state_records);
    assert!(plain.warnings.is_empty(), "{:?}", plain.warnings);
    assert_eq!(
        config.warnings,
        [
            "[deploy] is not a section and has no effect",
            "[maintenence] is not a section; did you mean [maintenance]?",
            "[environments.staging] every_second is not a setting; did you mean every_seconds?",
            "[github] events.prot is not a setting; did you mean events.port?",
            "[maintenance] state_record is not a setting; did you mean state_records?",
            "actions[0] (\"deploy\"): nmae is not a setting; did you mean name?",
            "actions[0] (\"deploy\"): zzz is not a setting and has no effect",
            "[mcp_servers.tracker] urll is not a setting; did you mean url?",
        ]
    );
}

#[test]
fn optional_sections_keep_their_typed_values_and_defaults() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let text = format!(
        "[paths]\nmain_clone = {:?}\nworktree_root = {:?}\n\n[branch]\nprefix='m'\n\n[backend]\nkind = 'rift'\n\n[issue_tracker]\nprefix = 'acme'\nurl_template = 'https://tracker.example/{{id}}'\n\n[dev_server]\ncommand = 'pnpm dev'\nmax_concurrent = 3\nstop_command = 'stop'\nreset_command = 'reset'\nhealth_command = 'check'\n\n[naming]\nharness = 'codex'\nreasoning_effort = 'xhigh'\nmodels = {{ codex = 'gpt' }}\n\n[github]\nreviewers = true\nignored_checks = ['bot']\n[github.events]\nsecret_file = '~/secret'\n\n[editor]\ncommand = 'code {{{{path}}}}'\n[tmux]\nsocket = 'override'\nterminal_config = ''\n[skills]\nstartup_check = false\n[manager]\norganize_new = true\n[update]\nstartup_check = false\n[web]\nenabled = true\nallow = ['192.0.2.7']\n",
        root.path().join("main").display().to_string(),
        root.path().join("worktrees").display().to_string()
    );
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();

    assert!(
        config
            .warnings
            .iter()
            .any(|warning| warning.starts_with("[backend] is ignored")),
        "{:?}",
        config.warnings
    );
    assert_eq!(
        config
            .issue_tracker
            .as_ref()
            .unwrap()
            .url_template
            .as_deref(),
        Some("https://tracker.example/{id}")
    );
    assert_eq!(
        config.issue_tracker.as_ref().unwrap().prefix.as_deref(),
        Some("acme")
    );
    assert_eq!(config.dev_server.as_ref().unwrap().port_base, 8100);
    assert_eq!(
        config.dev_server.as_ref().unwrap().url,
        "http://localhost:{{port}}/"
    );
    assert_eq!(
        config
            .github
            .events
            .as_ref()
            .unwrap()
            .secret_file
            .as_deref(),
        Some(home.join("secret").to_string_lossy().as_ref())
    );
    assert_eq!(config.editor.command.as_deref(), Some("code {{path}}"));
    assert!(config.github.reviewers);
    assert_eq!(config.tmux.socket, "override");
    assert_eq!(config.tmux.terminal_config.as_deref(), Some(""));
    assert!(!config.skills.startup_check);
    assert!(config.manager.organize_new);
    assert!(!config.update.startup_check);
    assert!(config.web.enabled);
    assert_eq!(config.web.port, 8790);
    assert_eq!(
        config.web.allow,
        ["192.0.2.7".parse::<std::net::IpAddr>().unwrap()]
    );
    assert!(!wt_config::WebConfig::default().enabled);
}

#[test]
fn explicit_repository_config_environment_overrides_cwd_discovery() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let first = root.path().join("first");
    let second = root.path().join("second");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    fs::write(home.join("config.toml"), "[branch]\nprefix='user'\n").unwrap();
    fs::write(
        first.join(".wt.toml"),
        format!(
            "[paths]\nmain_clone={:?}\nworktree_root={:?}\n[branch]\nprefix='first'\n",
            first.display().to_string(),
            root.path().join("wt1").display().to_string()
        ),
    )
    .unwrap();
    fs::write(
        second.join(".wt.toml"),
        format!(
            "[paths]\nmain_clone={:?}\nworktree_root={:?}\n[branch]\nprefix='second'\n",
            second.display().to_string(),
            root.path().join("wt2").display().to_string()
        ),
    )
    .unwrap();
    let opts = options(
        &first,
        &home,
        &[
            ("WT_CONFIG", home.join("config.toml").to_str().unwrap()),
            ("WT_REPO_CONFIG", second.join(".wt.toml").to_str().unwrap()),
        ],
    );
    let config = Config::load(&opts).unwrap();

    assert_eq!(config.repository_config, Some(second.join(".wt.toml")));
    assert_eq!(config.branch.prefix, "second");
}

#[test]
fn startup_checks_default_on_when_their_sections_are_absent() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let opts = options(root.path(), &home, &[]);
    let config = Config::from_raw(toml_value(&minimal_config(root.path())), &opts).unwrap();
    assert!(config.skills.startup_check);
    assert!(config.update.startup_check);
    let text = format!("{}\n[skills]\n[update]\n", minimal_config(root.path()));
    let config = Config::from_raw(toml_value(&text), &opts).unwrap();
    assert!(config.skills.startup_check);
    assert!(config.update.startup_check);
    assert!(config.skills.auto_update);
    let text = format!(
        "{}\n[skills]\nauto_update = false\n",
        minimal_config(root.path())
    );
    let config = Config::from_raw(toml_value(&text), &opts).unwrap();
    assert!(!config.skills.auto_update);
    assert!(config.skills.startup_check);
}

#[test]
fn an_overflowing_dev_server_port_range_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let text = format!(
        "{}\n[dev_server]\ncommand = 'serve'\nport_base = 8100\nport_range = 4294967295\n",
        minimal_config(root.path())
    );
    let error = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
        .unwrap_err()
        .to_string();
    assert!(error.contains("dev_server.port_range"), "{error}");
}

#[test]
fn from_raw_selects_the_same_repository_identity_as_load_in_a_worktree_copy() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let main = root.path().join("main");
    let wt_root = root.path().join("worktrees");
    let worktree = wt_root.join("feature");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&main).unwrap();
    fs::create_dir_all(&worktree).unwrap();
    let text = format!(
        "[paths]\nmain_clone = {:?}\nworktree_root = {:?}\n[branch]\nprefix = 'repo'\n",
        main.display().to_string(),
        wt_root.display().to_string()
    );
    fs::write(main.join(".wt.toml"), &text).unwrap();
    // A copy carried into the worktree (committed or copied by setup).
    fs::write(worktree.join(".wt.toml"), &text).unwrap();
    let opts = options(&worktree, &home, &[]);
    let loaded = Config::load(&opts).unwrap();
    let raw = Config::from_raw(toml_value(&text), &opts).unwrap();

    assert_eq!(
        loaded.repository_config,
        Some(fs::canonicalize(&main).unwrap().join(".wt.toml"))
    );
    assert_eq!(raw.repository_config, loaded.repository_config);
    assert_eq!(raw.repo_id, loaded.repo_id);
    assert_eq!(raw.paths.state_db, loaded.paths.state_db);
    assert_eq!(raw.tmux.socket, loaded.tmux.socket);
}

#[test]
fn a_follow_table_reads_its_link_shape_and_refuses_one_that_cannot_match() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let rule = |on: &str, extra: &str| {
        let mut text = minimal_config(root.path());
        text.push_str("\n[mcp_servers.chat]\nurl='https://example.com/mcp'\n");
        text.push_str(&format!(
            "[[automations]]\nid='threads'\non='{on}'\nrun='builtin:notify'\n{extra}\n"
        ));
        Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
    };
    let mcp = "server='chat'\nevent='chat.activity'\narguments = { kinds = ['thread_reply'], channel_ids = ['c0'] }\n";
    let config = rule(
        "mcp.event",
        &format!("{mcp}[automations.follow]\nlink = 'https://app.example.com/chats'\nkeys = {{ thread = ['thread', 'message'], channel = 'channel' }}\narguments = {{ channel_ids = ['{{{{channel}}}}'], conversation_ids = '{{{{conversation}}}}' }}\nwhere = {{ parentMessageId = '{{{{thread}}}}' }}\nnote = ' Read it all. '\nlabel = 'chatName'"),
    )
    .unwrap();
    let follow = config.automations[0].follow.as_ref().unwrap();
    assert_eq!(follow.link, "https://app.example.com/chats");
    assert_eq!(follow.keys["thread"], ["thread", "message"]);
    assert_eq!(follow.keys["channel"], ["channel"]);
    assert_eq!(follow.arguments["conversation_ids"], ["{{conversation}}"]);
    assert_eq!(follow.require["parentMessageId"], "{{thread}}");
    assert_eq!(follow.quiet_days, 3.0);
    assert_eq!(follow.note.as_deref(), Some("Read it all."));
    assert_eq!(follow.label.as_deref(), Some("chatName"));
    let made = wt_core::follow::Follow::from_link(
        follow.shape(),
        "https://app.example.com/chats?channel=c1&message=m1",
        "one",
        0,
    )
    .unwrap();
    assert_eq!(made.require["parentMessageId"], "m1");

    let link = "link = 'https://app.example.com/chats'\n";
    let wanted = "where = { parentMessageId = '{{thread}}' }\n";
    for (on, extra, want) in [
        (
            "pr.conflict",
            format!("[automations.follow]\n{link}{wanted}"),
            "follow only applies to on = \"mcp.event\"",
        ),
        (
            "mcp.event",
            format!("{mcp}[automations.follow]\nlink = 'app.example.com'\n{wanted}"),
            "follow.link must be the http(s) address",
        ),
        (
            "mcp.event",
            format!("{mcp}[automations.follow]\n{link}"),
            "follow.where is required",
        ),
        (
            "mcp.event",
            format!("{mcp}[automations.follow]\n{link}where = {{ kind = 'thread_reply' }}"),
            "follow.where.kind must name a part of the link",
        ),
        (
            "mcp.event",
            format!("{mcp}[automations.follow]\n{link}{wanted}arguments = {{ kinds = 3 }}"),
            "follow.arguments.kinds must be a string or a list of strings",
        ),
        (
            "mcp.event",
            format!(
                "server='chat'\nevent='chat.activity'\narguments = {{ mentions = true }}\n[automations.follow]\n{link}{wanted}arguments = {{ mentions = 'x' }}"
            ),
            "the rule's arguments.mentions is not one",
        ),
        (
            "mcp.event",
            format!("{mcp}[automations.follow]\n{link}{wanted}quiet_days = 0"),
            "follow.quiet_days must be more than 0",
        ),
        (
            "mcp.event",
            format!("{mcp}[automations.follow]\n{link}{wanted}linc = 'x'"),
            "unknown field `linc`",
        ),
    ] {
        let error = rule(on, &extra).unwrap_err().to_string();
        assert!(error.contains(want), "{extra}: {error}");
    }
}

#[test]
fn mcp_event_filters_read_scalars_and_lists_and_refuse_anything_else() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let head = "\n[mcp_servers.chat]\nurl='https://example.com/mcp'\n";
    let rule = |id: &str, on: &str, extra: &str| {
        format!("[[automations]]\nid='{id}'\non='{on}'\nrun='builtin:notify'\n{extra}\n")
    };
    let mcp = "server='chat'\nevent='chat.activity'\n";
    let mut text = minimal_config(root.path());
    text.push_str(head);
    text.push_str(&rule(
        "replies",
        "mcp.event",
        &format!("{mcp}where = {{ kind = ['message', 'thread_reply'], 'thread.open' = true }}\nexclude = {{ senderId = 'u_bot', depth = 3 }}"),
    ));
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();
    let filter = &config.automations[0].filter;
    assert_eq!(
        filter.require["kind"],
        [
            serde_json::json!("message"),
            serde_json::json!("thread_reply")
        ]
    );
    assert_eq!(filter.require["thread.open"], [serde_json::json!(true)]);
    assert_eq!(filter.exclude["senderId"], [serde_json::json!("u_bot")]);
    assert_eq!(filter.exclude["depth"], [serde_json::json!(3)]);

    for (on, extra, want) in [
        (
            "pr.conflict",
            "exclude = { senderId = 'u_bot' }",
            "automations[0] (\"r\"): where and exclude only apply to on = \"mcp.event\"",
        ),
        (
            "mcp.event",
            "exclude = 'u_bot'",
            "automations[0] (\"r\").exclude must be a table",
        ),
        (
            "mcp.event",
            "where = { thread = { id = 'x' } }",
            "automations[0] (\"r\").where.thread must be a string, integer or boolean",
        ),
        (
            "mcp.event",
            "exclude = { score = 1.5 }",
            "automations[0] (\"r\").exclude.score must be a string, integer or boolean",
        ),
        (
            "mcp.event",
            "where = { kind = [] }",
            "automations[0] (\"r\").where.kind is an empty list",
        ),
    ] {
        let mut text = minimal_config(root.path());
        text.push_str(head);
        let extra = if on == "mcp.event" {
            format!("{mcp}{extra}")
        } else {
            extra.to_owned()
        };
        text.push_str(&rule("r", on, &extra));
        let error = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
            .unwrap_err()
            .to_string();
        assert!(error.contains(want), "{extra}: {error}");
    }
}

#[test]
fn mcp_event_rules_name_a_server_an_event_and_a_prompt_action() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let mut text = minimal_config(root.path());
    text.push_str(
        "\n[mcp_servers.boo]\nurl='https://acme.example.com/mcp'\ntoken_command=['security','find-generic-password','-w']\n\
         [[actions]]\nid='answer'\nname='Answer'\nprompt='Answer the comment'\ntarget='session'\n\
         [[automations]]\nid='comments'\non='mcp.event'\nrun='answer'\nserver='boo'\nevent='comment.created'\n\
         [automations.arguments]\nartifact='a9ib'\n",
    );
    let config = Config::from_raw(toml_value(&text), &options(root.path(), &home, &[])).unwrap();
    let rule = &config.automations[0];
    assert_eq!(rule.on, wt_config::AutomationTrigger::McpEvent);
    assert_eq!(rule.event.as_deref(), Some("comment.created"));
    assert_eq!(rule.arguments["artifact"], serde_json::json!("a9ib"));
    assert_eq!(rule.settle_seconds, 0.0);
    assert_eq!(
        config.mcp_servers["boo"].url,
        "https://acme.example.com/mcp"
    );
    assert_eq!(
        config.mcp_servers["boo"].delivery,
        wt_config::McpDelivery::Poll,
        "existing servers keep polling until delivery is set"
    );
    let mut streamed = minimal_config(root.path());
    streamed.push_str(
        "
[mcp_servers.chat]
url='https://example.com/mcp'
delivery='auto'
",
    );
    let config =
        Config::from_raw(toml_value(&streamed), &options(root.path(), &home, &[])).unwrap();
    assert_eq!(
        config.mcp_servers["chat"].delivery,
        wt_config::McpDelivery::Auto
    );
    assert_eq!(
        config.mcp_servers["chat"].max_streams, 1,
        "a server holds one stream until max_streams is raised"
    );
    let mut many = minimal_config(root.path());
    many.push_str(
        "\n[mcp_servers.chat]\nurl='https://example.com/mcp'\ndelivery='auto'\nmax_streams=10\n",
    );
    let config = Config::from_raw(toml_value(&many), &options(root.path(), &home, &[])).unwrap();
    assert_eq!(config.mcp_servers["chat"].max_streams, 10);

    let mut bad = minimal_config(root.path());
    bad.push_str(
        "\n[mcp_servers.plain]\nurl='https://example.com/mcp'\n[mcp_servers.insecure]\nurl='http://example.com/mcp'\n\
         [[actions]]\nid='sh'\nname='Shell'\nshell='echo {{event}}'\n\
         [[automations]]\nid='a'\non='mcp.event'\nrun='sh'\nserver='plain'\nevent='x'\n\
         [[automations]]\nid='b'\non='mcp.event'\nrun='builtin:notify'\nserver='missing'\nevent='x'\n\
         [[automations]]\nid='c'\non='pr.conflict'\nrun='builtin:notify'\nevent='x'\n\
         [mcp_servers.sneaky]\nurl='http://localhost:80@evil.example/mcp'\n\
         [mcp_servers.pushy]\nurl='https://example.com/mcp'\ndelivery='webhook'\n\
         [mcp_servers.greedy]\nurl='https://example.com/mcp'\nmax_streams=0\n\
         [[actions]]\nid='auto'\nname='Auto'\nprompt='Go'\n\
         [[automations]]\nid='d'\non='mcp.event'\nrun='auto'\nserver='plain'\nevent='x'\n",
    );
    let error = Config::from_raw(toml_value(&bad), &options(root.path(), &home, &[]))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("mcp_servers.insecure.url must be an https:// URL"),
        "{error}"
    );
    assert!(
        error.contains("never a shell, headless or slot action"),
        "{error}"
    );
    assert!(
        error.contains("automations[1].server \"missing\" is not a [mcp_servers] entry"),
        "{error}"
    );
    assert!(
        error.contains("only apply to on = \"mcp.event\""),
        "{error}"
    );
    assert!(
        error.contains("mcp_servers.sneaky.url must name a host and no credentials"),
        "{error}"
    );
    assert!(error.contains("automations[3]"), "{error}");
    assert!(
        error.contains("mcp_servers.pushy: unknown variant"),
        "{error}"
    );
    assert!(
        error.contains("mcp_servers.greedy.max_streams must be from 1 to 50"),
        "{error}"
    );
}

#[test]
fn checks_are_argv_and_the_watch_trigger_is_reserved() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let load = |extra: &str| {
        let mut text = minimal_config(root.path());
        text.push_str(extra);
        Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
    };
    let config = load("").unwrap();
    assert!(config.checks.is_empty());

    let config = load(
        "\n[[checks]]\nid = 'secret'\ndescription = 'a secret is set'\nrun = ['vault', 'has', '{{arg}}']\n\
         [[checks]]\nid = 'flag.on'\nrun = ['flag']\nevery_seconds = 30\ntimeout_seconds = 5\n",
    )
    .unwrap();
    assert_eq!(config.checks[0].id, "secret");
    assert_eq!(config.checks[0].description, "a secret is set");
    assert_eq!(config.checks[0].run, ["vault", "has", "{{arg}}"]);
    assert_eq!(
        (
            config.checks[0].every_seconds,
            config.checks[0].timeout_seconds
        ),
        (300, 30)
    );
    assert_eq!(
        (
            config.checks[1].every_seconds,
            config.checks[1].timeout_seconds
        ),
        (30, 5)
    );

    for (extra, expected) in [
        (
            "\n[checks]\nid = 'x'\n",
            "checks must be an array of [[checks]] tables",
        ),
        ("\n[[checks]]\nrun = ['x']\n", "checks[0].id is required"),
        (
            "\n[[checks]]\nid = 'a=b'\nrun = ['x']\n",
            "checks[0].id is required and may hold only",
        ),
        (
            "\n[[checks]]\nid = 'a'\nrun = ['x']\n[[checks]]\nid = 'a'\nrun = ['y']\n",
            "checks[1].id \"a\" is duplicated",
        ),
        (
            "\n[[checks]]\nid = 'a'\nrun = []\n",
            "checks[0].run must be an array of nonempty strings",
        ),
        (
            "\n[[checks]]\nid = 'a'\nrun = 'vault has x'\n",
            "checks[0]: ",
        ),
        // The watch's argument may fill an argument, never pick the program.
        (
            "\n[[checks]]\nid = 'a'\nrun = ['{{arg}}', 'x']\n",
            "checks[0].run[0] is the program to run and cannot be a template",
        ),
        (
            "\n[[checks]]\nid = 'a'\nrun = ['bin/{{slug}}']\n",
            "checks[0].run[0] is the program to run and cannot be a template",
        ),
        (
            "\n[[checks]]\nid = 'a'\nrun = ['x']\nevery_seconds = 29\n",
            "checks[0].every_seconds must be at least 30",
        ),
        (
            "\n[[checks]]\nid = 'a'\nrun = ['x']\ntimeout_seconds = 0\n",
            "checks[0].timeout_seconds must be a positive integer",
        ),
        (
            "\n[[automations]]\nid = 'w'\non = 'watch.met'\nrun = 'builtin:notify'\n",
            "automations[0].on \"watch.met\" is wt's own trigger for watches",
        ),
        (
            "\n[[automations]]\nid = 'w'\non = 'status.ready'\nrun = 'builtin:watch'\n",
            "automations[0].run \"builtin:watch\" is neither",
        ),
        (
            "\n[[automations]]\nid = 'w'\non = 'status.ready'\nrun = 'builtin:check'\n",
            "automations[0].run \"builtin:check\" is neither",
        ),
        // Fire keys and history under these ids belong to wt's own rules.
        (
            "\n[[automations]]\nid = 'wt.watch'\non = 'status.ready'\nrun = 'builtin:notify'\n",
            "automations[0].id \"wt.watch\" is reserved for a rule wt runs itself",
        ),
        (
            "\n[[automations]]\nid = 'wt.check'\non = 'status.verification_due'\nrun = 'builtin:notify'\n",
            "automations[0].id \"wt.check\" is reserved for a rule wt runs itself",
        ),
        (
            "\n[[automations]]\nid = 'wt.organize'\non = 'wt.created'\nrun = 'builtin:notify'\n",
            "automations[0].id \"wt.organize\" is reserved for a rule wt runs itself",
        ),
        (
            "\n[[automations]]\nid = 'w'\non = 'wt.created'\nrun = 'builtin:organize'\n",
            "automations[0].run \"builtin:organize\" is neither",
        ),
    ] {
        let error = load(extra).unwrap_err().to_string();
        assert!(error.contains(expected), "{extra}: {error}");
    }
}

#[test]
fn history_lists_the_skills_it_records_by_name() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let load = |extra: &str| {
        let mut text = minimal_config(root.path());
        text.push_str(extra);
        Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
    };
    let config = load("").unwrap();
    assert!(config.history.skills.is_empty());
    assert!(!config.history.records_skill("check"));

    let config = load("\n[history]\nskills = ['/fable-review', 'check', 'tools:lint']\n").unwrap();
    assert_eq!(
        config.history.skills,
        ["fable-review", "check", "tools:lint"]
    );
    for (name, recorded) in [
        ("fable-review", true),
        ("/check", true),
        ("Check", false),
        ("checks", false),
        // A plugin's skill is listed whole or by its own name.
        ("other:check", true),
        ("tools:lint", true),
        ("lint", false),
        ("check:other", false),
    ] {
        assert_eq!(config.history.records_skill(name), recorded, "{name}");
    }
    let every = load("\n[history]\nskills = ['*']\n").unwrap();
    assert!(every.history.records_skill("anything:at-all"));

    let stamping = load("\n[history]\nstamps = ['/fable-review']\n").unwrap();
    assert_eq!(stamping.history.stamps, ["fable-review"]);
    // A stamping skill is recorded without being listed in skills.
    assert!(stamping.history.records_skill("fable-review"));
    assert_eq!(
        stamping.history.stamp_for("tools:fable-review"),
        Some("fable-review")
    );
    assert_eq!(stamping.history.stamp_for("check"), None);
    assert!(!stamping.history.is_empty());

    for (extra, expected) in [
        (
            "\n[history]\nstamps = ['*']\n",
            "history.stamps must be an array of skill or slash-command names",
        ),
        ("\n[history]\nskills = 'check'\n", "history: "),
        (
            "\n[history]\nskills = ['check', '']\n",
            "history.skills must be an array of skill or slash-command names",
        ),
        (
            "\n[history]\nskills = ['/']\n",
            "history.skills must be an array of skill or slash-command names",
        ),
        (
            "\n[history]\nskills = ['fable review']\n",
            "history.skills must be an array of skill or slash-command names",
        ),
    ] {
        let error = load(extra).unwrap_err().to_string();
        assert!(error.contains(expected), "{extra}: {error}");
    }
}

#[test]
fn environments_name_a_deploy_probe_per_stage_and_reject_anything_else() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let load = |extra: &str| {
        let mut text = minimal_config(root.path());
        text.push_str(extra);
        Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
    };
    let config = load("").unwrap();
    assert!(config.environments.is_empty());

    let config = load(
        "\n[environments.staging]\ndeployed = ['deploy-tool', 'sha', 'staging']\n\
         [environments.production]\ndeployed = ['deploy-tool', 'sha']\nevery_seconds = 15\ntimeout_seconds = 5\n",
    )
    .unwrap();
    let staging = config
        .environments
        .get(wt_core::VerifyStage::Staging)
        .unwrap();
    assert_eq!(staging.deployed, ["deploy-tool", "sha", "staging"]);
    assert_eq!((staging.every_seconds, staging.timeout_seconds), (60, 20));
    let production = config.environments.production.as_ref().unwrap();
    assert_eq!(
        (production.every_seconds, production.timeout_seconds),
        (15, 5)
    );
    assert_eq!(config.environments.probed().count(), 2);

    for (extra, expected) in [
        (
            "\n[environments.canary]\ndeployed = ['x']\n",
            "environments.canary: unknown stage (expected one of staging, production)",
        ),
        (
            "\n[environments.staging]\ndeployed = []\n",
            "environments.staging.deployed must be an array of nonempty strings",
        ),
        (
            "\n[environments.staging]\nevery_seconds = 30\n",
            "environments.staging.deployed must be an array of nonempty strings",
        ),
        (
            "\n[environments.production]\ndeployed = ['x', ' ']\n",
            "environments.production.deployed must be an array of nonempty strings",
        ),
        (
            "\n[environments.staging]\ndeployed = ['{{main_clone}}/probe']\n",
            "environments.staging.deployed[0] is the program to run and cannot be a template",
        ),
        (
            "\n[environments.staging]\ndeployed = ['x']\nevery_seconds = 14\n",
            "environments.staging.every_seconds must be at least 15",
        ),
        (
            "\n[environments.staging]\ndeployed = ['x']\ntimeout_seconds = 0\n",
            "environments.staging.timeout_seconds must be a positive integer",
        ),
        (
            "\n[environments.staging]\ndeployed = 'x --sha'\n",
            "environments.staging: ",
        ),
        (
            "\n[environments]\nstaging = 'x'\n",
            "environments.staging must be a table",
        ),
    ] {
        let error = load(extra).unwrap_err().to_string();
        assert!(error.contains(expected), "{extra}: {error}");
    }
}

#[test]
fn stage_deployed_rules_need_a_probed_stage_and_probes_shorten_the_verification_settle() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let load = |branch: &str, extra: &str| {
        let mut text = minimal_config(root.path());
        text.push_str(branch);
        text.push_str(extra);
        Config::from_raw(toml_value(&text), &options(root.path(), &home, &[]))
    };
    let due =
        "\n[[automations]]\nid='verify'\non='status.verification_due'\nrun='builtin:notify'\n";
    let staging = "\n[environments.staging]\ndeployed = ['x']\n";
    let production = "\n[environments.production]\ndeployed = ['x']\n";
    let promoted = "production='release'\nkeep_fresh=['release']\n";
    let settle =
        |branch: &str, extra: String| load(branch, &extra).unwrap().automations[0].settle_seconds;
    // No probe, or a stage that can come due without one: the old delay.
    assert_eq!(settle("", due.to_owned()), 600.0);
    assert_eq!(settle("", format!("{production}{due}")), 600.0);
    assert_eq!(settle(promoted, format!("{staging}{due}")), 600.0);
    // One probe is not both, with or without a production branch.
    assert_eq!(settle("", format!("{staging}{due}")), 600.0);
    assert_eq!(settle("", format!("{staging}{production}{due}")), 30.0);
    assert_eq!(
        settle(promoted, format!("{staging}{production}{due}")),
        30.0
    );
    assert_eq!(settle("", format!("{staging}{due}settle_seconds=5\n")), 5.0);

    let deployed = "\n[[automations]]\nid='released'\non='stage.deployed'\nrun='builtin:notify'\n";
    let rule = load("", &format!("{staging}{deployed}stage=' staging '\n"))
        .unwrap()
        .automations
        .remove(0);
    assert_eq!(rule.on, wt_config::AutomationTrigger::StageDeployed);
    assert_eq!(rule.stage, Some(wt_core::VerifyStage::Staging));
    assert_eq!(rule.settle_seconds, 10.0);
    for (extra, expected) in [
        (
            deployed.to_owned(),
            "on = \"stage.deployed\" requires stage = \"staging\" or \"production\"",
        ),
        (
            format!("{staging}{deployed}stage='canary'\n"),
            "automations[0].stage must be \"staging\" or \"production\" (got \"canary\")",
        ),
        (
            format!("{staging}{deployed}stage='production'\n"),
            "automations[0].stage \"production\" has no [environments.production] deploy probe",
        ),
        (
            format!("{staging}{due}stage='staging'\n"),
            "automations[0].stage only applies to on = \"stage.deployed\" (got \"status.verification_due\")",
        ),
    ] {
        let error = load("", &extra).unwrap_err().to_string();
        assert!(error.contains(expected), "{extra}: {error}");
    }
}

/// Two repositories in one user configuration: one (primary) and two.
fn listed_repos(root: &Path) -> (std::path::PathBuf, String) {
    let home = root.join("home");
    for dir in ["one", "one-wt", "two", "two-wt", "elsewhere"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::create_dir_all(home.join(".config/wt")).unwrap();
    let path = |name: &str| root.join(name).display().to_string();
    let text = format!(
        "[branch]\nprefix = 'me'\nbase = 'trunk'\n[[actions]]\nid = 'shared'\nname = 'Shared'\nshell = 'true'\n\n\
         [repos.one]\nprimary = true\n[repos.one.paths]\nmain_clone = {:?}\nworktree_root = {:?}\n\
         [repos.one.branch]\nbase = 'staging'\n[[repos.one.actions]]\nid = 'only-one'\nname = 'Only one'\nshell = 'true'\n\n\
         [repos.two.paths]\nmain_clone = {:?}\nworktree_root = {:?}\n",
        path("one"),
        path("one-wt"),
        path("two"),
        path("two-wt"),
    );
    fs::write(home.join(".config/wt/config.toml"), &text).unwrap();
    (home, text)
}

#[test]
fn listed_repositories_are_chosen_by_name_then_directory_then_primary() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, _) = listed_repos(&root);
    let load = |cwd: &str, env: &[(&str, &str)]| {
        Config::load(&options(&root.join(cwd), &home, env))
            .unwrap()
            .repo_name
            .unwrap()
    };
    assert_eq!(load("elsewhere", &[]), "one", "the primary");
    assert_eq!(load("two", &[]), "two", "its main clone");
    fs::create_dir_all(root.join("two-wt/feature/src")).unwrap();
    assert_eq!(load("two-wt/feature/src", &[]), "two", "its worktree root");
    assert_eq!(load("two", &[("WT_REPO", "one")]), "one", "named");
    assert_eq!(load("elsewhere", &[("WT_REPO", "two")]), "two");
    // A linked worktree kept outside the worktree root.
    let gitdir = root.join("two/.git/worktrees/away");
    fs::create_dir_all(&gitdir).unwrap();
    fs::create_dir_all(root.join("elsewhere/away/src")).unwrap();
    fs::write(
        root.join("elsewhere/away/.git"),
        format!("gitdir: {}\n", gitdir.display()),
    )
    .unwrap();
    fs::write(gitdir.join("commondir"), "../..\n").unwrap();
    assert_eq!(load("elsewhere/away/src", &[]), "two", "a linked worktree");
    // A stale repository-file selector from before [repos] selects nothing.
    assert_eq!(load("two", &[("WT_REPO_CONFIG", "/gone/.wt.toml")]), "two");
}

#[test]
fn a_listed_repository_merges_its_table_over_the_shared_settings() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, _) = listed_repos(&root);
    // A repository file is not read once [repos] lists the repositories.
    fs::write(root.join("one/.wt.toml"), "[branch]\nprefix = 'file'\n").unwrap();
    let one = Config::load(&options(&root.join("one"), &home, &[])).unwrap();
    let two = Config::load(&options(&root.join("two"), &home, &[])).unwrap();

    assert_eq!(one.branch.prefix, "me");
    assert_eq!(
        (one.branch.base.as_str(), two.branch.base.as_str()),
        ("staging", "trunk")
    );
    let named = |config: &Config| {
        config
            .actions
            .iter()
            .map(|action| action.name.clone())
            .filter(|name| name == "Shared" || name == "Only one")
            .collect::<Vec<_>>()
    };
    assert_eq!(
        named(&one),
        ["Only one"],
        "a repository's list replaces the shared one"
    );
    assert_eq!(named(&two), ["Shared"]);
    assert_eq!(one.repository_config, None);
    assert!(one.is_primary() && !two.is_primary());
    assert_eq!(one.primary_repo().unwrap().name, "one");
    assert_eq!(
        one.other_repos()
            .map(|repo| repo.name.as_str())
            .collect::<Vec<_>>(),
        ["two"]
    );
    assert_eq!(one.repos, two.repos);
    assert_eq!(two.paths.main_clone, root.join("two"));
    assert_eq!(two.repo_path, root.join("two"));
    // Each has its own cache directory and tmux server, and they share the
    // state database, which is partitioned by repository id.
    assert_ne!(one.repo_id, two.repo_id);
    for config in [&one, &two] {
        assert!(config.own_namespace());
        assert_eq!(config.tmux.socket, format!("wt-{}", config.repo_id));
        assert_eq!(
            config.paths.cache_root,
            home.join(".cache/wt").join(&config.repo_id)
        );
        assert_eq!(
            config.paths.state_db,
            home.join(".local/state/wt/wt.sqlite")
        );
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    }
    assert_eq!(
        two.selectors(),
        [
            ("WT_REPO_CONFIG", String::new()),
            ("WT_REPO", "two".to_owned())
        ]
    );
    // The same repository loads the same configuration however it was chosen.
    assert_eq!(
        two,
        Config::load(&options(
            &root.join("elsewhere"),
            &home,
            &[("WT_REPO", "two")]
        ))
        .unwrap()
    );
}

#[test]
fn a_repository_identity_is_the_one_its_repository_file_gave_it() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, _) = listed_repos(&root);
    let listed = Config::load(&options(&root.join("one"), &home, &[])).unwrap();
    // The same clone, set up the earlier way: a repository file in it.
    fs::write(
        home.join(".config/wt/config.toml"),
        "[branch]\nprefix = 'me'\n",
    )
    .unwrap();
    fs::write(
        root.join("one/.wt.toml"),
        format!(
            "[paths]\nmain_clone = {:?}\nworktree_root = {:?}\n",
            root.join("one").display().to_string(),
            root.join("one-wt").display().to_string()
        ),
    )
    .unwrap();
    let filed = Config::load(&options(&root.join("one"), &home, &[])).unwrap();
    assert_eq!(listed.repo_id, filed.repo_id);
    assert_eq!(listed.repo_path, filed.repo_path);
    assert_eq!(listed.paths, filed.paths);
    assert_eq!(listed.tmux.socket, filed.tmux.socket);
}

#[test]
fn listed_repositories_never_share_where_they_keep_their_files() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, text) = listed_repos(&root);
    let plain = Config::load(&options(&root.join("two"), &home, &[])).unwrap();
    // What a build from before [repos] reads at the top level, kept for it.
    let shared = format!(
        "[paths]\nmain_clone = {:?}\nworktree_root = {:?}\ncache_db = {:?}\n[tmux]\nsocket = 'wt'\n{text}",
        root.join("one").display().to_string(),
        root.join("one-wt").display().to_string(),
        root.join("shared/cache.sqlite").display().to_string(),
    );
    fs::write(home.join(".config/wt/config.toml"), shared).unwrap();
    let env = [("WT_REPO_CONFIG", "/gone/.wt.toml")];
    let two = Config::load(&options(&root.join("two"), &home, &env)).unwrap();
    assert_eq!(two.paths, plain.paths);
    assert_eq!(two.tmux.socket, plain.tmux.socket);
    assert_eq!(two.repository_config, None);
    let one = Config::load(&options(&root.join("one"), &home, &[])).unwrap();
    assert_ne!(one.paths.cache_root, two.paths.cache_root);
    assert_ne!(one.tmux.socket, two.tmux.socket);
}

#[test]
fn a_repository_that_names_what_it_inherits_takes_nothing_else_shared() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, text) = listed_repos(&root);
    let write = |inherit: &str| {
        let text = text.replace(
            "[repos.two.paths]",
            &format!("[repos.two]\ninherit = {inherit}\n[repos.two.paths]"),
        );
        fs::write(home.join(".config/wt/config.toml"), text).unwrap();
    };
    let ids = |config: &Config| {
        config
            .actions
            .iter()
            .map(|action| action.id.clone())
            .collect::<Vec<_>>()
    };
    let everything = Config::load(&options(&root.join("two"), &home, &[])).unwrap();
    assert_eq!(ids(&everything), ["shared"]);
    write("['branch']");
    let two = Config::load(&options(&root.join("two"), &home, &[])).unwrap();
    assert_eq!(two.branch.prefix, "me");
    assert!(!ids(&two).contains(&"shared".to_owned()), "{:?}", ids(&two));
    // The others are as they were.
    let one = Config::load(&options(&root.join("one"), &home, &[])).unwrap();
    assert_eq!(ids(&one), ["only-one"]);
    // Nothing shared at all.
    write("[]");
    let alone = Config::load(&options(&root.join("two"), &home, &[])).unwrap_err();
    assert!(
        format!("{alone:?}").contains("branch.prefix is required"),
        "{alone:?}"
    );
    // A table the shared settings do not have is a typo, not a wish.
    for (inherit, said) in [
        (
            "['branhc']",
            "inherit names \"branhc\", which the shared settings do not have",
        ),
        (
            "'branch'",
            "repos.two.inherit must be a list of shared tables",
        ),
    ] {
        write(inherit);
        let error = Config::load(&options(&root.join("one"), &home, &[])).unwrap_err();
        assert!(error.to_string().contains(said), "{error}");
    }
}

/// A session started before a repository was renamed still carries the old
/// name: inside a repository, the directory says which one it is.
#[test]
fn a_name_no_longer_listed_falls_back_to_the_directory() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, text) = listed_repos(&root);
    fs::write(home.join(".config/wt/config.toml"), text).unwrap();
    let config =
        Config::load(&options(&root.join("two"), &home, &[("WT_REPO", "before")])).unwrap();
    assert_eq!(config.repo_name.as_deref(), Some("two"));
}

#[test]
fn a_listing_that_cannot_name_one_repository_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, text) = listed_repos(&root);
    let refused = |text: &str, env: &[(&str, &str)]| {
        fs::write(home.join(".config/wt/config.toml"), text).unwrap();
        match Config::load(&options(&root.join("elsewhere"), &home, env)) {
            Err(ConfigError::Invalid { errors, .. }) => errors,
            other => panic!("expected a refusal, got {other:?}"),
        }
    };
    assert!(
        refused(&text, &[("WT_REPO", "three")]).contains("which [repos] does not list (one, two)")
    );
    assert!(
        refused(&text.replace("primary = true\n", ""), &[])
            .contains("set primary = true on the repository boards open on (one, two)")
    );
    assert!(
        refused(
            &text.replace(
                "[repos.two.paths]",
                "[repos.two]\nprimary = true\n[repos.two.paths]"
            ),
            &[]
        )
        .contains("only one repository can be primary")
    );
    // The shared [paths] never stands in for a repository's own.
    let shared = format!(
        "[paths]\nmain_clone = '/shared'\nworktree_root = '/shared-wt'\n{}\n[repos.three]\n",
        text
    );
    let errors = refused(&shared, &[]);
    assert!(
        errors.contains("repos.three: set paths.main_clone in [repos.three.paths]"),
        "{errors}"
    );
    assert!(
        errors.contains("repos.three: set paths.worktree_root"),
        "{errors}"
    );
    let twice = text.replace(
        &format!("{:?}", root.join("two").display().to_string()),
        &format!("{:?}", root.join("one").display().to_string()),
    );
    assert!(refused(&twice, &[]).contains("is already a path of another repository"));
    assert!(
        refused(&text.replace("repos.two", "repos.Two"), &[])
            .contains("repos.Two: a repository name")
    );
    assert!(refused("repos = 1\n", &[]).contains("repos must be a table"));
}

#[test]
fn one_listed_repository_is_the_primary_without_saying_so() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let raw = format!(
        "[branch]\nprefix = 'me'\n[repos.only.paths]\nmain_clone = {:?}\nworktree_root = {:?}\n",
        root.path().join("main").display().to_string(),
        root.path().join("wt").display().to_string()
    );
    let config = Config::from_raw(toml_value(&raw), &options(root.path(), &home, &[])).unwrap();
    assert_eq!(config.repo_name.as_deref(), Some("only"));
    assert!(config.is_primary());
    assert_eq!(config.other_repos().count(), 0);
}
