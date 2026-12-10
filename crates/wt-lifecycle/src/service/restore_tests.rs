use super::*;
use crate::service::test_support::*;

#[tokio::test]
async fn restoring_an_existing_branch_keeps_its_fork_base_and_owed_verification() {
    let (_scratch, service, runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let options = || CreateOptions {
        base: Some("refs/heads/michael/parent".into()),
        fetch_origin: false,
        run_install: false,
    };
    run(&runner, &main, &["branch", "michael/parent", "main"]).await;
    let created = service
        .create("michael/child", options(), &cancellation)
        .await
        .unwrap();
    let before = service
        .read_slug_state("child", &cancellation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before["baseBranch"], "michael/parent");
    assert!(before["baseSha"].as_str().is_some());
    service
        .mutate_store(&cancellation, |store| {
            store
                .set_slug_work_status("child", Some(&owed_verification()))
                .map(|_| ())
        })
        .await
        .unwrap();
    // The branch survives removal, as it does on origin after a pushed
    // worktree is removed, so the restore checks out an existing branch.
    service
        .remove(
            &created.target,
            RemoveOptions {
                force: true,
                delete_branch: false,
                ..RemoveOptions::default()
            },
            &cancellation,
        )
        .await
        .unwrap();
    let history = service
        .mutate_store(&cancellation, |store| store.read_removed_worktrees())
        .await
        .unwrap();
    service
        .create_from_removed(
            "child",
            "michael/child",
            &history[0].removed_at,
            options(),
            &cancellation,
        )
        .await
        .unwrap();
    let after = service
        .read_slug_state("child", &cancellation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after["baseBranch"], before["baseBranch"]);
    assert_eq!(after["baseSha"], before["baseSha"]);
    assert_eq!(after["work"]["verifyAfterMerge"], "verify prod");
}

#[tokio::test]
async fn restoring_brings_back_what_the_removed_row_still_owes_and_nothing_it_closed() {
    use wt_core::VerifyStage::{Production, Staging};
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let options = || CreateOptions {
        base: Some("refs/heads/main".into()),
        fetch_origin: false,
        run_install: false,
    };
    let created = service
        .create("michael/owing", options(), &cancellation)
        .await
        .unwrap();
    let step = service
        .mutate_store(&cancellation, |store| {
            let owed = owed_verification().with_check(Production, "watch prod");
            store.set_slug_work_status("owing", Some(&owed))?;
            let clock = wt_core::watch::LocalClock {
                now_ms: 0,
                utc_offset_minutes: 0,
            };
            let new = wt_store::NewWatch {
                slug: "owing".into(),
                by: "owing".into(),
                utc_offset_minutes: 0,
                when: vec![wt_core::watch::parse("staging", clock).unwrap()],
                then: wt_core::watch::WatchActions {
                    wake: Some("Open the follow-up PR.".into()),
                    ..Default::default()
                },
                before_release: false,
            };
            let id = store.add_watch(new, now_ms())?.unwrap().id;
            store.complete_wake(&id, wt_core::OwnerLanding::Landed, false, now_ms())?;
            Ok(id)
        })
        .await
        .unwrap();
    // Everything it owes holds the worktree, landed or not.
    let hazards = service
        .removal_hazards(&created.target, true, &cancellation)
        .await
        .unwrap();
    let owed: Vec<&str> = hazards
        .iter()
        .filter(|hazard| hazard.starts_with(wt_core::OWED_HAZARD))
        .map(String::as_str)
        .collect();
    // One line, in the order the list has them: what is due first.
    assert_eq!(owed.len(), 1, "{hazards:?}");
    assert!(owed[0].starts_with("still owes: Open the follow-up PR. (due since "));
    assert!(
        owed[0].ends_with("); check: verify prod (in staging); check: watch prod (in production)"),
        "{hazards:?}"
    );
    let kept = service
        .remove(&created.target, RemoveOptions::default(), &cancellation)
        .await;
    assert!(
        matches!(&kept, Err(LifecycleError::Refused(message)) if message.contains("still owes")),
        "{kept:?}"
    );
    service
        .remove(
            &created.target,
            RemoveOptions {
                force: true,
                delete_branch: false,
                ..RemoveOptions::default()
            },
            &cancellation,
        )
        .await
        .unwrap();
    // The removal record holds the checks and the due step, and the
    // staging check is closed there.
    let history = service
        .mutate_store(&cancellation, |store| {
            assert!(store.list_owed(None)?.is_empty());
            let verified = wt_store::WorkStatusRecord {
                state: "verified".into(),
                ..owed_verification()
            };
            let closed = store.close_removed_checks(
                "owing",
                &wt_store::CheckTargets::Stages(vec![Staging]),
                &verified,
                Some("saw it"),
            )?;
            assert!(matches!(
                closed,
                wt_store::RemovedChecksClosed::Closed { .. }
            ));
            store.read_removed_worktrees()
        })
        .await
        .unwrap();
    assert_eq!(history[0].owed().len(), 1);
    service
        .create_from_removed(
            "owing",
            "michael/owing",
            &history[0].removed_at,
            options(),
            &cancellation,
        )
        .await
        .unwrap();
    let after = service
        .read_slug_state("owing", &cancellation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after["work"]["checks"],
        serde_json::json!({"production": {"steps": "watch prod"}})
    );
    assert_eq!(after["work"]["verifyAfterMerge"], "watch prod");
    let (steps, removed) = service
        .mutate_store(&cancellation, |store| {
            Ok((
                store.list_owed(Some("owing"))?,
                store.read_removed_worktrees()?,
            ))
        })
        .await
        .unwrap();
    assert!(removed.is_empty());
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].id, step);

    // Remove it again and restore with a slow install: while the
    // restore is under way the step is still on the removal record, so
    // a wt that died here would not have lost it.
    let again = service
        .remove(
            &created.target,
            RemoveOptions {
                force: true,
                delete_branch: false,
                ..RemoveOptions::default()
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert!(again.removed);
    let history = service
        .mutate_store(&cancellation, |store| store.read_removed_worktrees())
        .await
        .unwrap();
    assert_eq!(history[0].owed().len(), 1);
    let mut slow = service.clone();
    slow.config.install_command = Some("sleep 0.6".into());
    let restore = slow.create_from_removed(
        "owing",
        "michael/owing",
        &history[0].removed_at,
        CreateOptions {
            run_install: true,
            ..options()
        },
        &cancellation,
    );
    let midway = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        service
            .mutate_store(&cancellation, |store| {
                Ok((store.list_owed(None)?, store.read_removed_worktrees()?))
            })
            .await
            .unwrap()
    };
    let (restored, (live_steps, kept)) = tokio::join!(restore, midway);
    restored.unwrap();
    assert!(
        live_steps.is_empty(),
        "not attached before the creation stamp"
    );
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].owed().len(), 1);
    let (steps, removed) = service
        .mutate_store(&cancellation, |store| {
            Ok((
                store.list_owed(Some("owing"))?,
                store.read_removed_worktrees()?,
            ))
        })
        .await
        .unwrap();
    assert!(removed.is_empty());
    assert_eq!(steps.len(), 1);
    // The step is the restored worktree's own.
    let after = service
        .read_slug_state("owing", &cancellation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(steps[0].incarnation.as_deref(), after["createdAt"].as_str());
    assert!(steps[0].incarnation.is_some());
}

