use super::*;
use crate::service::test_support::*;
use std::time::Duration;

#[cfg(unix)]
#[tokio::test]
async fn failed_git_removal_reports_possible_partial_loss_without_forcing_a_retry() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (_scratch, service, runner, main, root) = setup().await;
    let path = root.join("partial");
    run(
        &runner,
        &main,
        &[
            "worktree",
            "add",
            "-b",
            "michael/partial",
            path.to_str().unwrap(),
        ],
    )
    .await;
    let protected = path.join("protected");
    fs::create_dir(&protected).await.unwrap();
    fs::write(protected.join("keep.txt"), "fixture only")
        .await
        .unwrap();
    fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o555))
        .await
        .unwrap();
    let result = service
        .remove_git_worktree(&path, &main, true, &CancellationToken::new())
        .await;
    // Restore fixture permissions even when an assertion below fails.
    fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o755))
        .await
        .unwrap();
    let error = result.unwrap_err();
    assert!(matches!(error, LifecycleError::IncompleteRemoval { .. }));
    let message = error.to_string();
    assert!(message.contains("files may already be missing"));
    assert!(message.contains("inspect the remaining checkout before retrying"));
    assert!(protected.join("keep.txt").exists());
    assert!(path.exists());
}

#[tokio::test]
async fn cleanup_is_refused_while_its_agent_is_busy_and_an_explicit_removal_is_not() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let stopped = Arc::new(AtomicBool::new(false));
    let checked = Arc::new(AtomicUsize::new(0));
    let service = service
        .with_before_remove({
            let stopped = stopped.clone();
            move |_target, _cancellation| {
                let stopped = stopped.clone();
                async move {
                    stopped.store(true, SeqCst);
                    Vec::new()
                }
            }
        })
        .with_idle_agent_check({
            let checked = checked.clone();
            move |target: WorktreeTarget, _cancellation| {
                let checked = checked.clone();
                async move {
                    checked.fetch_add(1, SeqCst);
                    Err(format!("{}: an agent is working", target.slug()))
                }
            }
        });
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/ENG-9-busy",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    let cleanup = RemoveOptions {
        require_idle_agents: true,
        ..RemoveOptions::default()
    };
    assert!(matches!(
        service.remove(&created.target, cleanup, &cancellation).await,
        Err(LifecycleError::AgentNotIdle(message))
            if message.contains("an agent is working") && message.contains("nothing was removed")
    ));
    assert_eq!(checked.load(SeqCst), 1);
    assert!(
        !stopped.load(SeqCst),
        "sessions were stopped for a refused cleanup"
    );
    assert!(Path::new(&created.target.path).exists());

    // `wt rm` and `d` are a person's decision: no agent check.
    service
        .remove(&created.target, RemoveOptions::default(), &cancellation)
        .await
        .unwrap();
    assert_eq!(checked.load(SeqCst), 1);
    assert!(stopped.load(SeqCst));
    assert!(!Path::new(&created.target.path).exists());
}

