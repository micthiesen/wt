use super::*;
use crate::service::test_support::*;
use std::time::Duration;

#[cfg(unix)]
#[tokio::test]
async fn undeletable_quarantine_is_a_warning_after_a_successful_removal() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (_scratch, mut service, runner, main, root) = setup().await;
    service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
    let target = retired_clone_fixture(&runner, &main, &root, "stuck-clone").await;
    let locked = Path::new(&target.path).join(".git/locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("file"), "").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = service
        .remove(&target, RemoveOptions::default(), &CancellationToken::new())
        .await;
    let left = quarantines(&root);
    for directory in &left {
        let _ = std::fs::set_permissions(
            directory.join(".git/locked"),
            std::fs::Permissions::from_mode(0o700),
        );
    }
    let result = result.expect("the removal is past its commit point");
    assert!(result.removed);
    assert_eq!(left.len(), 1);
    assert!(
        result
            .warnings
            .iter()
            .any(|warning| warning.contains(&*left[0].to_string_lossy())
                && warning.contains("manually")),
        "{:?}",
        result.warnings
    );
    assert!(!Path::new(&target.path).exists());
    let removed = service
        .mutate_store(&CancellationToken::new(), |store| {
            store.read_removed_worktrees()
        })
        .await
        .unwrap();
    assert!(removed.iter().any(|entry| entry.slug == "stuck-clone"));
}

