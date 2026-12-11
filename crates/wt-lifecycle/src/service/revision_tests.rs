use super::*;
use crate::service::test_support::*;
use std::time::Duration;

#[tokio::test]
async fn removal_revision_hashes_large_patches_and_rejects_changes_after_confirmation() {
    let (_scratch, service, runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/ENG-78-large-revision",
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
    let mut content = vec![b'a'; PROCESS_OUTPUT_LIMIT + 1024];
    content.push(b'\n');
    fs::write(path.join("tracked.txt"), &content).await.unwrap();
    let unstaged = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(unstaged.hazards, [UNCOMMITTED_HAZARD]);
    runner
        .run(
            CommandSpec::new("git")
                .args(["add", "tracked.txt"])
                .cwd(path),
            &cancellation,
        )
        .await
        .unwrap()
        .checked("git")
        .unwrap();
    let staged = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert_ne!(unstaged.digest, staged.digest);
    // A change beyond the old capture boundary must remain part of the
    // proof, including when forced removal was confirmed while dirty.
    content[PROCESS_OUTPUT_LIMIT + 1] = b'b';
    fs::write(path.join("tracked.txt"), &content).await.unwrap();
    let changed = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert_ne!(staged.digest, changed.digest);
    let result = service
        .remove_with_revision(
            &created.target,
            RemoveOptions {
                force: true,
                ..RemoveOptions::default()
            },
            &staged,
            &cancellation,
        )
        .await;
    assert!(matches!(result, Err(LifecycleError::Refused(message)) if message.contains("changed")));
    assert!(path.exists());
}

#[test]
fn untracked_snapshot_hashes_large_files_and_honors_cancellation() {
    let scratch = tempfile::tempdir().unwrap();
    let mut content = vec![b'a'; PROCESS_OUTPUT_LIMIT + 1024];
    let path = scratch.path().join("large");
    std::fs::write(&path, &content).unwrap();
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let cancellation = CancellationToken::new();
    let first = untracked_metadata(
        scratch.path(),
        b"large\0",
        Some(UNTRACKED_HASH_BUDGET),
        &cancellation,
    )
    .unwrap();
    content[PROCESS_OUTPUT_LIMIT + 1] = b'b';
    std::fs::write(&path, &content).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    let second = untracked_metadata(
        scratch.path(),
        b"large\0",
        Some(UNTRACKED_HASH_BUDGET),
        &cancellation,
    )
    .unwrap();
    assert_ne!(first, second);
    cancellation.cancel();
    assert!(matches!(
        untracked_metadata(scratch.path(), b"large\0", Some(UNTRACKED_HASH_BUDGET), &cancellation),
        Err(UntrackedSnapshotError::Unsafe(message)) if message.contains("cancelled")
    ));
    assert!(matches!(
        untracked_metadata(
            scratch.path(),
            b"vanished\0",
            Some(UNTRACKED_HASH_BUDGET),
            &CancellationToken::new()
        ),
        Err(UntrackedSnapshotError::Changed(_))
    ));
}

#[tokio::test]
async fn force_removal_revision_rejects_changed_diff_even_when_hazard_label_is_same() {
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
            "michael/ENG-77-revision",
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
    fs::write(path.join("tracked.txt"), "first dirty content\n")
        .await
        .unwrap();
    let first = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(first.hazards, ["uncommitted changes"]);
    fs::write(path.join("tracked.txt"), "second dirty content\n")
        .await
        .unwrap();
    let second = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(second.hazards, first.hazards);
    assert_ne!(second.digest, first.digest);
    fs::write(path.join("untracked same-size.txt"), "alpha\n")
        .await
        .unwrap();
    let third = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    fs::write(path.join("untracked same-size.txt"), "bravo\n")
        .await
        .unwrap();
    let fourth = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(third.hazards, fourth.hazards);
    assert_ne!(third.digest, fourth.digest);
    let result = service
        .remove_with_revision(
            &created.target,
            RemoveOptions {
                force: true,
                delete_branch: true,
                landed: false,
                removed_snapshot: None,
                require_idle_agents: false,
                by: None,
            },
            &first,
            &cancellation,
        )
        .await;
    assert!(matches!(result, Err(LifecycleError::Refused(_))));
    assert!(!cleanup_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert!(path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn unhashable_untracked_content_is_a_confirmed_hazard_not_a_dead_end() {
    let (_scratch, service, runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let created = service
        .create(
            "michael/nested",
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
    run(&runner, &path, &["init", "-b", "main", "reference"]).await;
    fs::write(path.join("reference/notes.txt"), "kept\n")
        .await
        .unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(path.join("dev.sock")).unwrap();

    let revision = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert_eq!(
        revision.hazards,
        [UNCOMMITTED_HAZARD, UNHASHED_UNTRACKED_HAZARD]
    );
    assert!(is_lost_work_hazard(UNHASHED_UNTRACKED_HAZARD));
    let force = |force| RemoveOptions {
        force,
        delete_branch: true,
        ..RemoveOptions::default()
    };
    assert!(matches!(
        service
            .remove_with_revision(&created.target, force(false), &revision, &cancellation)
            .await,
        Err(LifecycleError::Refused(message)) if message.contains("explicit force is required")
    ));
    assert!(path.exists());

    // What can be hashed still pins the witness.
    fs::write(path.join("scratch.txt"), "one\n").await.unwrap();
    let with_file = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    assert_ne!(with_file.digest, revision.digest);
    fs::write(path.join("scratch.txt"), "two\n").await.unwrap();
    assert!(matches!(
        service
            .remove_with_revision(&created.target, force(true), &with_file, &cancellation)
            .await,
        Err(LifecycleError::Refused(message)) if message.contains("changed")
    ));
    assert!(path.exists());

    let current = service
        .removal_revision(&created.target, false, &cancellation)
        .await
        .unwrap();
    let result = service
        .remove_with_revision(&created.target, force(true), &current, &cancellation)
        .await
        .unwrap();
    assert!(result.removed);
    assert!(!path.exists());
}

#[test]
fn untracked_snapshot_over_its_limits_pins_names_and_stat_data() {
    let scratch = tempfile::tempdir().unwrap();
    let mut listing = Vec::new();
    for index in 0..=MAX_UNTRACKED_FILES {
        let name = format!("file-{index:05}");
        std::fs::write(scratch.path().join(&name), "x").unwrap();
        listing.extend_from_slice(name.as_bytes());
        listing.push(0);
    }
    let cancellation = CancellationToken::new();
    let snapshot = |listing: &[u8], deadline| {
        untracked_metadata(scratch.path(), listing, deadline, &cancellation).unwrap()
    };
    let hashing = Some(Duration::from_secs(30));
    let first = snapshot(&listing, hashing);
    assert!(first.unhashed);
    assert_eq!(first, snapshot(&listing, hashing));
    std::fs::write(scratch.path().join("file-00007"), "longer").unwrap();
    assert_ne!(first, snapshot(&listing, hashing));

    // Under the count limit a spent time budget degrades the same way,
    // and a witness made that way is rechecked without hashing again.
    let few = b"file-00001\0file-00002\0";
    let hashed = snapshot(few, hashing);
    assert!(!hashed.unhashed);
    let timed_out = snapshot(few, Some(Duration::ZERO));
    assert!(timed_out.unhashed);
    assert_eq!(timed_out, snapshot(few, None));
    assert_ne!(timed_out.metadata, hashed.metadata);
}

#[test]
fn status_stream_yields_the_untracked_names_whatever_the_chunking() {
    // A renamed entry's original path follows it as a bare record; here
    // it is spelled like an untracked one and must not be taken for one.
    let stream: &[u8] = b"1 .M N... 100644 100644 100644 aaaa bbbb tracked.txt\0\
        2 R. N... 100644 100644 100644 aaaa aaaa R100 moved to\0? not untracked\0\
        ? plain\0? dir/with space\0u UU N... 100644 100644 100644 100644 a b c both\0\
        ? ? nested question\0";
    let expected: &[u8] = b"plain\0dir/with space\0? nested question\0";
    let mut whole = StatusUntracked::default();
    whole.feed(stream);
    assert_eq!(whole.paths, expected);
    assert!(!whole.overflowed);
    for split in 0..=stream.len() {
        let mut parts = StatusUntracked::default();
        parts.feed(&stream[..split]);
        parts.feed(&stream[split..]);
        assert_eq!(parts.paths, expected, "split at {split}");
    }
    let mut bytes = StatusUntracked::default();
    for byte in stream {
        bytes.feed(std::slice::from_ref(byte));
    }
    assert_eq!(bytes.paths, expected);
}

/// The removal digest as it was computed before the reads ran side by
/// side: each Git command on its own, with default index locking, and the
/// untracked list from `git ls-files --others`. A plan made by an older
/// wt must still verify, so the digest may not move.
async fn separately_read_digest(
    runner: &ProcessRunner,
    checkout: &Path,
    hash_untracked: bool,
) -> String {
    let read = |base: &[&str]| {
        let mut spec = CommandSpec::new("git");
        spec.args = base.iter().map(OsString::from).collect();
        spec.args.push(".".into());
        spec.cwd = Some(checkout.to_path_buf());
        spec.output_limit = 64 * 1024 * 1024;
        async move {
            runner
                .run(spec, &CancellationToken::new())
                .await
                .unwrap()
                .checked("git")
                .unwrap()
                .stdout
        }
    };
    let status = read(&[
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=all",
        "--",
    ])
    .await;
    let worktree_diff = read(&["diff", "--binary", "--no-ext-diff", "--no-textconv", "--"]).await;
    let index_diff = read(&[
        "diff",
        "--cached",
        "--binary",
        "--no-ext-diff",
        "--no-textconv",
        "--",
    ])
    .await;
    let untracked = read(&["ls-files", "--others", "--exclude-standard", "-z", "--"]).await;
    let untracked = untracked_metadata(
        checkout,
        &untracked,
        hash_untracked.then_some(UNTRACKED_HASH_BUDGET),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut digest = Sha256::new();
    for bytes in [
        Sha256::digest(&status).as_slice(),
        Sha256::digest(&worktree_diff).as_slice(),
        Sha256::digest(&index_diff).as_slice(),
        &untracked.metadata,
    ] {
        digest.update((bytes.len() as u64).to_be_bytes());
        digest.update(bytes);
    }
    let digest = digest.finalize();
    if untracked.stat_only {
        format!("{STAT_ONLY_DIGEST_PREFIX}{digest:x}")
    } else {
        format!("{digest:x}")
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_removal_digest_is_unchanged_by_reading_the_checkout_in_one_pass() {
    let (_scratch, service, runner, _main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let target = linked(&service, "michael/ENG-61-digest").await;
    let row = service
        .find_live_target(&target, &cancellation)
        .await
        .unwrap();
    let path = PathBuf::from(&target.path);
    let mut seen = BTreeSet::new();
    let mut check = async |state: &str| {
        for hash in [true, false] {
            let expected = separately_read_digest(&runner, &path, hash).await;
            let captured = service
                .capture_revision_hashing(&row, hash, &cancellation)
                .await
                .unwrap();
            assert_eq!(captured.digest, expected, "{state}, hashing {hash}");
        }
        let digest = separately_read_digest(&runner, &path, true).await;
        assert!(seen.insert(digest), "{state} left the digest as it was");
    };

    check("clean").await;

    fs::write(path.join("tracked.txt"), "edited\n")
        .await
        .unwrap();
    check("a tracked file edited").await;

    fs::write(path.join("staged.txt"), "staged\n")
        .await
        .unwrap();
    run(&runner, &path, &["add", "staged.txt"]).await;
    fs::write(path.join("staged.txt"), "staged, then edited\n")
        .await
        .unwrap();
    check("a file staged and edited again").await;

    fs::create_dir_all(path.join("dir/deep")).await.unwrap();
    fs::create_dir_all(path.join("generated")).await.unwrap();
    fs::create_dir_all(path.join("empty")).await.unwrap();
    for name in [
        "notes.txt",
        "dir/deep/file",
        "name with space",
        "? spelled like a record",
        "2 R. also spelled like one",
        "\u{fc}n\u{ef}c\u{f8}de.txt",
        "generated/output.json",
    ] {
        fs::write(path.join(name), format!("{name}\n"))
            .await
            .unwrap();
    }
    std::os::unix::fs::symlink("notes.txt", path.join("link")).unwrap();
    check("untracked files, a symlink and an empty directory").await;

    fs::write(path.join(".gitignore"), "*.log\nignored/\n")
        .await
        .unwrap();
    fs::create_dir_all(path.join("ignored")).await.unwrap();
    fs::write(path.join("ignored/secret"), "ignored\n")
        .await
        .unwrap();
    fs::write(path.join("build.log"), "ignored\n")
        .await
        .unwrap();
    check("ignored files beside an untracked ignore file").await;

    run(&runner, &path, &["add", ".gitignore", "notes.txt"]).await;
    run(&runner, &path, &["commit", "-m", "notes"]).await;
    let row = service
        .find_live_target(&target, &cancellation)
        .await
        .unwrap();
    let check = async |state: &str| {
        for hash in [true, false] {
            let expected = separately_read_digest(&runner, &path, hash).await;
            let captured = service
                .capture_revision_hashing(&row, hash, &cancellation)
                .await
                .unwrap();
            assert_eq!(captured.digest, expected, "{state}, hashing {hash}");
        }
    };
    // The original path of a rename is a bare record in the status
    // stream; this one is spelled like an untracked entry.
    run(&runner, &path, &["mv", "notes.txt", "? renamed notes"]).await;
    check("a staged rename").await;

    fs::remove_file(path.join("tracked.txt")).await.unwrap();
    check("a tracked file deleted").await;

    fs::create_dir_all(path.join("nested")).await.unwrap();
    run(&runner, &path.join("nested"), &["init", "-b", "main"]).await;
    fs::write(path.join("nested/inner.txt"), "inner\n")
        .await
        .unwrap();
    check("a nested repository").await;
}

/// The untracked names a capture keeps fill the output limit exactly;
/// one byte more marks the capture overflowed.
#[test]
fn untracked_names_fill_the_output_limit_and_no_more() {
    let record = |name_len: usize| {
        let mut bytes = b"? ".to_vec();
        bytes.extend(std::iter::repeat_n(b'a', name_len));
        bytes.push(0);
        bytes
    };
    let mut exact = StatusUntracked::default();
    exact.feed(&record(PROCESS_OUTPUT_LIMIT - 1));
    assert!(!exact.overflowed);
    assert_eq!(exact.paths.len(), PROCESS_OUTPUT_LIMIT);
    let mut over = StatusUntracked::default();
    over.feed(&record(PROCESS_OUTPUT_LIMIT));
    assert!(over.overflowed);
    assert!(over.paths.is_empty());
}
