use super::*;
use crate::service::test_support::*;

#[test]
fn lost_work_hazards_are_recognized_by_their_own_wording() {
    use super::{UNCOMMITTED_HAZARD, is_lost_work_hazard, unpushed_hazard};
    assert_eq!(unpushed_hazard(1), "1 unpushed commit");
    assert_eq!(unpushed_hazard(3), "3 unpushed commits");
    assert!(is_lost_work_hazard(UNCOMMITTED_HAZARD));
    assert!(is_lost_work_hazard(super::IN_PROGRESS_HAZARD));
    assert!(is_lost_work_hazard(&unpushed_hazard(1)));
    assert!(is_lost_work_hazard(&unpushed_hazard(12)));
    assert!(!is_lost_work_hazard(
        "still owes: check: open the page (in staging)"
    ));
    assert!(!is_lost_work_hazard("could not verify pushed state"));
    let branch = super::unpushed_branch_hazard(2, "team/side", "0123456789abcdef");
    assert_eq!(
        branch,
        "2 unpushed commits on branch team/side (0123456789)"
    );
    assert!(is_lost_work_hazard(&branch));
    assert_eq!(
        super::stash_hazard(1, "0123456789abcdef"),
        "1 stash (latest 0123456789)"
    );
    assert!(is_lost_work_hazard(&super::stash_hazard(
        3,
        "0123456789abcdef"
    )));
    assert!(!is_lost_work_hazard(super::UNVERIFIED_CLONE_REFS_HAZARD));
}

#[tokio::test]
async fn dirty_checkout_refuses_removal_without_explicit_force() {
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let cleanup_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = cleanup_ran.clone();
    let service = service.with_before_remove(move |_target, _cancellation| {
        let observed = observed.clone();
        async move {
            observed.store(true, std::sync::atomic::Ordering::SeqCst);
            Vec::new()
        }
    });
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/ENG-9-dirty",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    fs::write(
        Path::new(&created.target.path).join("tracked.txt"),
        "dirty\n",
    )
    .await
    .unwrap();
    assert!(matches!(
        service.remove(&created.target, RemoveOptions::default(), &cancellation).await,
        Err(LifecycleError::Refused(message)) if message.contains("uncommitted")
    ));
    assert!(!cleanup_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert!(Path::new(&created.target.path).exists());
}