#[tokio::test]
async fn failed_create_keeps_the_removed_row_and_its_slug_record() {
    let (_scratch, mut service, _runner, _main, root) = setup().await;
    let cancellation = CancellationToken::new();
    let options = |run_install| CreateOptions {
        base: Some("refs/heads/main".into()),
        fetch_origin: false,
        run_install,
    };
    let created = service
        .create("michael/flaky", options(false), &cancellation)
        .await
        .unwrap();
    service
        .mutate_store(&cancellation, |store| {
            store.set_slug_issue_id("flaky", Some("COZ-1"))?;
            store
                .set_slug_work_status("flaky", Some(&owed_verification()))
                .map(|_| ())
        })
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
    let before = service
        .read_slug_state("flaky", &cancellation)
        .await
        .unwrap()
        .unwrap();
    let history = service
        .mutate_store(&cancellation, |store| store.read_removed_worktrees())
        .await
        .unwrap();
    assert_eq!(history.len(), 1);

    service.config.install_command = Some("exit 7".into());
    let failed = service
        .create("michael/flaky", options(true), &cancellation)
        .await;
    assert!(failed.is_err(), "the install command must fail the create");
    assert!(!root.join("flaky").exists());
    assert_eq!(
        service
            .mutate_store(&cancellation, |store| store.read_removed_worktrees())
            .await
            .unwrap(),
        history,
        "a create that produced nothing must keep the removed row"
    );
    let after = service
        .read_slug_state("flaky", &cancellation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after, before);
}

#[tokio::test]
async fn restore_requires_exact_removed_snapshot_and_consumes_it_only_on_success() {
    let (_scratch, service, _runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let slug = "ENG-42-restore";
    let branch = "michael/ENG-42-restore";
    let removed_at = now_iso();
    let saved = RemovedWorktree {
        slug: slug.into(),
        branch: branch.into(),
        removed_at: removed_at.clone(),
        work: None,
        automations_paused: Some(true),
        extra: serde_json::Map::from_iter([("title".into(), serde_json::json!("saved title"))]),
    };
    service
        .mutate_store(&cancellation, {
            let saved = saved.clone();
            move |store| store.record_removed_worktrees(&[saved], now_ms())
        })
        .await
        .unwrap();

    let stale = service
        .create_from_removed(
            slug,
            branch,
            "2026-10-08T00:00:00Z",
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await;
    assert!(matches!(stale, Err(LifecycleError::Refused(_))));
    let after_stale = service
        .mutate_store(&cancellation, |store| store.read_removed_worktrees())
        .await
        .unwrap();
    assert_eq!(after_stale, vec![saved.clone()]);

    let restored = service
        .create_from_removed(
            slug,
            branch,
            &removed_at,
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert_eq!(restored.target.slug(), slug);
    let after_restore = service
        .mutate_store(&cancellation, |store| store.read_removed_worktrees())
        .await
        .unwrap();
    assert!(after_restore.is_empty());
}