/// A checkout deleted while Git kept its registration stays on the board
/// as live. `rm` must finish it without the checkout, keeping the branch
/// unless forced, since its commits can no longer be checked.
#[tokio::test]
async fn a_registration_whose_checkout_is_gone_can_still_be_removed() {
    let (_scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/ENG-11-orphaned",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    fs::remove_dir_all(&created.target.path).await.unwrap();
    let registered = |service: &LifecycleService| {
        let cancellation = cancellation.clone();
        let slug = created.target.slug().to_owned();
        let service = service.clone();
        async move {
            service
                .repository
                .inventory(&cancellation)
                .await
                .unwrap()
                .iter()
                .any(|row| row.target.slug() == slug)
        }
    };
    assert!(registered(&service).await);

    let revision = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(revision.hazards, [MISSING_CHECKOUT_HAZARD]);
    assert!(is_lost_work_hazard(MISSING_CHECKOUT_HAZARD));
    let delete_branch = RemoveOptions {
        delete_branch: true,
        ..RemoveOptions::default()
    };
    assert!(matches!(
        service
            .remove_with_revision(&created.target, delete_branch, &revision, &cancellation)
            .await,
        Err(LifecycleError::Refused(message)) if message.contains("already gone")
    ));
    assert!(registered(&service).await);

    let result = service
        .remove_with_revision(
            &created.target,
            RemoveOptions::default(),
            &revision,
            &cancellation,
        )
        .await
        .unwrap();
    assert!(result.removed && !result.deleted_branch);
    assert!(!registered(&service).await);
    let branch = runner
        .run(
            CommandSpec::new("git")
                .args([
                    "show-ref",
                    "--verify",
                    "--quiet",
                    "refs/heads/michael/ENG-11-orphaned",
                ])
                .cwd(&main),
            &cancellation,
        )
        .await
        .unwrap();
    assert!(branch.status.success());
}

/// Removal deletes the branch the checkout is on only when wt has a claim
/// to it. A checkout `gh pr close --delete-branch` switched to the trunk,
/// to the production branch or to origin's default branch keeps that
/// branch, forced or not; one on another branch than wt made it for keeps
/// it unless forced; an ordinary row's branch goes.
#[tokio::test]
async fn removal_never_deletes_a_branch_wt_has_no_claim_to() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let remote = scratch.path().join("origin.git");
    run(
        &runner,
        scratch.path(),
        &["init", "--bare", remote.to_str().unwrap()],
    )
    .await;
    run(
        &runner,
        &main,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    )
    .await;
    run(&runner, &main, &["branch", "production"]).await;
    run(&runner, &main, &["branch", "release"]).await;
    run(&runner, &main, &["push", "origin", "main", "release"]).await;
    run(
        &runner,
        &main,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/release",
        ],
    )
    .await;
    let remove = |branch: &'static str, onto: Option<&'static str>, force: bool| {
        let (service, runner, cancellation, main) = (&service, &runner, &cancellation, &main);
        async move {
            let mut target = linked(service, branch).await;
            let path = PathBuf::from(&target.path);
            if let Some(onto) = onto {
                run(
                    runner,
                    &path,
                    &["checkout", "-q", "--ignore-other-worktrees", onto],
                )
                .await;
                target.branch = onto.into();
            }
            let result = service
                .remove(
                    &target,
                    RemoveOptions {
                        delete_branch: true,
                        force,
                        ..RemoveOptions::default()
                    },
                    cancellation,
                )
                .await
                .unwrap();
            assert!(result.removed);
            let exists = |name: &str| {
                let name = format!("refs/heads/{name}");
                let main = main.to_path_buf();
                async move {
                    let mut spec = CommandSpec::new("git").args([
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        name.as_str(),
                    ]);
                    spec.cwd = Some(main);
                    runner
                        .run(spec, &CancellationToken::new())
                        .await
                        .unwrap()
                        .status
                        .success()
                }
            };
            (result, exists(onto.unwrap_or(branch)).await)
        }
    };
    let (result, kept) = remove("michael/ENG-41-trunk", Some("main"), false).await;
    assert!(kept && !result.deleted_branch);
    assert_eq!(
        result.kept_branch.as_deref(),
        Some("kept branch main: it is the configured trunk ([branch] base)")
    );
    let (result, kept) = remove("michael/ENG-42-production", Some("production"), true).await;
    assert!(kept, "force never deletes a protected branch");
    assert_eq!(
        result.kept_branch.as_deref(),
        Some(
            "kept branch production: it is the configured production branch ([branch] production)"
        )
    );
    let (result, kept) = remove("michael/ENG-43-default", Some("release"), true).await;
    assert!(kept);
    assert_eq!(
        result.kept_branch.as_deref(),
        Some("kept branch release: it is the repository's default branch (origin/HEAD)")
    );
    let (result, kept) = remove("michael/ENG-44-plain", None, false).await;
    assert!(!kept && result.deleted_branch && result.kept_branch.is_none());
    fixture_off_branch(&service, &runner, &cancellation).await;
}

/// A checkout on another branch than the one wt recorded for the row
/// keeps that branch unless the removal is forced.
async fn fixture_off_branch(
    service: &LifecycleService,
    runner: &ProcessRunner,
    cancellation: &CancellationToken,
) {
    for force in [false, true] {
        let recorded = if force {
            "michael/ENG-46-forced"
        } else {
            "michael/ENG-45-recorded"
        };
        let side = if force { "side-forced" } else { "side" };
        let mut target = linked(service, recorded).await;
        let path = PathBuf::from(&target.path);
        let slug = target.slug().to_owned();
        service
            .mutate_store(cancellation, move |store| {
                store.set_slug_branch(&slug, recorded)
            })
            .await
            .unwrap();
        run(runner, &path, &["checkout", "-q", "-b", side]).await;
        target.branch = side.into();
        let result = service
            .remove(
                &target,
                RemoveOptions {
                    delete_branch: true,
                    force,
                    ..RemoveOptions::default()
                },
                cancellation,
            )
            .await
            .unwrap();
        if force {
            assert!(result.deleted_branch, "{result:?}");
        } else {
            assert_eq!(
                result.kept_branch.as_deref(),
                Some(format!(
                    "kept branch side: the checkout is on side, not {recorded}, the branch wt made it for; force to delete it"
                ).as_str())
            );
        }
    }
}