/// Commits a stopped rebase already replayed live only on its detached
/// HEAD; a clean, pushed branch mid-rebase must not be removable.
#[tokio::test]
async fn a_stopped_rebase_refuses_removal_without_explicit_force() {
    let (_scratch, service, runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/ENG-10-rebasing",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    let path = Path::new(&created.target.path);
    let git_dir = runner
        .run(
            CommandSpec::new("git")
                .args(["rev-parse", "--absolute-git-dir"])
                .cwd(path),
            &cancellation,
        )
        .await
        .unwrap()
        .stdout_text();
    let clean = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert!(!clean.hazards.iter().any(|h| h == IN_PROGRESS_HAZARD));
    fs::create_dir(Path::new(git_dir.trim()).join("rebase-merge"))
        .await
        .unwrap();
    let rebasing = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert!(rebasing.hazards.iter().any(|h| h == IN_PROGRESS_HAZARD));
    assert!(matches!(
        service.remove(&created.target, RemoveOptions::default(), &cancellation).await,
        Err(LifecycleError::Refused(message)) if message.contains("rebase")
    ));
    assert!(path.exists());
}

#[tokio::test]
async fn committed_but_unpushed_work_refuses_removal() {
    let (_scratch, service, runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/ENG-10-unpushed",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    let path = PathBuf::from(&created.target.path);
    fs::write(path.join("tracked.txt"), "new work\n")
        .await
        .unwrap();
    run(&runner, &path, &["add", "tracked.txt"]).await;
    run(&runner, &path, &["commit", "-m", "unpublished work"]).await;
    assert!(matches!(
        service
            .remove(&created.target, RemoveOptions::default(), &cancellation)
            .await,
        Err(LifecycleError::Refused(message)) if message.contains("unpushed commit")
    ));
    assert!(path.exists());
}

/// Landing evidence covers the pushed head. A commit made after the push
/// exists only locally, so even a confirmed-landed cleanup refuses it.
#[tokio::test]
async fn landed_cleanup_still_refuses_commits_beyond_the_origin_branch() {
    let (scratch, service, runner, main, _root) = setup().await;
    let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let service = service.with_idle_agent_check({
        let busy = busy.clone();
        move |_, _| {
            let busy = busy.load(std::sync::atomic::Ordering::SeqCst);
            async move {
                if busy {
                    Err("an agent is working".to_owned())
                } else {
                    Ok(Box::new(()) as Box<dyn Send>)
                }
            }
        }
    });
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
    run(&runner, &main, &["push", "origin", "main"]).await;
    let created = service
        .create(
            "michael/ENG-11-landed",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    let path = PathBuf::from(&created.target.path);
    fs::write(path.join("tracked.txt"), "merged work\n")
        .await
        .unwrap();
    run(&runner, &path, &["commit", "-am", "merged work"]).await;
    run(&runner, &path, &["push", "origin", "michael/ENG-11-landed"]).await;
    fs::write(path.join("tracked.txt"), "after the merge\n")
        .await
        .unwrap();
    run(&runner, &path, &["commit", "-am", "local only"]).await;
    let candidate = CleanupCandidate {
        target: created.target.clone(),
        landed: true,
    };
    let refused = service
        .cleanup(std::slice::from_ref(&candidate), &cancellation)
        .await;
    assert!(
        matches!(&refused[..], [Err(LifecycleError::Refused(message))] if message.contains("1 unpushed commit")),
        "{refused:?}"
    );
    assert!(path.exists());

    run(&runner, &path, &["push", "origin", "michael/ENG-11-landed"]).await;
    // Cleanup is never a person's decision: a busy agent keeps the row.
    busy.store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = service
        .cleanup(std::slice::from_ref(&candidate), &cancellation)
        .await;
    assert!(
        matches!(&refused[..], [Err(LifecycleError::AgentNotIdle(message))] if message.contains("an agent is working")),
        "{refused:?}"
    );
    assert!(path.exists());
    busy.store(false, std::sync::atomic::Ordering::SeqCst);
    let removed = service.cleanup(&[candidate], &cancellation).await;
    assert!(
        matches!(&removed[..], [Ok(result)] if result.removed),
        "{removed:?}"
    );
    assert!(!path.exists());
}

/// A pull request merged from the pushed head and the branch was rebased
/// onto the newer base afterwards. Its local commits are the base's own
/// and a copy of the pushed work: the refs origin gave show that nothing
/// here exists nowhere else, with or without an advertised base tip.
#[tokio::test]
async fn landed_cleanup_does_not_count_commits_the_published_base_holds_by_patch() {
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
    run(&runner, &main, &["push", "origin", "main"]).await;
    let branch = "michael/ENG-12-rebased";
    let target = linked(&service, branch).await;
    let path = PathBuf::from(&target.path);
    fs::write(path.join("work.txt"), "merged work\n")
        .await
        .unwrap();
    run(&runner, &path, &["add", "work.txt"]).await;
    run(&runner, &path, &["commit", "-m", "merged work"]).await;
    run(&runner, &path, &["push", "origin", branch]).await;
    fs::write(main.join("tracked.txt"), "trunk moved\n")
        .await
        .unwrap();
    run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
    let moved = rev(&runner, &main, "refs/heads/main").await;
    run(&runner, &main, &["merge", "--no-ff", "-m", "merge", branch]).await;
    run(&runner, &main, &["push", "origin", "main"]).await;
    let tip = rev(&runner, &main, "refs/heads/main").await;
    run(&runner, &path, &["rebase", &moved]).await;

    let hazards = |base_tip: Option<String>| {
        let (service, target, cancellation) = (&service, &target, &cancellation);
        async move {
            service
                .removal_hazards_on(target, true, base_tip.as_deref(), cancellation)
                .await
                .unwrap()
        }
    };
    assert!(hazards(None).await.is_empty());
    assert!(hazards(Some(tip.clone())).await.is_empty());
    assert!(hazards(Some("0".repeat(40))).await.is_empty());
    // Without the pushed branch to compare with, only a readable base
    // tip can prove it: a base that cannot be read leaves the count of
    // the branch's own commit (the trunk commit it sits on is origin's).
    let pushed_ref = format!("refs/remotes/origin/{branch}");
    let pushed = rev(&runner, &path, &pushed_ref).await;
    let behind = format!("{pushed}~1");
    run(&runner, &path, &["update-ref", &pushed_ref, &behind]).await;
    assert!(hazards(Some(tip.clone())).await.is_empty());
    assert_eq!(hazards(Some("0".repeat(40))).await, [unpushed_hazard(1)]);
    assert_eq!(hazards(None).await, [unpushed_hazard(1)]);
    run(&runner, &path, &["update-ref", &pushed_ref, &pushed]).await;

    fs::write(path.join("work.txt"), "after the merge\n")
        .await
        .unwrap();
    run(&runner, &path, &["commit", "-am", "local only"]).await;
    assert_eq!(hazards(Some(tip.clone())).await, [unpushed_hazard(1)]);
    run(&runner, &path, &["reset", "-q", "--hard", "HEAD~1"]).await;

    // Removal reads the same hazards under its lock from the witness.
    let mut revision = service
        .removal_revision_on(&target, true, Some(&tip), &cancellation)
        .await
        .unwrap();
    assert!(revision.hazards.is_empty(), "{:?}", revision.hazards);
    revision.published_base = Some(Box::new(("refs/heads/main".into(), tip)));
    let removed = service
        .remove_with_revision(
            &target,
            RemoveOptions {
                landed: true,
                ..RemoveOptions::default()
            },
            &revision,
            &cancellation,
        )
        .await
        .unwrap();
    assert!(removed.removed);
    assert!(!path.exists());
}

/// Matching patches are not the whole proof. A merge commit carries a
/// resolution `git cherry` never looks at: work that exists only here.
/// A copy of the pushed commit is not, whatever the base did with it.
#[tokio::test]
async fn landed_cleanup_counts_an_unpushed_merge_and_a_reapplied_revert() {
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
    run(&runner, &main, &["push", "origin", "main"]).await;
    let branch = "michael/ENG-13-merge";
    let target = linked(&service, branch).await;
    let path = PathBuf::from(&target.path);
    fs::write(path.join("work.txt"), "merged work\n")
        .await
        .unwrap();
    run(&runner, &path, &["add", "work.txt"]).await;
    run(&runner, &path, &["commit", "-m", "merged work"]).await;
    let pushed = rev(&runner, &path, "HEAD").await;
    run(&runner, &path, &["push", "origin", branch]).await;
    fs::write(main.join("tracked.txt"), "trunk moved\n")
        .await
        .unwrap();
    run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
    let moved = rev(&runner, &main, "refs/heads/main").await;
    run(&runner, &main, &["merge", "--no-ff", "-m", "merge", branch]).await;
    run(&runner, &main, &["push", "origin", "main"]).await;
    let merged = rev(&runner, &main, "refs/heads/main").await;
    let hazards = |base_tip: String| {
        let (service, target, cancellation) = (&service, &target, &cancellation);
        async move {
            service
                .removal_hazards_on(target, true, Some(&base_tip), cancellation)
                .await
                .unwrap()
        }
    };

    // A merge of the base whose resolution adds content of its own.
    run(&runner, &path, &["merge", "--no-ff", "--no-commit", &moved]).await;
    fs::write(path.join("work.txt"), "resolved by hand\n")
        .await
        .unwrap();
    run(&runner, &path, &["commit", "-am", "merge trunk"]).await;
    assert_eq!(hazards(merged.clone()).await, [unpushed_hazard(1)]);
    run(&runner, &path, &["reset", "-q", "--hard", &pushed]).await;

    // The base reverts the work; the rebased branch still applies it.
    run(&runner, &main, &["revert", "--no-edit", &pushed]).await;
    run(&runner, &main, &["push", "origin", "main"]).await;
    let reverted = rev(&runner, &main, "refs/heads/main").await;
    run(&runner, &path, &["rebase", &moved]).await;
    assert!(hazards(merged).await.is_empty());
    // The base reverted the work, but origin's branch still holds the
    // commit this one copies, so removing the checkout loses nothing.
    assert!(hazards(reverted.clone()).await.is_empty());
    // With the pushed branch behind, the base is all there is to compare
    // with, and a base that reverted the patch does not hold it.
    let pushed_ref = format!("refs/remotes/origin/{branch}");
    let behind = format!("{pushed}~1");
    run(&runner, &path, &["update-ref", &pushed_ref, &behind]).await;
    assert_eq!(hazards(reverted).await, [unpushed_hazard(1)]);
}

/// A branch pushed with one commit of its own and rebased onto a trunk
/// that moved three commits is one commit from what origin has. The
/// other three are origin's trunk: removal loses only the one.
#[tokio::test]
async fn unpushed_count_leaves_out_the_commits_a_rebase_brought_from_the_base() {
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
    run(&runner, &main, &["push", "origin", "main"]).await;
    let branch = "michael/ENG-14-rebased";
    let target = linked(&service, branch).await;
    let path = PathBuf::from(&target.path);
    fs::write(path.join("work.txt"), "own work\n")
        .await
        .unwrap();
    run(&runner, &path, &["add", "work.txt"]).await;
    run(&runner, &path, &["commit", "-m", "own work"]).await;
    run(&runner, &path, &["push", "origin", branch]).await;
    for n in 0..3 {
        fs::write(main.join("tracked.txt"), format!("trunk {n}\n"))
            .await
            .unwrap();
        run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
    }
    run(&runner, &main, &["push", "origin", "main"]).await;
    run(&runner, &path, &["rebase", "refs/remotes/origin/main"]).await;
    let hazards = || async {
        service
            .removal_hazards_on(&target, false, None, &cancellation)
            .await
            .unwrap()
    };
    assert_eq!(hazards().await, [unpushed_hazard(1)]);
    // Trunk commits origin does not have yet still count: only origin's
    // refs vouch for a commit.
    fs::write(main.join("tracked.txt"), "local trunk\n")
        .await
        .unwrap();
    run(&runner, &main, &["commit", "-am", "local trunk"]).await;
    run(&runner, &path, &["rebase", "refs/heads/main"]).await;
    assert_eq!(hazards().await, [unpushed_hazard(2)]);
    // Once that is all pushed there is nothing to lose.
    run(&runner, &main, &["push", "origin", "main"]).await;
    run(&runner, &path, &["push", "--force", "origin", branch]).await;
    assert!(hazards().await.is_empty());
}

/// Nothing pushed: a parent with two commits only this machine has and
/// a child stacked on it with one of its own. Removing the child loses
/// what origin has nowhere, all three; a branch straight on the trunk
/// loses its own one.
#[tokio::test]
async fn a_never_pushed_branch_counts_what_no_origin_ref_reaches() {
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
    run(&runner, &main, &["push", "origin", "main"]).await;
    let commit = |path: PathBuf, text: &'static str| {
        let runner = &runner;
        async move {
            fs::write(path.join("work.txt"), text).await.unwrap();
            run(runner, &path, &["add", "work.txt"]).await;
            run(runner, &path, &["commit", "-m", text]).await;
        }
    };
    let hazards = |target: WorktreeTarget| {
        let (service, cancellation) = (&service, &cancellation);
        async move {
            service
                .removal_hazards_on(&target, false, None, cancellation)
                .await
                .unwrap()
        }
    };
    let parent_branch = "michael/ENG-15-parent";
    let parent = linked(&service, parent_branch).await;
    commit(PathBuf::from(&parent.path), "parent one\n").await;
    commit(PathBuf::from(&parent.path), "parent two\n").await;
    let child = service
        .create(
            "michael/ENG-16-child",
            CreateOptions {
                base: Some(format!("refs/heads/{parent_branch}")),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap()
        .target;
    commit(PathBuf::from(&child.path), "child\n").await;
    assert_eq!(hazards(child.clone()).await, [unpushed_hazard(3)]);
    assert_eq!(hazards(parent.clone()).await, [unpushed_hazard(2)]);
    // Once the parent is on origin, only the child's own commit is.
    run(
        &runner,
        Path::new(&parent.path),
        &["push", "origin", parent_branch],
    )
    .await;
    assert_eq!(hazards(child).await, [unpushed_hazard(1)]);

    let trunk = linked(&service, "michael/ENG-17-trunk").await;
    commit(PathBuf::from(&trunk.path), "own\n").await;
    assert_eq!(hazards(trunk).await, [unpushed_hazard(1)]);
}

/// Commit `content` to `tracked.txt` on a new branch `branch`, then
/// return to `back`, leaving HEAD with nothing unpushed.
async fn commit_on_side_branch(
    runner: &ProcessRunner,
    path: &Path,
    branch: &str,
    content: &str,
    back: &str,
) {
    run(runner, path, &["switch", "-c", branch]).await;
    fs::write(path.join("tracked.txt"), content).await.unwrap();
    run(runner, path, &["commit", "-am", "side work"]).await;
    run(runner, path, &["switch", back]).await;
}

#[tokio::test]
async fn clone_removal_refuses_commits_held_only_by_another_local_branch() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let cancellation = CancellationToken::new();
    let target = retired_clone_fixture(&runner, &main, &root, "side-work").await;
    let path = PathBuf::from(&target.path);
    commit_on_side_branch(&runner, &path, "experiment", "only here\n", "side-work").await;
    let tip = String::from_utf8(run(&runner, &path, &["rev-parse", "experiment"]).await)
        .unwrap()
        .trim()
        .to_owned();

    let hazards = service
        .removal_hazards(&target, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(
        hazards,
        [format!(
            "1 unpushed commit on branch experiment ({})",
            &tip[..10]
        )]
    );
    assert!(is_lost_work_hazard(&hazards[0]));
    // Landing proof covers the row's own branch, never its siblings.
    for landed in [false, true] {
        let result = service
            .remove(
                &target,
                RemoveOptions {
                    landed,
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await;
        assert!(
            matches!(result, Err(LifecycleError::Refused(ref message))
                if message.contains("unpushed commit on branch experiment")),
            "{result:?}"
        );
    }
    assert_eq!(
        String::from_utf8(run(&runner, &path, &["rev-parse", "experiment"]).await)
            .unwrap()
            .trim(),
        tip
    );

    // Once origin carries the commits the clone holds nothing alone.
    run(
        &runner,
        &path,
        &["update-ref", "refs/remotes/origin/experiment", "experiment"],
    )
    .await;
    // A branch origin has may carry a pull request: one more thing to
    // know before the clone can go.
    let pending = service
        .remove(&target, RemoveOptions::default(), &cancellation)
        .await;
    assert!(
        matches!(pending, Err(LifecycleError::Refused(ref message))
            if message.contains(&wt_core::unknown_pr_hazard("experiment"))),
        "{pending:?}"
    );
    let location = service.config.state.clone();
    Store::open(location.path, location.identity)
        .unwrap()
        .record_other_branches(
            target.slug(),
            None,
            &[wt_core::OtherBranch {
                branch: "experiment".into(),
                state: wt_core::OtherPrState::None,
                checked_at_ms: Some(now_ms()),
                ..wt_core::OtherBranch::default()
            }],
        )
        .unwrap();
    service
        .remove(&target, RemoveOptions::default(), &cancellation)
        .await
        .unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn clone_removal_ignores_only_its_own_branch_restack_backups() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let cancellation = CancellationToken::new();
    let target = retired_clone_fixture(&runner, &main, &root, "restacked").await;
    let path = PathBuf::from(&target.path);
    for backup in [
        "backup/restack-1700000000000-restacked",
        "backup/stack-sync-2026-10-01T120000000Z-restacked",
    ] {
        commit_on_side_branch(&runner, &path, backup, "before the restack\n", "restacked").await;
    }
    assert_eq!(
        service
            .removal_hazards(&target, false, &cancellation)
            .await
            .unwrap(),
        Vec::<String>::new()
    );

    for foreign in ["backup/restack-1700000000000-sibling", "backup/restacked"] {
        commit_on_side_branch(&runner, &path, foreign, "someone else's\n", "restacked").await;
        let result = service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await;
        let expected = format!("1 unpushed commit on branch {foreign} ");
        assert!(
            matches!(result, Err(LifecycleError::Refused(ref message)) if message.contains(&expected)),
            "{result:?}"
        );
        assert!(path.exists());
        run(&runner, &path, &["branch", "-D", foreign]).await;
    }

    service
        .remove(&target, RemoveOptions::default(), &cancellation)
        .await
        .unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn clone_removal_refuses_a_stash_held_only_by_the_clone() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let cancellation = CancellationToken::new();
    let target = retired_clone_fixture(&runner, &main, &root, "stashed").await;
    let path = PathBuf::from(&target.path);
    fs::write(path.join("tracked.txt"), "shelved\n")
        .await
        .unwrap();
    run(&runner, &path, &["stash"]).await;
    let stash = rev(&runner, &path, "refs/stash").await;

    let result = service
        .remove(&target, RemoveOptions::default(), &cancellation)
        .await;
    let expected = format!("1 stash (latest {})", &stash[..10]);
    assert!(
        matches!(result, Err(LifecycleError::Refused(ref message)) if message.contains(&expected)),
        "{result:?}"
    );
    assert_eq!(rev(&runner, &path, "refs/stash").await, stash);
}

/// A Rift clone starts as a copy of the main clone's refs. What the main
/// clone still holds is not lost with the copy; what it dropped is.
#[tokio::test]
async fn clone_removal_allows_refs_the_main_clone_still_holds() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let cancellation = CancellationToken::new();
    commit_on_side_branch(&runner, &main, "shared", "main-local work\n", "main").await;
    fs::write(main.join("tracked.txt"), "main stash\n")
        .await
        .unwrap();
    run(&runner, &main, &["stash"]).await;
    let target = retired_clone_fixture(&runner, &main, &root, "copied").await;
    let path = PathBuf::from(&target.path);
    // `git clone` turns the source's branches into remote-tracking refs;
    // a Rift copy keeps them as local branches with no such ref.
    run(&runner, &path, &["branch", "shared", "origin/shared"]).await;
    run(
        &runner,
        &path,
        &["update-ref", "-d", "refs/remotes/origin/shared"],
    )
    .await;
    run(&runner, &path, &["fetch", "origin", "refs/stash"]).await;
    run(&runner, &path, &["stash", "store", "FETCH_HEAD"]).await;
    assert_eq!(
        service
            .removal_hazards(&target, false, &cancellation)
            .await
            .unwrap(),
        Vec::<String>::new()
    );

    // The main clone moving on keeps the copies: its branch still
    // contains the copied tip, and its stash list still has the entry.
    run(&runner, &main, &["switch", "shared"]).await;
    fs::write(main.join("tracked.txt"), "later\n")
        .await
        .unwrap();
    run(&runner, &main, &["commit", "-am", "later main-local work"]).await;
    fs::write(main.join("tracked.txt"), "newer main stash\n")
        .await
        .unwrap();
    run(&runner, &main, &["stash"]).await;
    run(&runner, &main, &["switch", "main"]).await;
    assert_eq!(
        service
            .removal_hazards(&target, false, &cancellation)
            .await
            .unwrap(),
        Vec::<String>::new()
    );

    // Dropped from the main clone, the copies are the only ones left.
    run(&runner, &main, &["branch", "-D", "shared"]).await;
    run(&runner, &main, &["stash", "clear"]).await;
    let hazards = service
        .removal_hazards(&target, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(
        hazards,
        [
            format!(
                "1 unpushed commit on branch shared ({})",
                &rev(&runner, &path, "shared").await[..10]
            ),
            format!(
                "1 stash (latest {})",
                &rev(&runner, &path, "refs/stash").await[..10]
            ),
        ]
    );
    assert!(matches!(
        service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await,
        Err(LifecycleError::Refused(_))
    ));
    assert!(path.exists());
}

#[tokio::test]
async fn clone_removal_refuses_when_other_branches_cannot_be_read() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let cancellation = CancellationToken::new();
    let target = retired_clone_fixture(&runner, &main, &root, "unreadable").await;
    let path = PathBuf::from(&target.path);
    fs::write(
        path.join(".git/refs/heads/broken"),
        "1111111111111111111111111111111111111111\n",
    )
    .await
    .unwrap();
    let result = service
        .remove(&target, RemoveOptions::default(), &cancellation)
        .await;
    assert!(
        matches!(result, Err(LifecycleError::Refused(ref message))
            if message.contains(UNVERIFIED_CLONE_REFS_HAZARD)),
        "{result:?}"
    );
    assert!(path.exists());
}

/// A branch a linked worktree was switched to survives its removal in
/// the main clone, but nothing would show its commits again: they hold
/// the worktree until they are pushed or the branch is gone. A branch
/// the worktree was never on is no concern of its.
#[tokio::test]
async fn linked_worktree_removal_holds_for_unpushed_branches_it_was_on() {
    let (_scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/ENG-11-linked",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    let path = PathBuf::from(&created.target.path);
    commit_on_side_branch(
        &runner,
        &path,
        "elsewhere",
        "kept by the main clone\n",
        "michael/ENG-11-linked",
    )
    .await;
    run(&runner, &main, &["branch", "never-here", "elsewhere"]).await;
    let tip = rev(&runner, &main, "elsewhere").await;
    let refused = service
        .remove(&created.target, RemoveOptions::default(), &cancellation)
        .await;
    assert!(
        matches!(&refused, Err(LifecycleError::Refused(message))
            if message.contains("1 unpushed commit on branch elsewhere")
                && !message.contains("never-here")),
        "{refused:?}"
    );
    assert!(path.exists());
    run(&runner, &main, &["branch", "-D", "elsewhere"]).await;
    service
        .remove(&created.target, RemoveOptions::default(), &cancellation)
        .await
        .unwrap();
    assert!(!path.exists());
    assert_eq!(rev(&runner, &main, "never-here").await, tip);
}

/// Another branch the worktree was on, pushed to origin: an open pull
/// request on it, or no recent answer either way, keeps the worktree.
#[tokio::test]
async fn removal_holds_while_another_branch_of_the_worktree_may_have_an_open_pr() {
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
    run(&runner, &main, &["push", "origin", "main"]).await;
    let target = linked(&service, "michael/ENG-13-stop").await;
    let path = PathBuf::from(&target.path);
    run(
        &runner,
        &path,
        &["push", "-q", "origin", "michael/ENG-13-stop"],
    )
    .await;
    commit_on_side_branch(
        &runner,
        &path,
        "michael/ENG-13-retire",
        "the follow-up\n",
        "michael/ENG-13-stop",
    )
    .await;
    run(
        &runner,
        &path,
        &["push", "-q", "origin", "michael/ENG-13-retire"],
    )
    .await;
    let state = service
        .read_slug_state("ENG-13-stop", &cancellation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state["branch"], "michael/ENG-13-stop");
    let hazards = || async {
        service
            .removal_hazards(&target, false, &cancellation)
            .await
            .unwrap()
    };
    let answer = |state: wt_core::OtherPrState, number: Option<u64>, age_ms: i64| {
        let other = wt_core::OtherBranch {
            branch: "michael/ENG-13-retire".into(),
            number,
            state,
            draft: true,
            checked_at_ms: Some(now_ms() - age_ms),
        };
        let location = service.config.state.clone();
        let mut store = Store::open(location.path, location.identity).unwrap();
        store
            .record_other_branches("ENG-13-stop", None, &[other])
            .unwrap();
    };

    // Nothing has asked GitHub yet: unknown is not safety.
    assert_eq!(
        hazards().await,
        [wt_core::unknown_pr_hazard("michael/ENG-13-retire")]
    );
    // "No open pull request" is an answer only while it is recent.
    answer(
        wt_core::OtherPrState::Closed,
        Some(77),
        wt_core::PR_VERDICT_FRESH_MS + 5 * 60 * 1000,
    );
    assert_eq!(
        hazards().await,
        [wt_core::unknown_pr_hazard("michael/ENG-13-retire")]
    );
    answer(wt_core::OtherPrState::Open, Some(77), 0);
    let open = hazards().await;
    assert_eq!(
        open,
        [
            "holds open PR #77 on michael/ENG-13-retire: give it its own worktree with wt new michael/ENG-13-retire"
        ]
    );
    let refused = service
        .remove(&target, RemoveOptions::default(), &cancellation)
        .await;
    assert!(
        matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("holds open PR #77")),
        "{refused:?}"
    );
    // Checked out here, the branch cannot move until the worktree lets go.
    run(&runner, &path, &["switch", "-q", "michael/ENG-13-retire"]).await;
    assert!(
        hazards().await[0].contains("run git switch michael/ENG-13-stop here, then"),
        "{:?}",
        hazards().await
    );
    run(&runner, &path, &["switch", "-q", "michael/ENG-13-stop"]).await;
    // An older observation never replaces the newer answer.
    answer(wt_core::OtherPrState::None, None, 60 * 1000);
    assert_eq!(hazards().await, open);

    // A branch deleted here has nothing for wt new to adopt.
    run(
        &runner,
        &path,
        &["branch", "-q", "-D", "michael/ENG-13-retire"],
    )
    .await;
    run(
        &runner,
        &path,
        &["push", "-q", "origin", "--delete", "michael/ENG-13-retire"],
    )
    .await;
    assert_eq!(
        hazards().await,
        [
            "holds open PR #77 on michael/ENG-13-retire, a branch that is gone here: merge or close the PR, or retry once GitHub answers"
        ]
    );
    answer(wt_core::OtherPrState::Closed, Some(77), 0);
    assert!(hazards().await.is_empty());
    answer(wt_core::OtherPrState::Merged, Some(77), 0);
    service
        .remove(&target, RemoveOptions::default(), &cancellation)
        .await
        .unwrap();
    assert!(!path.exists());
}

/// The reflog names commits and tags as it names branches, and a branch
/// can be named like either. Only an existing ref tells them apart.
#[tokio::test]
async fn a_reflog_name_is_a_branch_only_while_a_ref_has_it() {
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
    run(&runner, &main, &["push", "origin", "main"]).await;
    let target = linked(&service, "michael/ENG-14-names").await;
    let path = PathBuf::from(&target.path);
    run(
        &runner,
        &path,
        &["push", "-q", "origin", "michael/ENG-14-names"],
    )
    .await;
    let head = rev(&runner, &path, "HEAD").await;
    run(&runner, &path, &["tag", "v9.9.9"]).await;
    for detached in ["v9.9.9", head.as_str()] {
        run(&runner, &path, &["checkout", "-q", detached]).await;
        run(&runner, &path, &["switch", "-q", "michael/ENG-14-names"]).await;
    }
    let hazards = || async {
        service
            .removal_hazards(&target, false, &cancellation)
            .await
            .unwrap()
    };
    assert!(hazards().await.is_empty(), "{:?}", hazards().await);

    for branch in ["deadbeef", "release@2"] {
        run(&runner, &path, &["switch", "-q", "-c", branch]).await;
        run(&runner, &path, &["push", "-q", "origin", branch]).await;
        run(&runner, &path, &["switch", "-q", "michael/ENG-14-names"]).await;
    }
    assert_eq!(
        hazards().await,
        [
            wt_core::unknown_pr_hazard("deadbeef"),
            wt_core::unknown_pr_hazard("release@2")
        ]
    );
}

#[tokio::test]
async fn a_pending_wake_keeps_its_worktree_until_removal_is_forced() {
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let mut targets = Vec::new();
    for branch in ["michael/later", "michael/lost"] {
        let created = service
            .create(
                branch,
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        targets.push(created.target);
    }
    let watch = |slug: &'static str, then: wt_core::watch::WatchActions| {
        service.mutate_store(&cancellation, move |store| {
            let clock = wt_core::watch::LocalClock {
                now_ms: 0,
                utc_offset_minutes: 0,
            };
            let new = wt_store::NewWatch {
                slug: slug.into(),
                by: slug.into(),
                utc_offset_minutes: 0,
                when: vec![wt_core::watch::parse("production", clock).unwrap()],
                then,
                before_release: false,
            };
            store.add_watch(new, now_ms()).map(|added| added.unwrap())
        })
    };
    let wakes = |hazards: &[String]| -> Vec<String> {
        hazards
            .iter()
            .filter(|hazard| hazard.starts_with(wt_core::OWED_HAZARD))
            .cloned()
            .collect()
    };
    let later = &targets[0];
    // Telling the person outlives the worktree, so it holds nothing back.
    watch(
        "later",
        wt_core::watch::WatchActions {
            notify: Some(String::new()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for landed in [false, true] {
        let hazards = service
            .removal_hazards(later, landed, &cancellation)
            .await
            .unwrap();
        assert_eq!(wakes(&hazards), [] as [String; 0]);
    }
    watch(
        "later",
        wt_core::watch::WatchActions {
            wake: Some("Run the smoke test.\nThen report.".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let hazard = "still owes: Run the smoke test. (when in production)";
    for landed in [false, true] {
        let hazards = service
            .removal_hazards(later, landed, &cancellation)
            .await
            .unwrap();
        assert_eq!(wakes(&hazards), [hazard]);
        let kept = service
            .remove(
                later,
                RemoveOptions {
                    landed,
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await;
        assert!(
            matches!(&kept, Err(LifecycleError::Refused(message)) if message.contains(hazard)),
            "{kept:?}"
        );
    }
    let forced = RemoveOptions {
        force: true,
        ..RemoveOptions::default()
    };
    let removed = service.remove(later, forced, &cancellation).await.unwrap();
    assert!(removed.removed);

    // A checkout that is already gone still owes its session the wake.
    let lost = &targets[1];
    watch(
        "lost",
        wt_core::watch::WatchActions {
            wake: Some("Report.".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    fs::remove_dir_all(&lost.path).await.unwrap();
    let revision = service
        .removal_revision(lost, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(
        revision.hazards,
        [
            MISSING_CHECKOUT_HAZARD,
            "still owes: Report. (when in production)"
        ]
    );
    let unforced = service
        .remove_with_revision(lost, RemoveOptions::default(), &revision, &cancellation)
        .await;
    assert!(
        matches!(&unforced, Err(LifecycleError::Refused(message)) if message.contains("still owes: Report.")),
        "{unforced:?}"
    );
}

#[tokio::test]
async fn missing_checkout_removal_keeps_owed_verification_as_a_hazard() {
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/owed",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    service
        .mutate_store(&cancellation, |store| {
            store
                .set_slug_work_status("owed", Some(&owed_verification()))
                .map(|_| ())
        })
        .await
        .unwrap();
    fs::remove_dir_all(&created.target.path).await.unwrap();

    let revision = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    const OWED: &str = "still owes: check: verify prod (in staging)";
    assert_eq!(revision.hazards, [MISSING_CHECKOUT_HAZARD, OWED]);
    let unforced = service
        .remove_with_revision(
            &created.target,
            RemoveOptions::default(),
            &revision,
            &cancellation,
        )
        .await;
    assert!(
        matches!(&unforced, Err(LifecycleError::Refused(message)) if message.contains(OWED)),
        "{unforced:?}"
    );

    // A warning made before the obligation existed does not cover it.
    let mut stale = revision.clone();
    stale.hazards = vec![MISSING_CHECKOUT_HAZARD.into()];
    let forced = RemoveOptions {
        force: true,
        ..RemoveOptions::default()
    };
    assert!(matches!(
        service
            .remove_with_revision(&created.target, forced.clone(), &stale, &cancellation)
            .await,
        Err(LifecycleError::Refused(message)) if message.contains("changed")
    ));
    let result = service
        .remove_with_revision(&created.target, forced, &revision, &cancellation)
        .await
        .unwrap();
    assert!(result.removed);
}

async fn with_bare_origin(runner: &ProcessRunner, scratch: &Path, main: &Path) {
    let remote = scratch.join("origin.git");
    run(
        runner,
        scratch,
        &["init", "--bare", remote.to_str().unwrap()],
    )
    .await;
    run(
        runner,
        main,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    )
    .await;
    run(runner, main, &["push", "-q", "origin", "main"]).await;
}

/// The branch wt made the worktree for keeps it while it holds commits
/// nothing else has, even with the checkout switched to another branch.
#[tokio::test]
async fn removal_holds_for_unpushed_work_on_the_recorded_branch_the_checkout_left() {
    let (_scratch, service, runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let own = "michael/ENG-44-recorded";
    let target = linked(&service, own).await;
    let path = PathBuf::from(&target.path);
    fs::write(path.join("tracked.txt"), "recorded work\n")
        .await
        .unwrap();
    run(&runner, &path, &["commit", "-qam", "recorded work"]).await;
    run(
        &runner,
        &path,
        &["switch", "-q", "-c", "michael/ENG-44-other", "main"],
    )
    .await;
    let mut moved = target.clone();
    moved.branch = "michael/ENG-44-other".into();
    let hazards = service
        .removal_hazards(&moved, false, &cancellation)
        .await
        .unwrap();
    assert!(
        hazards
            .iter()
            .any(|hazard| hazard.starts_with(&format!("1 unpushed commit on branch {own}"))),
        "{hazards:?}"
    );
}

/// An open pull request on a branch only this clone has: `wt new` can
/// still adopt it, so the hazard says how rather than that it is gone.
#[tokio::test]
async fn an_open_pr_on_a_branch_only_this_clone_has_can_still_be_adopted() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    with_bare_origin(&runner, scratch.path(), &main).await;
    let own = "michael/ENG-46-adopt";
    let target = linked(&service, own).await;
    let path = PathBuf::from(&target.path);
    run(
        &runner,
        &path,
        &["switch", "-q", "-c", "michael/ENG-46-local"],
    )
    .await;
    run(&runner, &path, &["switch", "-q", own]).await;
    let open = wt_core::OtherBranch {
        branch: "michael/ENG-46-local".into(),
        number: Some(78),
        state: wt_core::OtherPrState::Open,
        draft: false,
        checked_at_ms: Some(now_ms()),
    };
    let slug = target.slug().to_owned();
    service
        .mutate_store(&cancellation, move |store| {
            store.record_other_branches(&slug, None, std::slice::from_ref(&open))
        })
        .await
        .unwrap();
    assert_eq!(
        service
            .removal_hazards(&target, false, &cancellation)
            .await
            .unwrap(),
        [wt_core::open_pr_hazard(
            "michael/ENG-46-local",
            Some(78),
            None,
            true
        )]
    );
}

/// A Rift clone's stash is kept by the main clone only when the main
/// clone has that same stash, not merely some stash.
#[tokio::test]
async fn clone_removal_refuses_its_stash_although_the_main_clone_has_another() {
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let cancellation = CancellationToken::new();
    fs::write(main.join("tracked.txt"), "main clone shelved\n")
        .await
        .unwrap();
    run(&runner, &main, &["stash"]).await;
    let target = retired_clone_fixture(&runner, &main, &root, "stashed-both").await;
    let path = PathBuf::from(&target.path);
    fs::write(path.join("tracked.txt"), "clone shelved\n")
        .await
        .unwrap();
    run(&runner, &path, &["stash"]).await;
    let stash = rev(&runner, &path, "refs/stash").await;
    assert_ne!(stash, rev(&runner, &main, "refs/stash").await);

    let result = service
        .remove(&target, RemoveOptions::default(), &cancellation)
        .await;
    let expected = format!("1 stash (latest {})", &stash[..10]);
    assert!(
        matches!(result, Err(LifecycleError::Refused(ref message)) if message.contains(&expected)),
        "{result:?}"
    );
    assert!(path.exists());
}

/// Only a prunable linked worktree whose directory is gone is missing;
/// a registration Git calls prunable while its directory exists is not.
#[tokio::test]
async fn a_checkout_is_missing_only_when_git_and_the_filesystem_agree() {
    let (scratch, service, _runner, _main, _root) = setup().await;
    let target = linked(&service, "michael/ENG-47-missing").await;
    let row = live_row(&service, &target).await;
    assert!(!checkout_missing(&row).await);
    let prunable = WorktreeRecord {
        prunable: true,
        ..row.clone()
    };
    assert!(!checkout_missing(&prunable).await);
    let mut gone = prunable.clone();
    gone.target.path = scratch.path().join("gone").to_string_lossy().into_owned();
    assert!(checkout_missing(&gone).await);
    let not_prunable = WorktreeRecord {
        prunable: false,
        ..gone.clone()
    };
    assert!(!checkout_missing(&not_prunable).await);
    let main = WorktreeRecord {
        is_main: true,
        ..gone
    };
    assert!(!checkout_missing(&main).await);
}

#[test]
fn only_a_counted_unpushed_commit_or_stash_line_is_lost_work() {
    for not_lost in [
        "2 open threads",
        "some unpushed commits",
        "many stashes (latest 0123456789)",
        "x unpushed commit on branch side",
    ] {
        assert!(!is_lost_work_hazard(not_lost), "{not_lost}");
    }
}

/// Names in the reflog are branches only while a local or origin ref
/// has them; one another worktree has checked out is that worktree's.
#[cfg(unix)]
#[tokio::test]
async fn other_branch_names_keep_only_real_branches_no_other_worktree_holds() {
    let (scratch, service, runner, main, root) = setup().await;
    let cancellation = CancellationToken::new();
    with_bare_origin(&runner, scratch.path(), &main).await;
    let own = "michael/ENG-40-names";
    let target = linked(&service, own).await;
    let path = PathBuf::from(&target.path);
    run(&runner, &path, &["tag", "v1"]).await;
    let head = rev(&runner, &path, "HEAD").await;
    for detached in ["v1", head.as_str()] {
        run(&runner, &path, &["checkout", "-q", detached]).await;
        run(&runner, &path, &["switch", "-q", own]).await;
    }
    for branch in ["side", "pushed-only", "elsewhere", "gone"] {
        run(&runner, &path, &["switch", "-q", "-c", branch]).await;
        run(&runner, &path, &["switch", "-q", own]).await;
    }
    run(&runner, &path, &["push", "-q", "origin", "pushed-only"]).await;
    run(
        &runner,
        &path,
        &["branch", "-q", "-D", "pushed-only", "gone"],
    )
    .await;
    run(
        &runner,
        &main,
        &[
            "worktree",
            "add",
            "-q",
            root.join("holder").to_str().unwrap(),
            "elsewhere",
        ],
    )
    .await;
    let row = live_row(&service, &target).await;
    let (names, readable) = service
        .other_branch_names(&row, None, &cancellation)
        .await
        .unwrap();
    assert_eq!(
        names.into_iter().collect::<Vec<_>>(),
        ["pushed-only", "side"]
    );
    assert!(readable);

    // Refs that cannot be listed prove nothing, and say so.
    let pointer = path.join(".git");
    let saved = fs::read(&pointer).await.unwrap();
    fs::write(&pointer, "gitdir: /nonexistent/wt-fixture\n")
        .await
        .unwrap();
    let unlisted = service.other_branch_names(&row, None, &cancellation).await;
    fs::write(&pointer, saved).await.unwrap();
    assert!(!unlisted.unwrap().1);
}

/// A reflog that is absent says the checkout was on nothing else; one
/// that exists and cannot be read says nothing.
#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_reflog_is_not_an_empty_one() {
    let (scratch, service, _runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let target = linked(&service, "michael/ENG-41-reflog").await;
    let row = live_row(&service, &target).await;
    let absent = scratch.path().join("no reflog");
    fs::create_dir_all(&absent).await.unwrap();
    let broken = scratch.path().join("broken reflog");
    fs::create_dir_all(broken.join("logs/HEAD")).await.unwrap();
    let readable = |git_dir: PathBuf| {
        let row = WorktreeRecord {
            git_dir: Some(git_dir),
            ..row.clone()
        };
        let (service, cancellation) = (&service, &cancellation);
        async move {
            service
                .other_branch_names(&row, None, cancellation)
                .await
                .unwrap()
                .1
        }
    };
    assert!(readable(absent).await);
    assert!(!readable(broken).await);
}

/// A checkout that is gone keeps the branches recorded for it in the
/// main clone, and a pull request may be open on one of them.
#[tokio::test]
async fn a_missing_checkout_still_holds_for_its_other_branches() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    with_bare_origin(&runner, scratch.path(), &main).await;
    let own = "michael/ENG-42-missing";
    let target = linked(&service, own).await;
    let path = PathBuf::from(&target.path);
    run(&runner, &path, &["switch", "-q", "-c", "side"]).await;
    run(&runner, &path, &["push", "-q", "origin", "side"]).await;
    run(&runner, &path, &["switch", "-q", own]).await;
    let side = wt_core::OtherBranch {
        branch: "side".into(),
        ..wt_core::OtherBranch::default()
    };
    let slug = target.slug().to_owned();
    service
        .mutate_store(&cancellation, move |store| {
            store.record_other_branches(&slug, Some(own), std::slice::from_ref(&side))
        })
        .await
        .unwrap();
    fs::remove_dir_all(&path).await.unwrap();
    let revision = service
        .removal_revision(&target, false, &cancellation)
        .await
        .unwrap();
    assert!(
        revision
            .hazards
            .contains(&wt_core::unknown_pr_hazard("side")),
        "{:?}",
        revision.hazards
    );
}

/// Git keeps a missing checkout's registration, reflog included, in the
/// main clone until the removal prunes it, so a branch only that reflog
/// names is still one this worktree used.
#[tokio::test]
async fn a_missing_checkout_still_reads_its_reflog_for_other_branches() {
    let (scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    with_bare_origin(&runner, scratch.path(), &main).await;
    let own = "michael/ENG-44-reflog";
    let target = linked(&service, own).await;
    let path = PathBuf::from(&target.path);
    run(&runner, &path, &["switch", "-q", "-c", "side"]).await;
    run(&runner, &path, &["push", "-q", "origin", "side"]).await;
    run(&runner, &path, &["switch", "-q", own]).await;
    fs::remove_dir_all(&path).await.unwrap();
    let revision = service
        .removal_revision(&target, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(
        revision.hazards,
        [
            MISSING_CHECKOUT_HAZARD.to_owned(),
            wt_core::unknown_pr_hazard("side")
        ]
    );

    // A registration that cannot be found is not one with no history.
    let mut row = live_row(&service, &target).await;
    assert!(row.git_dir.is_none());
    row.target.path = scratch
        .path()
        .join("never registered")
        .display()
        .to_string();
    assert!(
        !service
            .other_branch_names(&row, None, &cancellation)
            .await
            .unwrap()
            .1
    );
}