#[tokio::test]
async fn quarantine_rename_refuses_a_replaced_checkout_and_inventory_ignores_quarantines() {
    let (_scratch, service, runner, main, root) = setup().await;
    let path = root.join("swapped");
    fs::create_dir(&path).await.unwrap();
    let verified = directory_identity(&std::fs::symlink_metadata(&path).unwrap());
    // Keep the original inode alive elsewhere so it cannot be reused.
    fs::rename(&path, root.join("held-original")).await.unwrap();
    fs::create_dir(&path).await.unwrap();
    fs::write(path.join("replacement.txt"), "keep me")
        .await
        .unwrap();
    assert!(matches!(
        quarantine_checkout(&path, verified, false).await,
        Err(LifecycleError::Refused(ref message)) if message.contains("identity changed")
    ));
    assert_eq!(
        fs::read_to_string(path.join("replacement.txt"))
            .await
            .unwrap(),
        "keep me"
    );
    assert!(quarantines(&root).is_empty());

    // A matching identity is moved aside, not deleted, and the moved
    // clone is invisible to inventory and therefore to maintenance.
    let target = retired_clone_fixture(&runner, &main, &root, "aside").await;
    let clone = PathBuf::from(&target.path);
    let identity = directory_identity(&std::fs::symlink_metadata(&clone).unwrap());
    let inventory = service
        .repository
        .inventory(&CancellationToken::new())
        .await
        .unwrap();
    assert!(inventory.iter().any(|row| row.target.slug() == "aside"));
    let quarantine = quarantine_checkout(&clone, identity, false).await.unwrap();
    assert!(!clone.exists());
    assert!(quarantine.path().join(".git/HEAD").exists());
    let inventory = service
        .repository
        .inventory(&CancellationToken::new())
        .await
        .unwrap();
    assert!(
        inventory
            .iter()
            .all(|row| !GitRepository::is_removal_quarantine(
                Path::new(&row.target.path).file_name().unwrap()
            )),
        "{inventory:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_quarantine_left_by_a_dead_worker_is_swept_and_its_removal_converges() {
    let (_scratch, service, _runner, _main, root) = setup().await;
    let cancellation = CancellationToken::new();
    let dead = linked(&service, "michael/ENG-36-dead").await;
    let live = linked(&service, "michael/ENG-37-live").await;
    let identity = |path: &str| directory_identity(&std::fs::symlink_metadata(path).unwrap());
    // A worker that died right after the rename: nothing owns the
    // directory and Git still registers the checkout.
    drop(
        quarantine_checkout(Path::new(&dead.path), identity(&dead.path), true)
            .await
            .unwrap(),
    );
    let owned = quarantine_checkout(Path::new(&live.path), identity(&live.path), true)
        .await
        .unwrap();
    let stray = root.join(format!(
        "{}not-a-directory",
        GitRepository::REMOVAL_QUARANTINE_PREFIX
    ));
    fs::write(&stray, "").await.unwrap();
    assert_eq!(quarantines(&root).len(), 3);

    assert_eq!(
        service.sweep_abandoned_quarantines(&cancellation).await,
        Vec::<String>::new()
    );
    let names = |paths: Vec<PathBuf>| {
        let mut names = paths
            .iter()
            .map(|path| path.file_name().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    assert_eq!(
        names(quarantines(&root)),
        names(vec![owned.path().to_path_buf(), stray.clone()])
    );
    assert!(owned.path().join("tracked.txt").exists());

    let revision = service
        .removal_revision(&dead, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(revision.digest, MISSING_CHECKOUT_DIGEST);
    let result = service
        .remove_with_revision(&dead, RemoveOptions::default(), &revision, &cancellation)
        .await
        .unwrap();
    assert!(result.removed);
    assert!(!registered(&service, dead.slug()).await);

    drop(owned);
    service.sweep_abandoned_quarantines(&cancellation).await;
    assert_eq!(quarantines(&root), vec![stray]);
}

#[tokio::test]
async fn removed_checkouts_are_deleted_a_bounded_number_at_a_time() {
    let (_scratch, service, _runner, _main, root) = setup().await;
    let quarantine = root.join(".wt-removing-fixture");
    fs::create_dir_all(quarantine.join("nested")).await.unwrap();
    fs::write(quarantine.join("nested/file"), "data")
        .await
        .unwrap();
    let pool = crate::slots::QUARANTINE_DELETES;
    let mut held = Vec::new();
    for _ in 0..pool.slots() {
        held.push(
            pool.try_acquire(&service.config.lock_dir)
                .await
                .unwrap()
                .unwrap(),
        );
    }
    let delete = tokio::spawn({
        let (service, quarantine) = (service.clone(), quarantine.clone());
        async move {
            service
                .delete_quarantined(
                    QuarantinedCheckout {
                        original: quarantine.with_file_name("fixture"),
                        quarantine,
                        _owner: None,
                    },
                    &CancellationToken::new(),
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        quarantine.join("nested/file").exists() && !delete.is_finished(),
        "the deletion started while every slot was taken"
    );
    held.pop();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(20), delete)
            .await
            .expect("a freed slot starts the deletion")
            .unwrap(),
        None
    );
    assert!(!quarantine.exists());
}

/// The directory moved aside must be the one the witness verified: a
/// symlink, a file or another directory in its place is refused untouched.
#[cfg(unix)]
#[tokio::test]
async fn quarantine_refuses_anything_but_the_witnessed_directory() {
    let scratch = tempfile::tempdir().unwrap();
    let checkout = scratch.path().join("checkout");
    let other = scratch.path().join("other");
    let file = scratch.path().join("file");
    let link = scratch.path().join("link");
    std::fs::create_dir(&checkout).unwrap();
    std::fs::create_dir(&other).unwrap();
    std::fs::write(&file, "x").unwrap();
    std::os::unix::fs::symlink(&checkout, &link).unwrap();
    let identity = |path: &Path| directory_identity(&std::fs::symlink_metadata(path).unwrap());
    for (path, expected) in [
        (&checkout, identity(&other)),
        (&file, identity(&file)),
        (&link, identity(&link)),
    ] {
        let refused = quarantine_checkout(path, expected, true).await;
        assert!(
            matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("identity changed before removal")),
            "{}: {refused:?}",
            path.display()
        );
        assert!(std::fs::symlink_metadata(path).is_ok());
    }
    assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 4);
}
