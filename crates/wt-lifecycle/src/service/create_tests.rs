use super::*;
use crate::service::test_support::*;
use std::time::Duration;

#[test]
fn every_trunk_spelling_records_the_same_base_branch() {
    use super::logical_base_branch;
    for base in [
        "main",
        "origin/main",
        "refs/heads/main",
        "refs/remotes/origin/main",
    ] {
        assert_eq!(logical_base_branch(base), "main", "{base}");
    }
    assert_eq!(logical_base_branch("team/parent"), "team/parent");
}

#[tokio::test]
async fn configured_copy_prunes_unrelated_trees_and_preserves_existing_files() {
    let (_scratch, mut service, _runner, main, root) = setup().await;
    service.config.copy_globs = vec![".env*".into(), "config/*.json".into()];
    for (relative, contents) in [
        (".env.local", "source"),
        ("config/deep/nested.json", "nested"),
        ("config/skip.txt", "skip"),
        ("node_modules/pkg/config.json", "unrelated"),
        ("config/.git/secret.json", "git metadata"),
    ] {
        let path = main.join(relative);
        fs::create_dir_all(path.parent().unwrap()).await.unwrap();
        fs::write(path, contents).await.unwrap();
    }
    fs::write(root.join(".env.local"), "destination")
        .await
        .unwrap();
    // An unreadable, provably unrelated subtree must not be visited at all.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            main.join("node_modules"),
            std::fs::Permissions::from_mode(0o0),
        )
        .await
        .unwrap();
        std::os::unix::fs::symlink(main.join("config"), main.join("config/link")).unwrap();
    }
    let result = service
        .copy_files(&main, &root, &CancellationToken::new())
        .await;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            main.join("node_modules"),
            std::fs::Permissions::from_mode(0o700),
        )
        .await
        .unwrap();
    }
    result.unwrap();
    assert_eq!(
        fs::read_to_string(root.join(".env.local")).await.unwrap(),
        "destination"
    );
    assert_eq!(
        fs::read_to_string(root.join("config/deep/nested.json"))
            .await
            .unwrap(),
        "nested"
    );
    for absent in [
        "node_modules",
        "config/skip.txt",
        "config/.git",
        "config/link",
    ] {
        assert!(!root.join(absent).exists(), "{absent}");
    }
}

