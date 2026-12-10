use super::*;
use std::time::Duration;
use tempfile::TempDir;
use wt_vcs::RepositoryConfig;

pub(super) async fn run(runner: &ProcessRunner, cwd: &Path, args: &[&str]) -> Vec<u8> {
    let mut spec = CommandSpec::new("git");
    spec.args = args.iter().map(OsString::from).collect();
    spec.cwd = Some(cwd.to_path_buf());
    spec.timeout = Duration::from_secs(15);
    spec.env = vec![
        ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
        ("GIT_CONFIG_GLOBAL".into(), Some("/dev/null".into())),
        ("GIT_TERMINAL_PROMPT".into(), Some("0".into())),
        ("GIT_AUTHOR_NAME".into(), Some("wt test".into())),
        (
            "GIT_AUTHOR_EMAIL".into(),
            Some("wt-test@example.invalid".into()),
        ),
        ("GIT_COMMITTER_NAME".into(), Some("wt test".into())),
        (
            "GIT_COMMITTER_EMAIL".into(),
            Some("wt-test@example.invalid".into()),
        ),
    ];
    runner
        .run(spec, &CancellationToken::new())
        .await
        .unwrap()
        .checked("git fixture")
        .unwrap()
        .stdout
}

pub(super) async fn setup() -> (TempDir, LifecycleService, ProcessRunner, PathBuf, PathBuf) {
    let scratch = tempfile::tempdir().unwrap();
    let main = scratch.path().join("main clone");
    let root = scratch.path().join("worktree root");
    let state = scratch.path().join("wt-state.db");
    let lock_dir = scratch.path().join("locks");
    fs::create_dir_all(&main).await.unwrap();
    fs::create_dir_all(&root).await.unwrap();
    let runner = ProcessRunner::default();
    run(&runner, &main, &["init", "-b", "main"]).await;
    run(&runner, &main, &["config", "user.name", "wt test"]).await;
    run(
        &runner,
        &main,
        &["config", "user.email", "wt-test@example.invalid"],
    )
    .await;
    fs::write(main.join("tracked.txt"), "base\n").await.unwrap();
    run(&runner, &main, &["add", "tracked.txt"]).await;
    run(&runner, &main, &["commit", "-m", "initial"]).await;
    let repository = GitRepository::new(
        RepositoryConfig {
            main_clone: main.clone(),
            worktree_root: root.clone(),
            trunk_branch: "main".into(),
        },
        runner.clone(),
    );
    let config = ServiceConfig {
        main_clone: main.clone(),
        worktree_root: root.clone(),
        lock_dir,
        state: StoreLocation {
            path: state,
            identity: RepositoryIdentity::new("fixture", scratch.path().to_string_lossy()),
        },
        branch_prefix: "michael".into(),
        base_branch: "main".into(),
        keep_fresh: Vec::new(),
        production_branch: Some("production".into()),
        branch_id_pattern: r"([A-Z]+-\d+)".into(),
        slug_max_len: 50,
        backend: BackendKind::GitWorktree,
        copy_files: vec![],
        copy_globs: vec![],
        install_command: None,
        seed_from_main_clone: false,
        destroy_command: None,
        reserved_slugs: ["manager".into()].into(),
        rift_binary: "rift".into(),
        shell: "/bin/sh".into(),
    };
    (
        scratch,
        LifecycleService::new(config, repository, runner.clone()),
        runner,
        main,
        root,
    )
}

pub(super) fn owed_verification() -> wt_store::WorkStatusRecord {
    wt_store::WorkStatusRecord {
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
    }
}

pub(super) async fn retired_clone_fixture(
    runner: &ProcessRunner,
    main: &Path,
    root: &Path,
    name: &str,
) -> WorktreeTarget {
    let path = root.join(name);
    run(
        runner,
        main,
        &[
            "clone",
            "--no-hardlinks",
            main.to_str().unwrap(),
            path.to_str().unwrap(),
        ],
    )
    .await;
    run(runner, &path, &["switch", "-c", name]).await;
    fs::write(path.join(".rift"), "fixture marker")
        .await
        .unwrap();
    fs::write(path.join(".git/info/exclude"), ".rift\n")
        .await
        .unwrap();
    local_worktree_target(name, name, path.to_string_lossy())
}

pub(super) fn quarantines(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| GitRepository::is_removal_quarantine(&entry.file_name()))
        .map(|entry| entry.path())
        .collect()
}

pub(super) async fn rev(runner: &ProcessRunner, path: &Path, revision: &str) -> String {
    String::from_utf8(run(runner, path, &["rev-parse", revision]).await)
        .unwrap()
        .trim()
        .to_owned()
}

pub(super) async fn linked(service: &LifecycleService, branch: &str) -> WorktreeTarget {
    service
        .create(
            branch,
            CreateOptions {
                base: Some("refs/heads/main".into()),
                fetch_origin: false,
                run_install: false,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .target
}

pub(super) async fn registered(service: &LifecycleService, slug: &str) -> bool {
    service
        .repository
        .inventory(&CancellationToken::new())
        .await
        .unwrap()
        .iter()
        .any(|row| row.target.slug() == slug)
}

pub(super) async fn live_row(
    service: &LifecycleService,
    target: &WorktreeTarget,
) -> WorktreeRecord {
    service
        .find_live_target(target, &CancellationToken::new())
        .await
        .unwrap()
}