#[tokio::test]
async fn retired_rift_clones_remove_without_rift_and_keep_normal_safety_guards() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let cancellation = CancellationToken::new();
    let mut targets = Vec::new();
    for name in [
        "legacy-clean",
        "legacy-dirty",
        "legacy-unpushed",
        "legacy-verify",
    ] {
        let path = root.join(name);
        run(
            &runner,
            &main,
            &[
                "clone",
                "--no-hardlinks",
                main.to_str().unwrap(),
                path.to_str().unwrap(),
            ],
        )
        .await;
        run(&runner, &path, &["switch", "-c", name]).await;
        fs::write(path.join(".rift"), "fixture marker")
            .await
            .unwrap();
        fs::write(path.join(".git/info/exclude"), ".rift\n")
            .await
            .unwrap();
        targets.push(local_worktree_target(name, name, path.to_string_lossy()));
    }
    let dirty = Path::new(&targets[1].path);
    fs::write(dirty.join("tracked.txt"), "uncommitted work")
        .await
        .unwrap();
    let unpushed = Path::new(&targets[2].path);
    fs::write(unpushed.join("tracked.txt"), "unpublished work")
        .await
        .unwrap();
    run(&runner, unpushed, &["add", "tracked.txt"]).await;
    run(
        &runner,
        unpushed,
        &[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "private commit",
        ],
    )
    .await;
    // Publish the verify fixture's branch so its only hazard is the gate.
    run(
        &runner,
        Path::new(&targets[3].path),
        &["update-ref", "refs/remotes/origin/legacy-verify", "HEAD"],
    )
    .await;
    run(
        &runner,
        Path::new(&targets[3].path),
        &["branch", "--set-upstream-to", "origin/legacy-verify"],
    )
    .await;
    service
        .mutate_store(&cancellation, |store| {
            store.set_slug_work_status(
                "legacy-verify",
                Some(&wt_store::WorkStatusRecord {
                    state: "ready".into(),
                    at: "fixture".into(),
                    note: None,
                    risk: Some("low".into()),
                    sha: None,
                    by: None,
                    blocked_on: None,
                    verify_after_merge: Some("check the deployment".into()),
                    verify_in: None,
                    extra: Default::default(),
                }),
            )
        })
        .await
        .unwrap();
    for (target, hazard) in [
        (&targets[1], "uncommitted changes"),
        (&targets[2], "unpushed commit"),
        (
            &targets[3],
            "still owes: check: check the deployment (in staging)",
        ),
    ] {
        let result = service
            .remove(target, RemoveOptions::default(), &cancellation)
            .await;
        assert!(
            matches!(result, Err(LifecycleError::Refused(ref message)) if message.contains(hazard)),
            "{result:?}"
        );
        assert!(Path::new(&target.path).exists());
    }
    service
        .remove(&targets[0], RemoveOptions::default(), &cancellation)
        .await
        .unwrap();
    assert!(!Path::new(&targets[0].path).exists());
    assert_eq!(
        fs::read_to_string(dirty.join("tracked.txt")).await.unwrap(),
        "uncommitted work"
    );
    assert_eq!(
        fs::read_to_string(unpushed.join("tracked.txt"))
            .await
            .unwrap(),
        "unpublished work"
    );
    assert!(main.join(".git").is_dir());
}

#[tokio::test]
async fn retired_clone_removal_refuses_linked_git_metadata_and_cancellation() {
    let (_scratch, service, _runner, _main, root) = setup().await;
    let path = root.join("not-an-independent-clone");
    fs::create_dir(&path).await.unwrap();
    let path = fs::canonicalize(path).await.unwrap();
    fs::write(path.join(".rift"), "marker").await.unwrap();
    fs::write(path.join(".git"), "gitdir: elsewhere")
        .await
        .unwrap();
    assert!(matches!(
        service
            .remove_retired_clone(&path, &CancellationToken::new())
            .await,
        Err(LifecycleError::Refused(_))
    ));
    assert!(path.exists());
    fs::remove_file(path.join(".git")).await.unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(_main.join(".git"), path.join(".git")).unwrap();
        assert!(matches!(
            service
                .remove_retired_clone(&path, &CancellationToken::new())
                .await,
            Err(LifecycleError::Refused(_))
        ));
        assert!(_main.join(".git/HEAD").exists());
        fs::remove_file(path.join(".git")).await.unwrap();
    }
    fs::create_dir(path.join(".git")).await.unwrap();
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert!(matches!(
        service.remove_retired_clone(&path, &cancellation).await,
        Err(LifecycleError::Cancelled)
    ));
    assert!(path.exists());
}