#[tokio::test]
async fn create_and_remove_linked_worktree_preserves_fork_anchor() {
    let (_scratch, service, runner, main, root) = setup().await;
    let cleanup_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = cleanup_ran.clone();
    let service = service.with_before_remove(move |target, _cancellation| {
        let observed = observed.clone();
        async move {
            assert!(Path::new(&target.path).exists());
            observed.store(true, std::sync::atomic::Ordering::SeqCst);
            vec!["host resource cleaned".into()]
        }
    });
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/ENG-42-feature",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert_eq!(created.target.slug(), "ENG-42-feature");
    assert!(Path::new(&created.target.path).join(".git").exists());
    let number_of = |slug: &'static str| {
        let path = service.config.state.path.clone();
        let identity = service.config.state.identity.clone();
        move || {
            wt_store::stored_worktree_id(
                &Store::open_read_only(path, identity)
                    .unwrap()
                    .read_wt_state()
                    .unwrap(),
                slug,
            )
        }
    };
    // A creation numbers its worktree.
    let first = tokio::task::spawn_blocking(number_of("ENG-42-feature"))
        .await
        .unwrap()
        .unwrap();
    let slug_state = tokio::task::spawn_blocking({
        let path = service.config.state.path.clone();
        let identity = service.config.state.identity.clone();
        move || {
            Store::open_read_only(path, identity)
                .unwrap()
                .read_slug_state("ENG-42-feature")
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        slug_state
            .as_ref()
            .and_then(|v| v.get("baseSha"))
            .and_then(Value::as_str)
            .is_some()
    );

    service
        .mutate_store(&cancellation, |store| {
            store.set_slug_title(
                "ENG-42-feature",
                "Latest manual title",
                wt_store::TitleSource::User,
                None,
            )?;
            store.set_slug_issue_id("ENG-42-feature", Some("COZ-42"))?;
            store.set_slug_github_issue("ENG-42-feature", Some(42))?;
            store.set_slug_dev_port("ENG-42-feature", Some(8142))?;
            store.set_slug_work_status(
                "ENG-42-feature",
                Some(&wt_store::WorkStatusRecord {
                    state: "ready".into(),
                    at: "2026-10-09T00:00:00Z".into(),
                    note: Some("latest note".into()),
                    risk: Some("low".into()),
                    sha: None,
                    by: None,
                    blocked_on: None,
                    verify_after_merge: Some("verify prod".into()),
                    verify_in: None,
                    extra: serde_json::Map::new(),
                }),
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let snapshot = RemovedWorktree {
        slug: "ENG-42-feature".into(),
        branch: "michael/ENG-42-feature".into(),
        removed_at: String::new(),
        work: None,
        automations_paused: None,
        extra: serde_json::Map::from_iter([
            ("title".into(), serde_json::json!("stale title")),
            ("issueId".into(), serde_json::json!("OLD-1")),
            ("githubIssue".into(), serde_json::json!(1)),
            ("prNumber".into(), serde_json::json!(84)),
            (
                "prUrl".into(),
                serde_json::json!("https://example.invalid/pr/84"),
            ),
        ]),
    };

    let removed = service
        .remove(
            &created.target,
            RemoveOptions {
                force: true,
                delete_branch: true,
                removed_snapshot: Some(snapshot),
                ..RemoveOptions::default()
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert!(removed.removed && removed.deleted_branch);
    assert!(cleanup_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        removed
            .warnings
            .iter()
            .any(|warning| warning == "host resource cleaned")
    );
    assert!(!Path::new(&created.target.path).exists());
    assert!(!root.join("ENG-42-feature").exists());
    assert!(
        run(
            &runner,
            &main,
            &["branch", "--list", "michael/ENG-42-feature"]
        )
        .await
        .is_empty()
    );
    let history = service
        .mutate_store(&cancellation, |store| store.read_removed_worktrees())
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    // Removal takes the number back.
    assert_eq!(
        tokio::task::spawn_blocking(number_of("ENG-42-feature"))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        service
            .mutate_store(&cancellation, |store| store
                .read_slug_dev_port("ENG-42-feature"))
            .await
            .unwrap(),
        None,
        "removal releases the dev-port reservation"
    );
    assert_eq!(history[0].extra["title"], "Latest manual title");
    assert_eq!(history[0].extra["issueId"], "COZ-42");
    assert_eq!(history[0].extra["githubIssue"], 42);
    assert_eq!(history[0].extra["prNumber"], 84);
    assert_eq!(
        history[0].work.as_ref().unwrap().note.as_deref(),
        Some("latest note")
    );

    let restored = service
        .create_from_removed(
            "ENG-42-feature",
            "michael/ENG-42-feature",
            &history[0].removed_at,
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert!(Path::new(&restored.target.path).exists());
    // The same slug again is a new worktree: the old number is held.
    let second = tokio::task::spawn_blocking(number_of("ENG-42-feature"))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(second, first);
    assert!(
        service
            .mutate_store(&cancellation, |store| store.read_removed_worktrees())
            .await
            .unwrap()
            .is_empty()
    );
    service
        .remove(
            &restored.target,
            RemoveOptions {
                force: true,
                delete_branch: true,
                ..RemoveOptions::default()
            },
            &cancellation,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn existing_branch_does_not_inherit_another_branchs_slug_record() {
    let (_scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let options = || CreateOptions {
        base: Some("refs/heads/main".into()),
        fetch_origin: false,
        run_install: false,
    };
    let created = service
        .create("michael/shared", options(), &cancellation)
        .await
        .unwrap();
    service
        .remove(
            &created.target,
            RemoveOptions {
                force: true,
                delete_branch: true,
                ..RemoveOptions::default()
            },
            &cancellation,
        )
        .await
        .unwrap();
    // The adopted branch forks from a later trunk commit than the
    // removed one did: its anchor is its own merge base, not the record.
    fs::write(main.join("tracked.txt"), "trunk moved\n")
        .await
        .unwrap();
    run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
    let fork = rev(&runner, &main, "refs/heads/main").await;
    run(&runner, &main, &["checkout", "-q", "-b", "shared"]).await;
    fs::write(main.join("tracked.txt"), "shared work\n")
        .await
        .unwrap();
    run(&runner, &main, &["commit", "-am", "shared work"]).await;
    run(&runner, &main, &["checkout", "-q", "main"]).await;
    let other = service
        .create("shared", options(), &cancellation)
        .await
        .unwrap();
    assert_eq!(other.target.slug(), "shared");
    let state = service
        .read_slug_state("shared", &cancellation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state["baseBranch"], "main", "{state}");
    assert_eq!(state["baseSha"], fork.as_str(), "{state}");
}

#[test]
fn a_slug_that_names_another_worktrees_session_is_a_collision() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("fix")).unwrap();
    std::fs::create_dir(root.path().join("other-dev")).unwrap();
    let collision = |slug| session_name_collision(root.path(), slug);
    assert_eq!(collision("fix-codex"), Some("fix".into()));
    assert_eq!(collision("other"), Some("other-dev".into()));
    assert_eq!(collision("fix-codex-notes"), None);
    assert_eq!(collision("-dev"), None);
}

#[tokio::test]
async fn history_dates_a_creation_from_its_start_so_install_time_events_follow_it() {
    let (_scratch, mut service, _runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    service.config.install_command = Some("sleep 0.4".into());
    let before = now_ms();
    service
        .create(
            "michael/slow-install",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: true,
            },
            &cancellation,
        )
        .await
        .unwrap();
    // Something recorded while the install ran, such as a status the
    // new agent asserted.
    let during = u64::try_from(now_ms() - 200).unwrap();
    let (events, created_at) = service
        .mutate_store(&cancellation, move |store| {
            store.append_worktree_event(
                "slow-install",
                during,
                &wt_core::WorktreeEventKind::Conflict { resolved: false },
            )?;
            Ok((
                store.read_worktree_events("slow-install", 80)?,
                store.read_wt_state()?["slugs"]["slow-install"]["createdAt"]
                    .as_str()
                    .map(str::to_owned),
            ))
        })
        .await
        .unwrap();
    assert!(created_at.is_some(), "creation finished");
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(
        events[0].event,
        wt_core::WorktreeEventKind::Created {
            base: Some("main".into())
        }
    );
    let created = i64::try_from(events[0].at_ms).unwrap();
    assert!(
        created >= before && created <= now_ms() - 400,
        "dated when creation began, before the install: {created} vs {before}"
    );
    assert_eq!(
        events[1].event,
        wt_core::WorktreeEventKind::Conflict { resolved: false }
    );
}

/// A `git worktree add` that timed out is terminated and then killed.
/// It can leave its directory with no registration (Git was killed
/// during its own cleanup) or a registration still locked as
/// initializing. Rollback clears either, so the same create works at
/// once. A path that was there before the add is left alone.
#[tokio::test]
async fn rollback_clears_what_an_interrupted_worktree_add_left() {
    let (_scratch, service, runner, main, root) = setup().await;
    let cancellation = CancellationToken::new();
    let main = fs::canonicalize(&main).await.unwrap();
    let root = fs::canonicalize(&root).await.unwrap();
    let options = || CreateOptions {
        base: Some("refs/heads/main".into()),
        fetch_origin: false,
        run_install: false,
    };
    let interrupted = |path_was_absent| CreateProgress {
        checkout_attempted: true,
        path_was_absent,
        branch_created: true,
        ..CreateProgress::default()
    };

    let unregistered = root.join("slow");
    run(&runner, &main, &["branch", "michael/slow", "main"]).await;
    fs::create_dir_all(unregistered.join("src")).await.unwrap();
    fs::write(unregistered.join("src/half.txt"), "partial")
        .await
        .unwrap();
    service
        .rollback_create(
            &unregistered,
            &main,
            "michael/slow",
            interrupted(true),
            &cancellation,
        )
        .await
        .unwrap();
    assert!(!unregistered.exists());
    let retried = service
        .create("michael/slow", options(), &cancellation)
        .await
        .unwrap();
    assert_eq!(Path::new(&retried.target.path), unregistered);

    let locked = root.join("locked");
    let locked_path = locked.to_str().unwrap();
    run(
        &runner,
        &main,
        &["worktree", "add", "-b", "michael/locked", locked_path],
    )
    .await;
    run(
        &runner,
        &main,
        &["worktree", "lock", "--reason", "initializing", locked_path],
    )
    .await;
    service
        .rollback_create(
            &locked,
            &main,
            "michael/locked",
            interrupted(true),
            &cancellation,
        )
        .await
        .unwrap();
    assert!(!locked.exists());
    service
        .create("michael/locked", options(), &cancellation)
        .await
        .unwrap();

    // A lock a person set is never cleared, so their worktree stays.
    let kept = root.join("kept");
    let kept_path = kept.to_str().unwrap();
    run(
        &runner,
        &main,
        &["worktree", "add", "-b", "michael/kept", kept_path],
    )
    .await;
    run(
        &runner,
        &main,
        &["worktree", "lock", "--reason", "mine", kept_path],
    )
    .await;
    assert_eq!(
        service
            .git_lock_reason(&kept, &main, &cancellation)
            .await
            .as_deref(),
        Some("mine")
    );
    let _ = service
        .rollback_create(
            &kept,
            &main,
            "michael/kept",
            interrupted(true),
            &cancellation,
        )
        .await;
    assert!(kept.join(".git").exists());
    assert_eq!(
        service
            .git_lock_reason(&kept, &main, &cancellation)
            .await
            .as_deref(),
        Some("mine")
    );
    assert_eq!(
        porcelain_lock_reason(
            b"worktree /a\0locked\0\0worktree /b\0HEAD x\0\0",
            Path::new("/a")
        ),
        Some(String::new())
    );
    assert_eq!(
        porcelain_lock_reason(
            b"worktree /a\0locked\0\0worktree /b\0HEAD x\0\0",
            Path::new("/b")
        ),
        None
    );

    let theirs = root.join("theirs");
    fs::create_dir_all(&theirs).await.unwrap();
    fs::write(theirs.join("keep.txt"), "not ours")
        .await
        .unwrap();
    service
        .rollback_create(
            &theirs,
            &main,
            "michael/theirs",
            interrupted(false),
            &cancellation,
        )
        .await
        .unwrap();
    assert!(theirs.join("keep.txt").exists());
}

#[tokio::test]
async fn create_review_worktree_fetches_and_pins_verified_pr_head_anchor() {
    let (_scratch, service, runner, main, root) = setup().await;
    let cancellation = CancellationToken::new();
    let remote = root.parent().unwrap().join("review-origin.git");
    fs::create_dir_all(&remote).await.unwrap();
    run(&runner, &remote, &["init", "--bare"]).await;
    run(
        &runner,
        &main,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    )
    .await;
    run(&runner, &main, &["push", "origin", "main"]).await;
    run(&runner, &main, &["checkout", "-b", "contributor/review-42"]).await;
    fs::write(main.join("review.txt"), "reviewed head\n")
        .await
        .unwrap();
    run(&runner, &main, &["add", "review.txt"]).await;
    run(&runner, &main, &["commit", "-m", "review head"]).await;
    run(
        &runner,
        &main,
        &["push", "origin", "HEAD:refs/pull/42/head"],
    )
    .await;
    let expected_head = String::from_utf8(run(&runner, &main, &["rev-parse", "HEAD"]).await)
        .unwrap()
        .trim()
        .to_owned();
    run(&runner, &main, &["checkout", "main"]).await;
    run(&runner, &main, &["branch", "-D", "contributor/review-42"]).await;

    let created = service
        .create_from_pull_request(
            "contributor/review-42",
            42,
            &expected_head,
            CreateOptions {
                fetch_origin: false,
                run_install: false,
                ..CreateOptions::default()
            },
            &cancellation,
        )
        .await
        .unwrap();
    let checked_out = String::from_utf8(
        run(
            &runner,
            Path::new(&created.target.path),
            &["rev-parse", "HEAD"],
        )
        .await,
    )
    .unwrap();
    assert_eq!(checked_out.trim(), expected_head);

    let anchor = String::from_utf8(
        run(
            &runner,
            Path::new(&created.target.path),
            &["merge-base", "origin/main", "HEAD"],
        )
        .await,
    )
    .unwrap();
    let main_head = String::from_utf8(run(&runner, &main, &["rev-parse", "main"]).await).unwrap();
    assert_eq!(anchor.trim(), main_head.trim());
    let repository_state: serde_json::Value = {
        let store = Store::open(
            &service.config.state.path,
            service.config.state.identity.clone(),
        )
        .unwrap();
        serde_json::from_str(&store.read_repository_state_json().unwrap().unwrap()).unwrap()
    };
    assert_eq!(
        repository_state["slugs"][created.target.slug()]["baseBranch"],
        "main",
        "state = {repository_state}"
    );
    assert_eq!(
        repository_state["slugs"][created.target.slug()]["baseSha"],
        anchor.trim()
    );
}

#[tokio::test]
async fn create_review_worktree_refuses_branch_collision_and_moved_head() {
    let (_scratch, service, runner, main, root) = setup().await;
    let remote = root.parent().unwrap().join("review-origin.git");
    fs::create_dir_all(&remote).await.unwrap();
    run(&runner, &remote, &["init", "--bare"]).await;
    run(
        &runner,
        &main,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    )
    .await;
    run(&runner, &main, &["push", "origin", "main"]).await;
    run(&runner, &main, &["checkout", "-b", "pr/source"]).await;
    fs::write(main.join("review.txt"), "actual reviewed head\n")
        .await
        .unwrap();
    run(&runner, &main, &["add", "review.txt"]).await;
    run(&runner, &main, &["commit", "-m", "actual review head"]).await;
    let actual_head = String::from_utf8(run(&runner, &main, &["rev-parse", "HEAD"]).await)
        .unwrap()
        .trim()
        .to_owned();
    run(
        &runner,
        &main,
        &["push", "origin", "HEAD:refs/pull/43/head"],
    )
    .await;
    run(&runner, &main, &["checkout", "main"]).await;
    run(&runner, &main, &["branch", "-D", "pr/source"]).await;

    let stale = String::from_utf8(run(&runner, &main, &["rev-parse", "HEAD"]).await)
        .unwrap()
        .trim()
        .to_owned();
    let moved = service
        .create_from_pull_request(
            "pr/source",
            43,
            &stale,
            CreateOptions {
                fetch_origin: false,
                run_install: false,
                ..CreateOptions::default()
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        moved.to_string().contains("changed during checkout"),
        "unexpected error: {moved}"
    );
    assert!(!root.join("pr-source").exists());

    run(&runner, &main, &["branch", "pr/source", "main"]).await;
    let collision = service
        .create_from_pull_request(
            "pr/source",
            43,
            &actual_head,
            CreateOptions {
                fetch_origin: false,
                run_install: false,
                ..CreateOptions::default()
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(collision.to_string().contains("already exists on local"));
    assert!(!root.join("pr-source").exists());
}

#[tokio::test]
async fn default_origin_and_short_stacked_refs_resolve_as_commits() {
    let (_scratch, service, runner, main, _root) = setup().await;
    run(
        &runner,
        &main,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )
    .await;
    let cancellation = CancellationToken::new();
    let trunk = service
        .create(
            "michael/ENG-21-trunk-child",
            CreateOptions {
                fetch_origin: false,
                run_install: false,
                ..CreateOptions::default()
            },
            &cancellation,
        )
        .await
        .unwrap();
    let parent = service
        .create(
            "michael/ENG-22-parent",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    let child = service
        .create(
            "michael/ENG-23-child",
            CreateOptions {
                base: Some("michael/ENG-22-parent".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    for (slug, expected_base) in [
        ("ENG-21-trunk-child", "main"),
        ("ENG-23-child", "michael/ENG-22-parent"),
    ] {
        let slug = slug.to_owned();
        let state = tokio::task::spawn_blocking({
            let path = service.config.state.path.clone();
            let identity = service.config.state.identity.clone();
            move || {
                Store::open_read_only(path, identity)
                    .unwrap()
                    .read_slug_state(&slug)
                    .unwrap()
                    .unwrap()
            }
        })
        .await
        .unwrap();
        assert_eq!(state["baseBranch"], expected_base);
        assert!(state["baseSha"].as_str().is_some());
    }
    // Avoid leaving fixture checkouts around so worktree metadata is checked
    // by the same removal implementation this test exercises elsewhere.
    for target in [child.target, parent.target, trunk.target] {
        service
            .remove(
                &target,
                RemoveOptions {
                    force: true,
                    delete_branch: true,
                    landed: true,
                    removed_snapshot: None,
                    require_idle_agents: false,
                    by: None,
                },
                &cancellation,
            )
            .await
            .unwrap();
    }
}

async fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, contents).await.unwrap();
    let mut permissions = fs::metadata(path).await.unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).await.unwrap();
}

#[tokio::test]
async fn real_rift_create_and_remove_use_isolated_registry() {
    let binary = Path::new("/opt/homebrew/bin/rift");
    if !binary.is_file() {
        eprintln!("skipping real Rift integration: /opt/homebrew/bin/rift is unavailable");
        return;
    }
    use std::os::unix::fs::PermissionsExt;

    let (scratch, mut service, runner, main, root) = setup().await;
    let home = scratch.path().join("isolated rift home");
    let data = home.join("xdg-data");
    let config = home.join("xdg-config");
    fs::create_dir_all(&data).await.unwrap();
    fs::create_dir_all(&config).await.unwrap();
    let wrapper = scratch.path().join("rift-isolated");
    let script = format!(
        "#!/bin/sh\nexport HOME='{}'\nexport XDG_DATA_HOME='{}'\nexport XDG_CONFIG_HOME='{}'\nexec '{}' \"$@\"\n",
        home.display(),
        data.display(),
        config.display(),
        binary.display()
    );
    fs::write(&wrapper, script).await.unwrap();
    let mut permissions = fs::metadata(&wrapper).await.unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&wrapper, permissions).await.unwrap();
    service.config.backend = BackendKind::Rift;
    service.config.rift_binary = wrapper.into_os_string();

    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/ENG-88-rift-integration",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert!(Path::new(&created.target.path).join(".rift").is_file());
    assert!(
        Path::new(&created.target.path)
            .join("tracked.txt")
            .is_file()
    );
    let copied_ref = run(
        &runner,
        Path::new(&created.target.path),
        &["rev-parse", "refs/heads/main"],
    )
    .await;
    assert!(
        !copied_ref.is_empty(),
        "Rift clone should retain main-clone refs"
    );
    assert!(root.join("ENG-88-rift-integration").is_dir());
    let rows = service.repository.inventory(&cancellation).await.unwrap();
    assert!(
        rows.iter()
            .any(|row| row.target.slug() == "ENG-88-rift-integration")
    );

    service
        .remove(
            &created.target,
            RemoveOptions {
                force: false,
                delete_branch: true,
                landed: false,
                removed_snapshot: None,
                require_idle_agents: false,
                by: None,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert!(!Path::new(&created.target.path).exists());
    assert!(!root.join("ENG-88-rift-integration").exists());

    let stale_slug = "ENG-89-stale";
    let mut stale_create = CommandSpec::new(service.config.rift_binary.clone());
    stale_create.args = ["create", "--name", stale_slug, "--into"]
        .into_iter()
        .map(OsString::from)
        .chain([
            root.as_os_str().to_os_string(),
            OsString::from("--copy-all"),
        ])
        .collect();
    stale_create.cwd = Some(main.clone());
    let stale = runner.run(stale_create, &cancellation).await.unwrap();
    stale.checked("rift create stale fixture").unwrap();
    fs::remove_dir_all(root.join(stale_slug)).await.unwrap();
    let retried = service
        .create(
            "michael/ENG-89-stale",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert!(Path::new(&retried.target.path).join(".rift").is_file());
    service
        .remove(
            &retried.target,
            RemoveOptions {
                force: false,
                delete_branch: true,
                landed: false,
                removed_snapshot: None,
                require_idle_agents: false,
                by: None,
            },
            &cancellation,
        )
        .await
        .unwrap();

    let parent = service
        .create(
            "michael/ENG-90-parent",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    let parent_path = Path::new(&parent.target.path);
    fs::write(parent_path.join("parent-only.txt"), "stack base\n")
        .await
        .unwrap();
    run(&runner, parent_path, &["add", "parent-only.txt"]).await;
    run(
        &runner,
        parent_path,
        &["commit", "-m", "parent-only commit"],
    )
    .await;
    let parent_head = run(&runner, parent_path, &["rev-parse", "HEAD"]).await;
    let child = service
        .create(
            "michael/ENG-91-child",
            CreateOptions {
                base: Some("michael/ENG-90-parent".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    let child_path = Path::new(&child.target.path);
    assert_eq!(
        run(&runner, child_path, &["rev-parse", "HEAD"]).await,
        parent_head
    );
    assert!(child_path.join("parent-only.txt").is_file());
    service
        .remove(
            &child.target,
            RemoveOptions {
                force: true,
                delete_branch: true,
                landed: false,
                removed_snapshot: None,
                require_idle_agents: false,
                by: None,
            },
            &cancellation,
        )
        .await
        .unwrap();
    service
        .remove(
            &parent.target,
            RemoveOptions {
                force: true,
                delete_branch: true,
                landed: false,
                removed_snapshot: None,
                require_idle_agents: false,
                by: None,
            },
            &cancellation,
        )
        .await
        .unwrap();
}

async fn with_origin(runner: &ProcessRunner, scratch: &Path, main: &Path) -> PathBuf {
    let origin = scratch.join("origin.git");
    run(
        runner,
        scratch,
        &["init", "--bare", "-b", "main", origin.to_str().unwrap()],
    )
    .await;
    run(
        runner,
        main,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    )
    .await;
    run(runner, main, &["push", "-u", "origin", "main"]).await;
    let seed = scratch.join("seed");
    run(
        runner,
        scratch,
        &["clone", origin.to_str().unwrap(), seed.to_str().unwrap()],
    )
    .await;
    seed
}

async fn push_commit(runner: &ProcessRunner, seed: &Path, branch: &str, file: &str) -> String {
    run(runner, seed, &["checkout", "-B", branch]).await;
    fs::write(seed.join(file), format!("{file}\n"))
        .await
        .unwrap();
    run(runner, seed, &["add", file]).await;
    run(runner, seed, &["commit", "-m", file]).await;
    run(runner, seed, &["push", "origin", branch]).await;
    let head = rev(runner, seed, "HEAD").await;
    run(runner, seed, &["checkout", "main"]).await;
    head
}

fn finished_creation_phases(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["fields"]["message"] == "creation phase finished")
        .filter_map(|event| event["fields"]["phase"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn a_creation_fetches_before_its_checkout_and_maintains_the_main_clone_after_it() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let seed = with_origin(&runner, scratch.path(), &main).await;
    let pushed = push_commit(&runner, &seed, "main", "second.txt").await;
    let behind = rev(&runner, &main, "HEAD").await;
    assert_ne!(behind, pushed);

    let log = tempfile::NamedTempFile::new().unwrap();
    let file = log.reopen().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_ansi(false)
        .with_writer(move || file.try_clone().unwrap())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let created = service
        .create(
            "michael/ENG-70-fetched",
            CreateOptions {
                base: None,
                fetch_origin: true,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    drop(guard);

    // Forked from the base as origin had it when the creation asked.
    assert_eq!(
        rev(&runner, Path::new(&created.target.path), "HEAD").await,
        pushed
    );
    // The main clone's own branch was brought up to date as well, only
    // not while the checkout waited on it.
    assert_eq!(rev(&runner, &main, "HEAD").await, pushed);
    let phases = finished_creation_phases(log.path());
    let position = |name: &str| phases.iter().position(|phase| phase == name);
    assert!(
        position("fetch-origin").is_some()
            && position("fetch-origin") < position("git-worktree-checkout")
            && position("git-worktree-checkout") < position("origin-maintenance"),
        "{phases:?}"
    );
    assert_eq!(position("fetch-origin-including-maintenance"), None);
}

#[tokio::test]
async fn a_creation_reuses_a_recent_fetch_but_fetches_for_a_base_it_lacks() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let seed = with_origin(&runner, scratch.path(), &main).await;
    let fetched = rev(&runner, &main, "origin/main").await;
    let published = "michael/ENG-75-published";
    push_commit(&runner, &seed, published, "published.txt").await;
    assert_eq!(
        service
            .repository
            .fetch_origin_refs(Duration::ZERO, &cancellation)
            .await
            .unwrap(),
        wt_vcs::FetchedRefs::Fetched
    );
    let pushed = push_commit(&runner, &seed, "main", "second.txt").await;
    let topic = push_commit(&runner, &seed, "topic", "topic.txt").await;
    let options = |base: Option<&str>| CreateOptions {
        base: base.map(str::to_owned),
        fetch_origin: true,
        run_install: false,
    };

    let reused = service
        .create("michael/ENG-71-reused", options(None), &cancellation)
        .await
        .unwrap();
    assert_eq!(
        rev(&runner, Path::new(&reused.target.path), "HEAD").await,
        fetched,
        "the fetch made a moment ago stands in for another"
    );
    assert_eq!(rev(&runner, &main, "origin/main").await, fetched);

    // The reused fetch predates this base, so origin is asked after all.
    let stacked = service
        .create(
            "michael/ENG-72-stacked",
            options(Some("origin/topic")),
            &cancellation,
        )
        .await
        .unwrap();
    assert_eq!(
        rev(&runner, Path::new(&stacked.target.path), "HEAD").await,
        topic
    );
    assert_eq!(rev(&runner, &main, "origin/main").await, pushed);

    let refused = service
        .create(
            "michael/ENG-73-missing",
            options(Some("origin/never-pushed")),
            &cancellation,
        )
        .await;
    assert!(
        matches!(refused, Err(LifecycleError::Refused(message)) if message.contains("does not resolve"))
    );

    // A branch origin already has is checked out at the tip it has now,
    // not the one the reused fetch saw.
    run(&runner, &seed, &["checkout", published]).await;
    fs::write(seed.join("published.txt"), "pushed again\n")
        .await
        .unwrap();
    run(&runner, &seed, &["commit", "-am", "pushed again"]).await;
    run(&runner, &seed, &["push", "origin", published]).await;
    let newest = rev(&runner, &seed, "HEAD").await;
    let attached = service
        .create(published, options(None), &cancellation)
        .await
        .unwrap();
    assert_eq!(
        rev(&runner, Path::new(&attached.target.path), "HEAD").await,
        newest
    );
}

#[tokio::test]
async fn a_creation_from_the_local_trunk_still_maintains_it_first() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let seed = with_origin(&runner, scratch.path(), &main).await;
    let pushed = push_commit(&runner, &seed, "main", "second.txt").await;
    let created = service
        .create(
            "michael/ENG-74-local-trunk",
            CreateOptions {
                base: Some("main".into()),
                fetch_origin: true,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert_eq!(
        rev(&runner, Path::new(&created.target.path), "HEAD").await,
        pushed,
        "the local branch it forks from was advanced before the checkout"
    );
}

#[tokio::test]
async fn an_install_queues_for_a_slot_and_says_it_is_waiting() {
    let (scratch, mut service, _runner, _main, _root) = setup().await;
    service.config.install_command = Some("touch installed".into());
    let checkout = scratch.path().join("queued");
    fs::create_dir_all(&checkout).await.unwrap();
    let pool = crate::slots::DEPENDENCY_INSTALLS;
    let lock_dir = service.config.lock_dir.clone();
    let mut held = Vec::new();
    for _ in 0..pool.slots() {
        held.push(pool.try_acquire(&lock_dir).await.unwrap().unwrap());
    }
    let (waited, told) = tokio::sync::oneshot::channel();
    let install = tokio::spawn({
        let (service, checkout) = (service.clone(), checkout.clone());
        async move {
            service
                .prepare_install(&checkout, &CancellationToken::new(), || {
                    let _ = waited.send(());
                })
                .await
                .map(|install| install.is_some())
        }
    });
    tokio::time::timeout(Duration::from_secs(10), told)
        .await
        .expect("the install reports that it queued")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !pool.is_waiting(&lock_dir, "queued").await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the queued install is visible by its slug");
    assert!(!checkout.join("installed").exists());
    assert!(!install.is_finished());

    held.pop();
    assert!(
        tokio::time::timeout(Duration::from_secs(20), install)
            .await
            .expect("a freed slot goes to the queued install")
            .unwrap()
            .unwrap()
    );
    service
        .install(&checkout, &CancellationToken::new())
        .await
        .unwrap();
    assert!(checkout.join("installed").exists());
    assert!(!pool.is_waiting(&lock_dir, "queued").await);
}

/// A detected pnpm install starts from the main clone's packages, once the
/// main clone's own install has finished writing them.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_pnpm_install_is_seeded_from_the_main_clones_packages_after_its_install() {
    let (scratch, mut service, _runner, main, _root) = setup().await;
    let checkout = scratch.path().join("seeded");
    fs::create_dir_all(&checkout).await.unwrap();
    for lockfile in [checkout.join("pnpm-lock.yaml"), main.join("pnpm-lock.yaml")] {
        fs::write(lockfile, "").await.unwrap();
    }
    fs::create_dir_all(main.join("node_modules/.pnpm/dep@1"))
        .await
        .unwrap();
    fs::write(main.join("node_modules/.pnpm/lock.yaml"), "")
        .await
        .unwrap();
    fs::write(main.join("node_modules/.modules.yaml"), "{}")
        .await
        .unwrap();
    service
        .prepare_install(&checkout, &CancellationToken::new(), || {})
        .await
        .unwrap()
        .unwrap()
        .finished(Some(0));
    assert!(
        !checkout.join("node_modules").exists(),
        "seeding is off unless configured"
    );
    service.config.seed_from_main_clone = true;
    let main_install = service
        .repository
        .lock_main_dependency_sync(&CancellationToken::new())
        .await
        .unwrap();
    let install = tokio::spawn({
        let (service, checkout) = (service.clone(), checkout.clone());
        async move {
            let install = service
                .prepare_install(&checkout, &CancellationToken::new(), || {})
                .await
                .unwrap()
                .unwrap();
            let purge = install
                .spec
                .args
                .contains(&OsString::from("--config.confirm-modules-purge=false"));
            install.finished(Some(0));
            purge
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !install.is_finished(),
        "the seed waits for the main clone's install"
    );
    drop(main_install);

    assert!(
        tokio::time::timeout(Duration::from_secs(10), install)
            .await
            .unwrap()
            .unwrap()
    );
    assert!(checkout.join("node_modules/.pnpm/dep@1").is_dir());
}

/// The reused fetch skipped origin, so a branch pushed there a moment
/// ago is unknown locally. Recreated from the base it would diverge from
/// origin's branch of the same name.
#[tokio::test]
async fn a_creation_over_a_reused_fetch_still_finds_a_branch_just_pushed_to_origin() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let seed = with_origin(&runner, scratch.path(), &main).await;
    assert_eq!(
        service
            .repository
            .fetch_origin_refs(Duration::ZERO, &cancellation)
            .await
            .unwrap(),
        wt_vcs::FetchedRefs::Fetched
    );
    let branch = "michael/ENG-76-pushed-elsewhere";
    let pushed = push_commit(&runner, &seed, branch, "elsewhere.txt").await;
    let options = || CreateOptions {
        base: None,
        fetch_origin: true,
        run_install: false,
    };
    let created = service
        .create(branch, options(), &cancellation)
        .await
        .unwrap();
    assert_eq!(
        rev(&runner, Path::new(&created.target.path), "HEAD").await,
        pushed,
        "the worktree is on origin's branch, not a new one of its name"
    );

    // A name origin does not have is still created from the base, and
    // an origin that cannot be asked is not taken for "no such branch".
    let fresh = service
        .create("michael/ENG-77-new", options(), &cancellation)
        .await
        .unwrap();
    assert_eq!(
        rev(&runner, Path::new(&fresh.target.path), "HEAD").await,
        rev(&runner, &main, "origin/main").await
    );
    run(
        &runner,
        &main,
        &[
            "remote",
            "set-url",
            "origin",
            scratch.path().join("gone.git").to_str().unwrap(),
        ],
    )
    .await;
    let unreachable = service
        .create("michael/ENG-78-unreachable", options(), &cancellation)
        .await;
    assert!(unreachable.is_err());
    assert!(
        !scratch
            .path()
            .join("worktree root/ENG-78-unreachable")
            .exists()
    );
}

#[tokio::test]
async fn a_creation_hands_its_maintenance_to_deferred_work_instead_of_waiting_on_it() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let seed = with_origin(&runner, scratch.path(), &main).await;
    let pushed = push_commit(&runner, &seed, "main", "second.txt").await;
    let behind = rev(&runner, &main, "HEAD").await;
    let handed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let deferring = service.clone().with_deferred_maintenance({
        let handed = handed.clone();
        move || {
            handed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let created = deferring
        .create(
            "michael/ENG-79-deferred",
            CreateOptions {
                base: None,
                fetch_origin: true,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert_eq!(
        rev(&runner, Path::new(&created.target.path), "HEAD").await,
        pushed
    );
    assert_eq!(handed.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        rev(&runner, &main, "HEAD").await,
        behind,
        "the creation returned without touching the main clone"
    );
    // What the deferred work then runs.
    service.maintain_origin(&cancellation).await.unwrap();
    assert_eq!(rev(&runner, &main, "HEAD").await, pushed);

    // A creation that reused a fetch owes nothing and hands off nothing.
    deferring
        .create(
            "michael/ENG-80-reused",
            CreateOptions {
                base: None,
                fetch_origin: true,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert_eq!(handed.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A Rift clone takes the main clone's `node_modules` as it finds them,
/// so the main clone's dependency install must not be running then.
#[cfg(unix)]
#[tokio::test]
async fn a_rift_clone_is_copied_with_the_main_clones_install_held_off() {
    let (scratch, mut service, _runner, main, root) = setup().await;
    let rift = scratch.path().join("fake-rift");
    let (copying, finish) = (
        scratch.path().join("copying"),
        scratch.path().join("finish"),
    );
    // Stands in for the copy: says it began, then waits to be let go.
    write_executable(
        &rift,
        &format!(
            "#!/bin/sh\n[ \"$1\" = create ] || exit 0\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\necho 'fixture copy refused' >&2\nexit 1\n",
            copying.display(),
            finish.display()
        ),
    )
    .await;
    fs::create_dir_all(main.join(".rift")).await.unwrap();
    service.config.backend = BackendKind::Rift;
    service.config.rift_binary = rift.into_os_string();
    let cancellation = CancellationToken::new();
    let creating = tokio::spawn({
        let (service, cancellation) = (service.clone(), cancellation.clone());
        async move {
            service
                .create(
                    "michael/ENG-90-rift",
                    CreateOptions {
                        base: Some("refs/heads/main".into()),
                        fetch_origin: false,
                        run_install: false,
                    },
                    &cancellation,
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        while !copying.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the clone began copying");
    // What the main clone's install would wait on.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(500),
            service.repository.lock_main_dependency_sync(&cancellation),
        )
        .await
        .is_err(),
        "the main clone's install could start while the clone copies its packages"
    );
    fs::write(&finish, "").await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(20), creating)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    // Released with the copy, whatever became of the creation.
    tokio::time::timeout(
        Duration::from_secs(5),
        service.repository.lock_main_dependency_sync(&cancellation),
    )
    .await
    .expect("the install lock is free once the copy has ended")
    .unwrap();
    assert!(!root.join("ENG-90-rift").exists());
}