#[tokio::test]
async fn retired_clone_removal_survives_a_writer_recreating_git_entries() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let target = retired_clone_fixture(&runner, &main, &root, "busy-clone").await;
    let path = PathBuf::from(&target.path);
    let cookies = path.join(".git/fsmonitor--daemon/cookies");
    std::fs::create_dir_all(&cookies).unwrap();
    for index in 0..2000 {
        std::fs::write(cookies.join(format!("seed-{index}")), "").unwrap();
    }
    // Model a daemon that keeps writing cookies into the directory it
    // already holds, wherever it has been renamed to. It never recreates
    // parents, so it cannot resurrect the original checkout path.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writer = std::thread::spawn({
        let stop = Arc::clone(&stop);
        let writes = Arc::clone(&writes);
        let root = root.clone();
        move || {
            let mut first_quarantine_write = None::<std::time::Instant>;
            let mut index = 0usize;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if first_quarantine_write
                    .is_some_and(|at| at.elapsed() > Duration::from_millis(300))
                {
                    break;
                }
                for directory in quarantines(&root) {
                    let cookies = directory.join(".git/fsmonitor--daemon/cookies");
                    index += 1;
                    if std::fs::write(cookies.join(format!("live-{index}")), "").is_ok() {
                        first_quarantine_write.get_or_insert_with(std::time::Instant::now);
                        writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                std::thread::yield_now();
            }
        }
    });
    let result = service
        .remove(&target, RemoveOptions::default(), &CancellationToken::new())
        .await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();
    assert!(!path.exists(), "original checkout path must be gone");
    // The writer stops 300ms after its first quarantine write, before the
    // third bounded attempt, so deletion must finish. Without the retry,
    // this fixture fails with `Directory not empty`.
    let removed = result.unwrap();
    assert!(removed.removed);
    assert!(quarantines(&root).is_empty(), "{:?}", quarantines(&root));
    let removed = service
        .mutate_store(&CancellationToken::new(), |store| {
            store.read_removed_worktrees()
        })
        .await
        .unwrap();
    assert!(removed.iter().any(|entry| entry.slug == "busy-clone"));
    assert!(
        writes.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "the writer never raced the deletion"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn removal_stops_the_checkout_fsmonitor_daemon_before_deleting() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let target = retired_clone_fixture(&runner, &main, &root, "watched").await;
    let path = PathBuf::from(&target.path);
    run(&runner, &path, &["-c", "core.fsmonitor=true", "status"]).await;
    let ipc = path.join(".git/fsmonitor--daemon.ipc");
    if !ipc.exists() {
        // This Git build has no builtin fsmonitor; nothing to stop.
        return;
    }
    let row = service
        .find_live_target(&target, &CancellationToken::new())
        .await
        .unwrap();
    service
        .stop_fsmonitor(&row, &path, &CancellationToken::new())
        .await;
    assert!(!ipc.exists(), "daemon IPC must be gone after stop");
    run(&runner, &path, &["-c", "core.fsmonitor=true", "status"]).await;
    assert!(ipc.exists());
    service
        .remove(&target, RemoveOptions::default(), &CancellationToken::new())
        .await
        .unwrap();
    assert!(!path.exists());
    assert!(quarantines(&root).is_empty());
}

#[tokio::test]
async fn retired_clone_removal_waits_for_in_flight_clone_maintenance() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let target = retired_clone_fixture(&runner, &main, &root, "maintained").await;
    let held = service
        .repository
        .lock_clone_maintenance("maintained", &CancellationToken::new())
        .await
        .unwrap();
    let removal = tokio::spawn({
        let service = service.clone();
        let target = target.clone();
        async move {
            service
                .remove(&target, RemoveOptions::default(), &CancellationToken::new())
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        Path::new(&target.path).join(".git/HEAD").exists(),
        "removal must not delete while clone maintenance is running"
    );
    assert!(!removal.is_finished());
    drop(held);
    removal.await.unwrap().unwrap();
    assert!(!Path::new(&target.path).exists());
}

#[tokio::test]
async fn removing_an_unmerged_parent_keeps_its_children_stacked_on_it() {
    let (_scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let options = |base: &str| CreateOptions {
        base: Some(base.into()),
        fetch_origin: false,
        run_install: false,
    };
    let remove = |landed| RemoveOptions {
        force: true,
        delete_branch: true,
        landed,
        ..RemoveOptions::default()
    };
    let base_of = |slug: &'static str| {
        let service = service.clone();
        let cancellation = cancellation.clone();
        async move {
            service
                .read_slug_state(slug, &cancellation)
                .await
                .unwrap()
                .unwrap()["baseBranch"]
                .clone()
        }
    };
    for (parent, child) in [("michael/pushed", "michael/onpushed")] {
        let parent_target = service
            .create(parent, options("refs/heads/main"), &cancellation)
            .await
            .unwrap();
        service
            .create(
                child,
                options(&format!("refs/heads/{parent}")),
                &cancellation,
            )
            .await
            .unwrap();
        // The parent is pushed and unmerged: origin still carries it.
        run(
            &runner,
            &main,
            &[
                "update-ref",
                &format!("refs/remotes/origin/{parent}"),
                &format!("refs/heads/{parent}"),
            ],
        )
        .await;
        let result = service
            .remove(&parent_target.target, remove(false), &cancellation)
            .await
            .unwrap();
        assert!(result.deleted_branch);
    }
    assert_eq!(base_of("onpushed").await, "michael/pushed");

    // A landed parent, and one gone from origin too, still release their
    // children to the parent's own base.
    let landed = service
        .create("michael/landed", options("refs/heads/main"), &cancellation)
        .await
        .unwrap();
    service
        .create(
            "michael/onlanded",
            options("refs/heads/michael/landed"),
            &cancellation,
        )
        .await
        .unwrap();
    run(
        &runner,
        &main,
        &[
            "update-ref",
            "refs/remotes/origin/michael/landed",
            "refs/heads/michael/landed",
        ],
    )
    .await;
    service
        .remove(&landed.target, remove(true), &cancellation)
        .await
        .unwrap();
    assert_eq!(base_of("onlanded").await, "main");

    let local = service
        .create("michael/local", options("refs/heads/main"), &cancellation)
        .await
        .unwrap();
    service
        .create(
            "michael/onlocal",
            options("refs/heads/michael/local"),
            &cancellation,
        )
        .await
        .unwrap();
    service
        .remove(&local.target, remove(false), &cancellation)
        .await
        .unwrap();
    assert_eq!(base_of("onlocal").await, "main");
}

#[cfg(unix)]
#[tokio::test]
async fn witnessed_removal_frees_the_slug_before_its_files_are_deleted() {
    let (_scratch, service, _runner, main, root) = setup().await;
    let cancellation = CancellationToken::new();
    fs::write(main.join(".git/info/exclude"), "node_modules\n")
        .await
        .unwrap();
    let target = linked(&service, "michael/ENG-31-fast").await;
    let path = PathBuf::from(&target.path);
    fs::create_dir_all(path.join("node_modules/pkg"))
        .await
        .unwrap();
    fs::write(path.join("node_modules/pkg/index.js"), "x")
        .await
        .unwrap();
    // Another registration whose checkout is missing is not this
    // removal's to prune.
    let missing = linked(&service, "michael/ENG-32-missing").await;
    std::fs::remove_dir_all(&missing.path).unwrap();
    let revision = service
        .removal_revision(&target, false, &cancellation)
        .await
        .unwrap();
    let (result, quarantined) = service
        .remove_with_revision_deferred(&target, RemoveOptions::default(), &revision, &cancellation)
        .await
        .unwrap();
    assert!(result.removed);
    assert_eq!(result.warnings, Vec::<String>::new());
    let quarantined = quarantined.expect("the checkout is moved aside, not deleted yet");
    assert!(!path.exists());
    assert!(
        quarantined
            .path()
            .join("node_modules/pkg/index.js")
            .exists()
    );
    assert!(!registered(&service, target.slug()).await);
    assert!(registered(&service, missing.slug()).await);
    assert!(
        FileLock::try_acquire(&service.config.lock_dir, target.slug(), "probe")
            .await
            .unwrap()
            .is_some()
    );
    let removed = service
        .mutate_store(&cancellation, |store| store.read_removed_worktrees())
        .await
        .unwrap();
    assert!(removed.iter().any(|entry| entry.slug == target.slug()));
    // The slug is usable again while the old files still exist.
    let again = linked(&service, "michael/ENG-31-fast").await;
    assert_eq!(again.path, target.path);
    assert_eq!(
        service.delete_quarantined(quarantined, &cancellation).await,
        None
    );
    assert!(quarantines(&root).is_empty(), "{:?}", quarantines(&root));
    assert!(path.join("tracked.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_checkout_dirtied_after_planning_is_refused_before_it_is_moved_aside() {
    let (_scratch, service, _runner, _main, root) = setup().await;
    let cancellation = CancellationToken::new();
    let target = linked(&service, "michael/ENG-33-dirty-late").await;
    let path = PathBuf::from(&target.path);
    let revision = service
        .removal_revision(&target, false, &cancellation)
        .await
        .unwrap();
    fs::write(path.join("tracked.txt"), "edited after the plan\n")
        .await
        .unwrap();
    let result = service
        .remove_with_revision_deferred(&target, RemoveOptions::default(), &revision, &cancellation)
        .await;
    assert!(
        matches!(&result, Err(LifecycleError::Refused(message)) if message.contains("changed")),
        "{result:?}"
    );
    assert_eq!(
        fs::read_to_string(path.join("tracked.txt")).await.unwrap(),
        "edited after the plan\n"
    );
    assert!(quarantines(&root).is_empty());
    assert!(registered(&service, target.slug()).await);
}

#[cfg(unix)]
#[tokio::test]
async fn a_git_locked_worktree_is_refused_not_moved_aside() {
    let (_scratch, service, runner, main, root) = setup().await;
    let cancellation = CancellationToken::new();
    let target = linked(&service, "michael/ENG-34-locked").await;
    let revision = service
        .removal_revision(&target, false, &cancellation)
        .await
        .unwrap();
    run(&runner, &main, &["worktree", "lock", &target.path]).await;
    for force in [false, true] {
        let result = service
            .remove_with_revision_deferred(
                &target,
                RemoveOptions {
                    force,
                    ..RemoveOptions::default()
                },
                &revision,
                &cancellation,
            )
            .await;
        assert!(
            matches!(&result, Err(LifecycleError::Refused(message)) if message.contains("locked in Git")),
            "{result:?}"
        );
        assert!(Path::new(&target.path).join("tracked.txt").exists());
        assert!(quarantines(&root).is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_checkout_that_cannot_be_moved_aside_is_removed_in_place_by_git() {
    let (_scratch, service, _runner, _main, root) = setup().await;
    let cancellation = CancellationToken::new();
    let target = linked(&service, "michael/ENG-35-unmovable").await;
    let path = PathBuf::from(&target.path);
    let revision = service
        .removal_revision(&target, false, &cancellation)
        .await
        .unwrap();
    // Quarantine fails at its claim, before anything is renamed.
    let _held = claim_directory(&path).unwrap().unwrap();
    let (result, quarantined) = service
        .remove_with_revision_deferred(&target, RemoveOptions::default(), &revision, &cancellation)
        .await
        .unwrap();
    assert!(result.removed);
    assert!(quarantined.is_none());
    assert!(!path.exists());
    assert!(quarantines(&root).is_empty());
    assert!(!registered(&service, target.slug()).await);
}

fn finished_phases(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["fields"]["message"] == "removal phase finished")
        .filter_map(|event| event["fields"]["phase"].as_str().map(str::to_owned))
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn only_a_witnessed_removal_moves_the_checkout_aside() {
    let (_scratch, service, _runner, _main, root) = setup().await;
    let cancellation = CancellationToken::new();
    let unwitnessed = linked(&service, "michael/ENG-38-unwitnessed").await;
    let witnessed = linked(&service, "michael/ENG-39-witnessed").await;
    let revision = service
        .removal_revision(&witnessed, false, &cancellation)
        .await
        .unwrap();
    let capture = || {
        let log = tempfile::NamedTempFile::new().unwrap();
        let file = log.reopen().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_ansi(false)
            .with_writer(move || file.try_clone().unwrap())
            .finish();
        (tracing::subscriber::set_default(subscriber), log)
    };

    let (guard, log) = capture();
    let result = service
        .remove(&unwitnessed, RemoveOptions::default(), &cancellation)
        .await
        .unwrap();
    drop(guard);
    assert!(result.removed);
    let phases = finished_phases(log.path());
    assert!(phases.iter().any(|phase| phase == "git-worktree-remove"));
    assert!(
        !phases.iter().any(|phase| phase.starts_with("quarantine-")),
        "{phases:?}"
    );

    let (guard, log) = capture();
    let result = service
        .remove_with_revision(
            &witnessed,
            RemoveOptions::default(),
            &revision,
            &cancellation,
        )
        .await
        .unwrap();
    drop(guard);
    assert!(result.removed);
    let phases = finished_phases(log.path());
    let position = |name: &str| phases.iter().position(|phase| phase == name);
    assert!(
        position("quarantine-rename") < position("total")
            && position("total") < position("quarantine-delete")
            && position("quarantine-rename").is_some(),
        "{phases:?}"
    );
    assert!(!Path::new(&witnessed.path).exists());
    assert!(quarantines(&root).is_empty());
}

#[tokio::test]
async fn a_moved_or_unreadable_published_base_says_what_happened_and_removes_nothing() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let origin = scratch.path().join("origin.git");
    run(
        &runner,
        scratch.path(),
        &[
            "clone",
            "--bare",
            main.to_str().unwrap(),
            origin.to_str().unwrap(),
        ],
    )
    .await;
    run(
        &runner,
        &main,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    )
    .await;
    let planned_tip = rev(&runner, &main, "refs/heads/main").await;
    let target = linked(&service, "michael/ENG-40-base").await;
    let mut revision = service
        .removal_revision(&target, true, &cancellation)
        .await
        .unwrap();
    let options = || RemoveOptions {
        landed: true,
        ..RemoveOptions::default()
    };
    let refusal = |result: Result<RemoveResult, LifecycleError>| match result {
        Err(LifecycleError::Refused(message)) => message,
        other => panic!("expected a refusal, got {other:?}"),
    };

    fs::write(main.join("tracked.txt"), "trunk moved\n")
        .await
        .unwrap();
    run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
    run(&runner, &main, &["push", "origin", "main"]).await;
    revision.published_base = Some(Box::new(("refs/heads/main".into(), planned_tip.clone())));
    let moved = refusal(
        service
            .remove_with_revision(&target, options(), &revision, &cancellation)
            .await,
    );
    assert!(
        moved.starts_with("published base changed: origin's main moved")
            && moved.contains("nothing was removed")
            && moved.contains("retry"),
        "{moved}"
    );

    revision.published_base = Some(Box::new(("refs/heads/absent".into(), planned_tip.clone())));
    let gone = refusal(
        service
            .remove_with_revision(&target, options(), &revision, &cancellation)
            .await,
    );
    assert!(
        gone.contains("origin no longer has absent") && gone.contains("nothing was removed"),
        "{gone}"
    );

    run(
        &runner,
        &main,
        &[
            "remote",
            "set-url",
            "origin",
            scratch.path().join("unreachable.git").to_str().unwrap(),
        ],
    )
    .await;
    revision.published_base = Some(Box::new(("refs/heads/main".into(), planned_tip)));
    let unavailable = refusal(
        service
            .remove_with_revision(&target, options(), &revision, &cancellation)
            .await,
    );
    assert!(
        unavailable.starts_with("published base is unavailable")
            && unavailable.contains("nothing was removed"),
        "{unavailable}"
    );
    assert!(Path::new(&target.path).join("tracked.txt").exists());
}

/// The starter of a durable removal is told the worktree is locked only
/// once it is, and a worktree another operation holds is refused whole.
#[tokio::test]
async fn a_removal_reports_its_lock_before_it_checks_or_removes_anything() {
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let target = linked(&service, "michael/ENG-81-handover").await;
    let revision = service
        .removal_revision(&target, false, &cancellation)
        .await
        .unwrap();
    let handover = |wait: Duration, locked: &Arc<std::sync::atomic::AtomicBool>| {
        let locked = locked.clone();
        let (lock_dir, slug) = (service.config.lock_dir.clone(), target.slug().to_owned());
        RemovalHandover {
            lock_wait: wait,
            locked: Box::new(move || {
                Box::pin(async move {
                    // The removal itself holds the worktree's lock here.
                    assert!(
                        FileLock::try_acquire(&lock_dir, &slug, "probe")
                            .await
                            .unwrap()
                            .is_none()
                    );
                    locked.store(true, std::sync::atomic::Ordering::SeqCst);
                })
            }),
        }
    };

    let busy = FileLock::try_acquire(&service.config.lock_dir, target.slug(), "restack")
        .await
        .unwrap()
        .unwrap();
    let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let refused = service
        .remove_with_revision_handover(
            &target,
            RemoveOptions::default(),
            &revision,
            handover(Duration::from_millis(300), &locked),
            &cancellation,
        )
        .await;
    assert!(
        matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("another operation")),
        "{refused:?}"
    );
    assert!(!locked.load(std::sync::atomic::Ordering::SeqCst));
    assert!(Path::new(&target.path).exists());

    drop(busy);
    let (removed, quarantined) = service
        .remove_with_revision_handover(
            &target,
            RemoveOptions::default(),
            &revision,
            handover(Duration::from_secs(30), &locked),
            &cancellation,
        )
        .await
        .unwrap();
    assert!(removed.removed && locked.load(std::sync::atomic::Ordering::SeqCst));
    drop(quarantined);
}

/// `--force` gets past the project's stop hook and nothing else: any
/// other failure to stop the server leaves it possibly running in the
/// checkout that would be deleted under it.
#[test]
fn only_the_stop_hooks_own_failure_is_forced_past() {
    let dev = LifecycleError::Dev;
    assert!(dev_stop_hook_failed(&dev(
        wt_dev::DevServerError::StopCommandFailed {
            slug: "one".into(),
            output: "volume is gone".into(),
        }
    )));
    assert!(dev_stop_hook_failed(&dev(wt_dev::DevServerError::Process(
        ProcessError::Timeout {
            program: "sh".into(),
            timeout: Duration::from_secs(300),
        }
    ))));
    for other in [
        dev(wt_dev::DevServerError::Io {
            path: "/dev-dir/one.port".into(),
            source: io::Error::other("unreadable"),
        }),
        dev(wt_dev::DevServerError::Process(ProcessError::Io {
            program: "sh".into(),
            operation: "spawn",
            source: io::Error::other("no shell"),
        })),
        dev(wt_dev::DevServerError::Cancelled),
        LifecycleError::Refused("something else".into()),
    ] {
        assert!(!dev_stop_hook_failed(&other), "{other}");
    }
}

/// Moving a checkout aside bypasses Git's own refusals, so a worktree
/// Git would refuse (locked, or unforced with submodules) is left to Git.
#[cfg(unix)]
#[tokio::test]
async fn only_a_worktree_git_would_remove_is_moved_aside() {
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let target = linked(&service, "michael/ENG-35-movable").await;
    let row = live_row(&service, &target).await;
    let path = fs::canonicalize(&target.path).await.unwrap();
    let identity = directory_identity(&std::fs::symlink_metadata(&path).unwrap());
    for force in [false, true] {
        assert_eq!(
            service
                .movable_linked_worktree(&row, &path, Some(identity), force)
                .await
                .unwrap(),
            Some(identity)
        );
    }

    // Git reports the worktree locked although its lock file is gone.
    let locked = WorktreeRecord {
        locked: true,
        ..row.clone()
    };
    let refused = service
        .movable_linked_worktree(&locked, &path, Some(identity), true)
        .await;
    assert!(
        matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("locked in Git")),
        "{refused:?}"
    );

    fs::write(path.join(".gitmodules"), "").await.unwrap();
    assert_eq!(
        service
            .movable_linked_worktree(&row, &path, Some(identity), false)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        service
            .movable_linked_worktree(&row, &path, Some(identity), true)
            .await
            .unwrap(),
        Some(identity)
    );
}

/// The branch's own checkout is not another worktree holding it.
#[tokio::test]
async fn a_branch_is_kept_only_for_another_worktree_on_it_not_its_own() {
    let (_scratch, service, runner, main, root) = setup().await;
    let cancellation = CancellationToken::new();
    let target = linked(&service, "michael/ENG-36-shared").await;
    let row = live_row(&service, &target).await;
    assert_eq!(
        service
            .kept_branch(&row, false, &cancellation)
            .await
            .unwrap(),
        None
    );
    let second = root.join("second");
    run(
        &runner,
        &main,
        &[
            "worktree",
            "add",
            "-f",
            second.to_str().unwrap(),
            "michael/ENG-36-shared",
        ],
    )
    .await;
    let kept = service
        .kept_branch(&row, false, &cancellation)
        .await
        .unwrap();
    assert!(
        kept.as_deref()
            .is_some_and(|why| why.contains("has it checked out")),
        "{kept:?}"
    );
}

#[tokio::test]
async fn a_cancelled_idle_agent_check_is_a_cancellation_not_a_busy_agent() {
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let service = service
        .with_idle_agent_check(|_, _| async { Err("the session did not answer".to_owned()) });
    let target = linked(&service, "michael/ENG-37-idle").await;
    let row = live_row(&service, &target).await;
    let options = RemoveOptions {
        require_idle_agents: true,
        ..RemoveOptions::default()
    };
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        service.hold_idle_agents(&row, &options, &cancelled).await,
        Err(LifecycleError::Cancelled)
    ));
    assert!(matches!(
        service.hold_idle_agents(&row, &options, &CancellationToken::new()).await,
        Err(LifecycleError::AgentNotIdle(why)) if why.contains("the session did not answer")
    ));
}

/// History written at removal must describe this worktree: a snapshot
/// taken of another slug or another branch removes nothing.
#[tokio::test]
async fn a_removed_history_snapshot_of_another_slug_or_branch_removes_nothing() {
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let target = linked(&service, "michael/ENG-38-snapshot").await;
    let snapshot = |slug: &str, branch: &str| RemovedWorktree {
        slug: slug.into(),
        branch: branch.into(),
        removed_at: String::new(),
        work: None,
        automations_paused: None,
        extra: serde_json::Map::new(),
    };
    for stale in [
        snapshot("ENG-38-snapshot", "michael/ENG-38-other"),
        snapshot("ENG-38-other", "michael/ENG-38-snapshot"),
    ] {
        let refused = service
            .remove(
                &target,
                RemoveOptions {
                    removed_snapshot: Some(stale),
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await;
        assert!(
            matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("snapshot no longer matches")),
            "{refused:?}"
        );
        assert!(Path::new(&target.path).exists());
    }
}

#[tokio::test]
async fn a_target_resolves_only_to_the_row_with_its_slug_at_its_path() {
    let (scratch, service, _runner, _main, _root) = setup().await;
    let target = linked(&service, "michael/ENG-39-resolve").await;
    assert_eq!(live_row(&service, &target).await.target, target);
    let mut elsewhere = target.clone();
    elsewhere.path = scratch
        .path()
        .join("other root")
        .join(target.slug())
        .to_string_lossy()
        .into_owned();
    let refused = service
        .find_live_target(&elsewhere, &CancellationToken::new())
        .await;
    assert!(
        matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("not a live local worktree")),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_malformed_published_base_proof_removes_nothing() {
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let target = linked(&service, "michael/ENG-43-proof").await;
    let revision = service
        .removal_revision(&target, true, &cancellation)
        .await
        .unwrap();
    let tip = "a".repeat(40);
    for (reference, tip) in [
        ("main", tip.clone()),
        ("refs/heads/main", "a".repeat(39)),
        ("refs/heads/main", "g".repeat(40)),
    ] {
        let mut forged = revision.clone();
        forged.published_base = Some(Box::new((reference.into(), tip)));
        let refused = service
            .remove_with_revision(
                &target,
                RemoveOptions {
                    landed: true,
                    ..RemoveOptions::default()
                },
                &forged,
                &cancellation,
            )
            .await;
        assert!(
            matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("invalid published-base")),
            "{reference}: {refused:?}"
        );
        assert!(Path::new(&target.path).exists());
    }
}
