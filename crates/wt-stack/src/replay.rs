use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use tokio_util::sync::CancellationToken;
use wt_github::GithubClient;
use wt_platform::process::ProcessRunner;
use wt_vcs::backup_owner;

use crate::{
    chain::{RestackChain, StackStep},
    git::{checked_git, git_sha, is_ancestor, process_message, run_git, run_git_plain},
    service::{StackConfig, StackError, StackEvent, StackService},
};

pub(crate) struct ReplayChainResult {
    pub total: usize,
    pub replayed: usize,
    pub conflict: Option<ReplayConflict>,
    pub error: Option<String>,
    /// For an `error` that is a [`crate::StuckReason`]: the branches in
    /// that state, the one it stopped on first, and why.
    pub stuck: Option<(Vec<String>, crate::StuckReason)>,
}

pub(crate) struct ReplayConflict {
    pub branch: String,
    pub backup_ref: String,
    pub error: String,
}

struct ReplayStepResult {
    new_tip: String,
    new_base: String,
    moved: bool,
    pushed: bool,
}

pub(crate) struct ReplayContext<'a> {
    pub service: &'a StackService,
    pub config: &'a StackConfig,
    pub runner: &'a ProcessRunner,
    pub github: &'a GithubClient,
}

pub(crate) async fn replay_chain(
    context: &ReplayContext<'_>,
    chain: &RestackChain,
    trunk: &str,
    cancellation: &CancellationToken,
    on_event: &mut (dyn FnMut(StackEvent) + Send),
) -> Result<ReplayChainResult, StackError> {
    // Every dirty member is named at once, so each agent handed one can
    // settle its own; nothing is rewritten while any is dirty.
    let mut dirty = Vec::new();
    let mut mid_rebase = None;
    for step in &chain.steps {
        let status = run_git(
            context.runner,
            Path::new(&step.worktree_path),
            [
                "--no-optional-locks",
                "status",
                "--porcelain=v2",
                "-z",
                "--untracked-files=all",
            ],
            cancellation,
        )
        .await?;
        if !status.status.success() {
            return Ok(ReplayChainResult {
                total: chain.steps.len(),
                replayed: 0,
                conflict: None,
                error: Some(format!(
                    "could not inspect {} before replay: {}",
                    step.branch,
                    process_message(&wt_platform::process::ProcessError::Exit {
                        program: "git".into(),
                        code: status.status.code(),
                        stderr: status.stderr_text(),
                        stdout: status.stdout_text()
                    })
                )),
                stuck: None,
            });
        }
        if !status.stdout.is_empty() {
            dirty.push(step);
        } else if mid_rebase.is_none()
            && rebase_in_progress(context.runner, step, cancellation).await?
        {
            mid_rebase = Some(step);
        }
    }
    if !dirty.is_empty() {
        return Ok(ReplayChainResult {
            total: chain.steps.len(),
            replayed: 0,
            conflict: None,
            error: Some(format!(
                "{} {} uncommitted or untracked changes; commit, move, or stash them before restacking",
                dirty
                    .iter()
                    .map(|step| format!("worktree {} ({})", step.worktree_path, step.branch))
                    .collect::<Vec<_>>()
                    .join(", "),
                if dirty.len() == 1 { "has" } else { "have" }
            )),
            stuck: Some((
                dirty.iter().map(|step| step.branch.clone()).collect(),
                crate::StuckReason::Dirty,
            )),
        });
    }
    if let Some(step) = mid_rebase {
        return Ok(ReplayChainResult {
            total: chain.steps.len(),
            replayed: 0,
            conflict: None,
            error: Some(format!(
                "worktree {} ({}) is mid-rebase; finish or `git rebase --abort` there before restacking",
                step.worktree_path, step.branch
            )),
            stuck: Some((vec![step.branch.clone()], crate::StuckReason::MidRebase)),
        });
    }

    // Origin may hold work a checkout never had (someone else pushed). The
    // push would refuse it later, after the branch was rewritten here, so
    // the stack is refused now, before any member moves.
    for step in &chain.steps {
        let cwd = Path::new(&step.worktree_path);
        let remote = git_sha(
            context.runner,
            cwd,
            &format!("origin/{}", step.branch),
            cancellation,
        )
        .await?;
        let local = git_sha(context.runner, cwd, &step.branch, cancellation).await?;
        let (Some(remote), Some(local)) = (remote, local) else {
            continue;
        };
        if remote != local
            && !local_branch_had(
                context.runner,
                cwd,
                &step.branch,
                &local,
                &remote,
                cancellation,
            )
            .await?
        {
            return Ok(ReplayChainResult {
                total: chain.steps.len(),
                replayed: 0,
                conflict: None,
                error: Some(format!(
                    "origin/{0} has commits {0} in this checkout never had; nothing was rewritten. Merge them in before restacking",
                    step.branch
                )),
                stuck: Some((vec![step.branch.clone()], crate::StuckReason::OriginMoved)),
            });
        }
    }

    let path_by_branch = chain
        .steps
        .iter()
        .map(|step| (step.branch.as_str(), step.worktree_path.as_str()))
        .collect::<BTreeMap<_, _>>();
    let mut anchors = BTreeMap::new();
    for step in &chain.steps {
        let parent_ref = anchor_parent_ref(context.runner, step, trunk, cancellation).await?;
        let anchor = resolve_anchor(context.runner, step, &parent_ref, cancellation).await?;
        let Some(anchor) = anchor else {
            return Ok(ReplayChainResult {
                total: chain.steps.len(),
                replayed: 0,
                conflict: None,
                error: Some(format!(
                    "could not resolve a replay anchor for {} (no recorded base sha and no merge-base with {})",
                    step.branch, parent_ref
                )),
                stuck: Some((vec![step.branch.clone()], crate::StuckReason::NoAnchor)),
            });
        };
        anchors.insert(step.branch.clone(), anchor);
    }

    let mut new_tip_by_branch = BTreeMap::new();
    let mut replayed = 0;
    for step in &chain.steps {
        if cancellation.is_cancelled() {
            return Err(StackError::Cancelled);
        }
        let anchor = anchors
            .get(&step.branch)
            .expect("anchor preflight covered every member");
        let Some(new_base) = resolve_new_base(
            context.runner,
            context.config,
            step,
            trunk,
            &new_tip_by_branch,
            &path_by_branch,
            cancellation,
        )
        .await?
        else {
            return Ok(ReplayChainResult {
                total: chain.steps.len(),
                replayed,
                conflict: None,
                error: Some(format!(
                    "could not resolve the new base for {} (parent {})",
                    step.branch,
                    step.parent_branch.as_deref().unwrap_or(trunk)
                )),
                stuck: None,
            });
        };
        on_event(StackEvent::Log(format!("replay {}", step.branch)));
        let result = match replay_one(
            context.runner,
            step,
            anchor,
            &new_base,
            cancellation,
            on_event,
        )
        .await?
        {
            Ok(result) => result,
            Err(ReplayFailure::Conflict { backup_ref, error }) => {
                return Ok(ReplayChainResult {
                    total: chain.steps.len(),
                    replayed,
                    conflict: Some(ReplayConflict {
                        branch: step.branch.clone(),
                        backup_ref,
                        error,
                    }),
                    error: None,
                    stuck: None,
                });
            }
            Err(ReplayFailure::Error(error)) => {
                return Ok(ReplayChainResult {
                    total: chain.steps.len(),
                    replayed,
                    conflict: None,
                    error: Some(error),
                    stuck: None,
                });
            }
            Err(ReplayFailure::Push(refusal)) => {
                return Ok(ReplayChainResult {
                    total: chain.steps.len(),
                    replayed,
                    conflict: None,
                    error: Some(refusal.error),
                    stuck: Some((
                        vec![step.branch.clone()],
                        if refusal.foreign {
                            crate::StuckReason::OriginMoved
                        } else {
                            crate::StuckReason::Push
                        },
                    )),
                });
            }
        };
        new_tip_by_branch.insert(step.branch.clone(), result.new_tip.clone());
        if (step.parent_branch.is_some() || step.has_record)
            && !context
                .service
                .advance_anchor(
                    &step.slug,
                    step.parent_branch.as_deref().unwrap_or(trunk),
                    &result.new_base,
                )
                .await?
        {
            on_event(StackEvent::Log(format!(
                "{}: base record changed during replay; left it for the next reconcile",
                step.branch
            )));
        }
        if result.moved {
            replayed += 1;
        }
        if result.moved || result.pushed {
            retarget_if_needed(
                context.runner,
                context.github,
                step,
                step.parent_branch.as_deref().unwrap_or(trunk),
                cancellation,
                on_event,
            )
            .await?;
        }
    }
    Ok(ReplayChainResult {
        total: chain.steps.len(),
        replayed,
        conflict: None,
        error: None,
        stuck: None,
    })
}

async fn rebase_in_progress(
    runner: &ProcessRunner,
    step: &StackStep,
    cancellation: &CancellationToken,
) -> Result<bool, StackError> {
    for name in ["rebase-merge", "rebase-apply"] {
        let output = run_git(
            runner,
            Path::new(&step.worktree_path),
            ["rev-parse", "--git-path", name],
            cancellation,
        )
        .await?;
        if !output.status.success() {
            continue;
        }
        let path = Path::new(&step.worktree_path).join(output.stdout_text().trim());
        if tokio::fs::try_exists(path)
            .await
            .map_err(|error| StackError::Invalid(format!("inspect rebase state: {error}")))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn anchor_parent_ref(
    runner: &ProcessRunner,
    step: &StackStep,
    trunk: &str,
    cancellation: &CancellationToken,
) -> Result<String, StackError> {
    let Some(parent) = step.parent_branch.as_deref() else {
        return Ok(format!("origin/{trunk}"));
    };
    for candidate in [parent.to_owned(), format!("origin/{parent}")] {
        if git_sha(
            runner,
            Path::new(&step.worktree_path),
            &candidate,
            cancellation,
        )
        .await?
        .is_some()
        {
            return Ok(candidate);
        }
    }
    Ok(parent.to_owned())
}

async fn resolve_anchor(
    runner: &ProcessRunner,
    step: &StackStep,
    parent_ref: &str,
    cancellation: &CancellationToken,
) -> Result<Option<String>, StackError> {
    let cwd = Path::new(&step.worktree_path);
    let merge = run_git(
        runner,
        cwd,
        ["merge-base", &step.branch, parent_ref],
        cancellation,
    )
    .await?;
    let live = merge
        .status
        .success()
        .then(|| merge.stdout_text().trim().to_owned())
        .filter(|v| !v.is_empty());
    let Some(stored) = step.base_sha.as_deref() else {
        return Ok(live);
    };
    if git_sha(runner, cwd, stored, cancellation).await?.is_none()
        || !is_ancestor(runner, cwd, stored, &step.branch, cancellation).await?
    {
        return Ok(live);
    }
    let Some(live) = live else {
        return Ok(Some(stored.to_owned()));
    };
    if is_ancestor(runner, cwd, stored, &live, cancellation).await? {
        Ok(Some(live))
    } else {
        Ok(Some(stored.to_owned()))
    }
}

async fn resolve_new_base(
    runner: &ProcessRunner,
    config: &StackConfig,
    step: &StackStep,
    trunk: &str,
    replayed: &BTreeMap<String, String>,
    path_by_branch: &BTreeMap<&str, &str>,
    cancellation: &CancellationToken,
) -> Result<Option<String>, StackError> {
    let cwd = Path::new(&step.worktree_path);
    let Some(parent) = step.parent_branch.as_deref() else {
        let Some(main_tip) = git_sha(
            runner,
            &config.main_clone,
            &format!("origin/{trunk}"),
            cancellation,
        )
        .await?
        else {
            return Ok(None);
        };
        let child_tip = git_sha(runner, cwd, &format!("origin/{trunk}"), cancellation).await?;
        if child_tip.as_deref() != Some(&main_tip) {
            checked_git(
                runner,
                cwd,
                [
                    "fetch",
                    "--no-tags",
                    config.main_clone.to_string_lossy().as_ref(),
                    &format!("+refs/remotes/origin/{trunk}:refs/remotes/origin/{trunk}"),
                ],
                cancellation,
            )
            .await?;
        }
        return Ok(Some(main_tip));
    };
    if let Some(parent_tip) = replayed.get(parent) {
        if git_sha(runner, cwd, parent_tip, cancellation)
            .await?
            .is_some()
        {
            return Ok(Some(parent_tip.clone()));
        }
        if let Some(parent_path) = path_by_branch.get(parent) {
            checked_git(
                runner,
                cwd,
                [
                    "fetch",
                    "--no-tags",
                    parent_path,
                    &format!("+refs/heads/{parent}:refs/remotes/origin/{parent}"),
                ],
                cancellation,
            )
            .await?;
            if git_sha(runner, cwd, parent_tip, cancellation)
                .await?
                .is_some()
            {
                return Ok(Some(parent_tip.clone()));
            }
        }
        return Ok(None);
    }
    for reference in [parent.to_owned(), format!("origin/{parent}")] {
        if let Some(sha) = git_sha(runner, cwd, &reference, cancellation).await? {
            return Ok(Some(sha));
        }
    }
    Ok(None)
}

enum ReplayFailure {
    Conflict {
        backup_ref: String,
        error: String,
    },
    Error(String),
    /// The branch was replayed (or already on its base) but could not be
    /// pushed.
    Push(PushRefusal),
}

/// Why a restack's push did not happen.
struct PushRefusal {
    error: String,
    /// Origin holds work this checkout never had, or moved since the fetch
    /// (the lease failed): another writer's, never to be pushed over.
    foreign: bool,
}

impl PushRefusal {
    /// A push whose outcome git could not report: nothing proves origin
    /// still holds only this checkout's work, so it is read protectively.
    fn unknown(error: String) -> Self {
        Self {
            error,
            foreign: true,
        }
    }
}

async fn replay_one(
    runner: &ProcessRunner,
    step: &StackStep,
    anchor: &str,
    new_base: &str,
    cancellation: &CancellationToken,
    on_event: &mut (dyn FnMut(StackEvent) + Send),
) -> Result<Result<ReplayStepResult, ReplayFailure>, StackError> {
    let cwd = Path::new(&step.worktree_path);
    let Some(new_base_sha) = git_sha(runner, cwd, new_base, cancellation).await? else {
        return Ok(Err(ReplayFailure::Error(format!(
            "cannot resolve new base for {}",
            step.branch
        ))));
    };
    let Some(before_tip) = git_sha(runner, cwd, &step.branch, cancellation).await? else {
        return Ok(Err(ReplayFailure::Error(format!(
            "cannot resolve branch {}",
            step.branch
        ))));
    };
    let remote = git_sha(
        runner,
        cwd,
        &format!("origin/{}", step.branch),
        cancellation,
    )
    .await?;
    if anchor == new_base_sha {
        let mut pushed = false;
        if let Some(remote_tip) = remote.as_deref().filter(|tip| *tip != before_tip) {
            if let Err(error) = force_with_lease(
                runner,
                cwd,
                &step.branch,
                &before_tip,
                remote_tip,
                cancellation,
                on_event,
            )
            .await
            {
                return Ok(Err(ReplayFailure::Push(error)));
            }
            pushed = true;
        }
        if !pushed {
            on_event(StackEvent::Log(format!(
                "{}: already on base, skipping",
                step.branch
            )));
        }
        prune_superseded_backups(runner, cwd, &step.branch, on_event).await;
        return Ok(Ok(ReplayStepResult {
            new_tip: before_tip,
            new_base: new_base_sha,
            moved: false,
            pushed,
        }));
    }

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let backup_ref = format!("backup/restack-{timestamp}-{}", step.branch);
    let backup = run_git(
        runner,
        cwd,
        ["branch", "--force", &backup_ref, &before_tip],
        cancellation,
    )
    .await?;
    if !backup.status.success() {
        return Ok(Err(ReplayFailure::Error(format!(
            "could not snapshot {} to {backup_ref}: {}",
            step.branch,
            process_message(&wt_platform::process::ProcessError::Exit {
                program: "git".into(),
                code: backup.status.code(),
                stderr: backup.stderr_text(),
                stdout: backup.stdout_text()
            })
        ))));
    }
    on_event(StackEvent::Log(format!(
        "rebase {} onto {} (from {})",
        step.branch,
        short(&new_base_sha),
        short(anchor)
    )));
    let mut last_error = String::new();
    let mut succeeded = false;
    for attempt in 1..=5_u64 {
        let result = run_git_plain(
            runner,
            cwd,
            ["rebase", "--onto", &new_base_sha, anchor, &step.branch],
            cancellation,
        )
        .await;
        let output = match result {
            Ok(output) => output,
            Err(_error) if cancellation.is_cancelled() => {
                abort_rebase(runner, cwd).await;
                return Err(StackError::Cancelled);
            }
            Err(error) => {
                last_error = error.to_string();
                continue;
            }
        };
        if output.status.success() {
            succeeded = true;
            break;
        }
        last_error = process_message(&wt_platform::process::ProcessError::Exit {
            program: "git".into(),
            code: output.status.code(),
            stderr: output.stderr_text(),
            stdout: output.stdout_text(),
        });
        if rebase_in_progress(runner, step, cancellation).await? {
            let conflicts = run_git(
                runner,
                cwd,
                ["diff", "--name-only", "--diff-filter=U", "-z"],
                cancellation,
            )
            .await?;
            let names = conflicts
                .stdout
                .split(|byte| *byte == 0)
                .filter(|value| !value.is_empty())
                .map(|value| String::from_utf8_lossy(value).into_owned())
                .collect::<Vec<_>>();
            if !names.is_empty() {
                let stopped = format!("{}\n{}", output.stdout_text(), output.stderr_text());
                // A failed or cancelled read must not leave the rebase stopped.
                let reused = match continue_with_recorded_resolutions(
                    runner,
                    cwd,
                    step,
                    stopped,
                    cancellation,
                    on_event,
                )
                .await
                {
                    Ok(reused) => reused,
                    Err(error) => {
                        abort_rebase(runner, cwd).await;
                        return Err(error);
                    }
                };
                if reused {
                    succeeded = true;
                    break;
                }
            }
            let aborted = abort_rebase(runner, cwd).await;
            if !aborted {
                return Ok(Err(ReplayFailure::Error(format!(
                    "rebase of {} could not be aborted cleanly; backup remains at {backup_ref}",
                    step.branch
                ))));
            }
            if !names.is_empty() {
                let listing = names.join(", ");
                return Ok(Err(ReplayFailure::Conflict {
                    backup_ref,
                    error: format!(
                        "conflict replaying {} (conflicts in {listing})",
                        step.branch
                    ),
                }));
            }
            if looks_like_lock_error(&last_error) && attempt < 5 {
                on_event(StackEvent::Log(format!(
                    "{}: transient git lock during rebase, retrying ({attempt}/5)",
                    step.branch
                )));
                tokio::select! { _ = cancellation.cancelled() => return Err(StackError::Cancelled), _ = tokio::time::sleep(Duration::from_millis(250 * attempt)) => {} }
                continue;
            }
            return Ok(Err(ReplayFailure::Error(format!(
                "could not replay {} onto {} (branch tip restored): {last_error}",
                step.branch,
                short(&new_base_sha)
            ))));
        }
        if attempt < 5 {
            on_event(StackEvent::Log(format!(
                "{}: rebase did not start, retrying ({attempt}/5)",
                step.branch
            )));
            tokio::select! { _ = cancellation.cancelled() => return Err(StackError::Cancelled), _ = tokio::time::sleep(Duration::from_millis(250 * attempt)) => {} }
        }
    }
    if !succeeded {
        delete_backup(runner, cwd, &backup_ref, cancellation).await;
        return Ok(Err(ReplayFailure::Error(format!(
            "could not replay {} after five attempts: {last_error}",
            step.branch
        ))));
    }
    let Some(new_tip) = git_sha(runner, cwd, &step.branch, cancellation).await? else {
        return Ok(Err(ReplayFailure::Error(format!(
            "lost {} tip after rebase",
            step.branch
        ))));
    };
    if new_tip == before_tip {
        delete_backup(runner, cwd, &backup_ref, cancellation).await;
        let mut pushed = false;
        if let Some(remote_tip) = remote.as_deref().filter(|tip| *tip != new_tip) {
            if let Err(error) = force_with_lease(
                runner,
                cwd,
                &step.branch,
                &new_tip,
                remote_tip,
                cancellation,
                on_event,
            )
            .await
            {
                return Ok(Err(ReplayFailure::Push(error)));
            }
            pushed = true;
        }
        prune_superseded_backups(runner, cwd, &step.branch, on_event).await;
        return Ok(Ok(ReplayStepResult {
            new_tip,
            new_base: new_base_sha,
            moved: false,
            pushed,
        }));
    }
    let Some(remote_tip) = remote else {
        delete_backup(runner, cwd, &backup_ref, cancellation).await;
        on_event(StackEvent::Log(format!(
            "rebased {} (not pushed: no origin branch)",
            step.branch
        )));
        prune_superseded_backups(runner, cwd, &step.branch, on_event).await;
        return Ok(Ok(ReplayStepResult {
            new_tip,
            new_base: new_base_sha,
            moved: true,
            pushed: false,
        }));
    };
    if let Err(error) = force_with_lease(
        runner,
        cwd,
        &step.branch,
        &new_tip,
        &remote_tip,
        cancellation,
        on_event,
    )
    .await
    {
        return Ok(Err(ReplayFailure::Push(error)));
    }
    delete_backup(runner, cwd, &backup_ref, cancellation).await;
    prune_superseded_backups(runner, cwd, &step.branch, on_event).await;
    Ok(Ok(ReplayStepResult {
        new_tip,
        new_base: new_base_sha,
        moved: true,
        pushed: true,
    }))
}

/// Every push a restack makes goes through here and is reported here, so
/// none goes unsaid.
async fn force_with_lease(
    runner: &ProcessRunner,
    cwd: &Path,
    branch: &str,
    local_tip: &str,
    remote_tip: &str,
    cancellation: &CancellationToken,
    on_event: &mut (dyn FnMut(StackEvent) + Send),
) -> Result<(), PushRefusal> {
    if !local_branch_had(runner, cwd, branch, local_tip, remote_tip, cancellation)
        .await
        .map_err(|error| PushRefusal::unknown(error.to_string()))?
    {
        return Err(PushRefusal {
            error: format!(
                "push {branch}: origin/{branch} has commits the local branch never had; merge them in first (nothing of theirs was overwritten)"
            ),
            foreign: true,
        });
    }
    let out = run_git_plain(
        runner,
        cwd,
        [
            "push",
            &format!("--force-with-lease=refs/heads/{branch}:{remote_tip}"),
            "origin",
            &format!("{local_tip}:refs/heads/{branch}"),
        ],
        cancellation,
    )
    .await
    .map_err(|e| PushRefusal::unknown(e.to_string()))?;
    if out.status.success() {
        on_event(StackEvent::Log(format!("pushed {branch}")));
        Ok(())
    } else {
        let stderr = out.stderr_text();
        let origin = origin_tip(runner, cwd, branch, cancellation).await;
        Err(PushRefusal {
            foreign: pushed_by_another(&stderr, origin.as_deref(), remote_tip),
            error: format!(
                "push {branch}: {}",
                process_message(&wt_platform::process::ProcessError::Exit {
                    program: "git".into(),
                    code: out.status.code(),
                    stderr,
                    stdout: out.stdout_text()
                })
            ),
        })
    }
}

/// Whether a refused push must be read as protecting someone else's work.
/// Only origin's own answer clears it: the branch there is provably still at
/// the lease value (`origin`, read after the refusal), and git did not name
/// the lease. A tip that differs or could not be read is another writer's,
/// whatever git said; the wording (read untranslated) only adds to that.
fn pushed_by_another(stderr: &str, origin: Option<&str>, lease: &str) -> bool {
    origin != Some(lease)
        || ["stale info", "incorrect old value provided", "but expected"]
            .iter()
            .any(|marker| stderr.contains(marker))
}

/// Origin's tip of `branch` now, or `None` when it cannot be read or the
/// branch is gone there.
async fn origin_tip(
    runner: &ProcessRunner,
    cwd: &Path,
    branch: &str,
    cancellation: &CancellationToken,
) -> Option<String> {
    let out = run_git_plain(
        runner,
        cwd,
        ["ls-remote", "origin", &format!("refs/heads/{branch}")],
        cancellation,
    )
    .await
    .ok()?;
    if !out.status.success() {
        return None;
    }
    out.stdout_text().lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name.trim() == format!("refs/heads/{branch}")).then(|| sha.trim().to_owned())
    })
}

/// Whether `remote_tip` is work the local branch already holds or once held.
/// The lease value is read straight after a fetch, so it always matches and
/// cannot tell a remote-only commit (a suggestion, a bot fix, a push from
/// another host) from the tip this checkout pushed. An interrupted restack or
/// a local amend leaves the remote on an earlier value of the branch, which
/// its reflog still names; `--force-if-includes` applies the same rule but is
/// ignored when the lease names an explicit value.
async fn local_branch_had(
    runner: &ProcessRunner,
    cwd: &Path,
    branch: &str,
    local_tip: &str,
    remote_tip: &str,
    cancellation: &CancellationToken,
) -> Result<bool, StackError> {
    if is_ancestor(runner, cwd, remote_tip, local_tip, cancellation).await? {
        return Ok(true);
    }
    let reflog = run_git(
        runner,
        cwd,
        [
            "reflog",
            "show",
            "--format=%H",
            &format!("refs/heads/{branch}"),
        ],
        cancellation,
    )
    .await?;
    Ok(reflog.status.success()
        && reflog
            .stdout_text()
            .lines()
            .any(|entry| entry.trim() == remote_tip))
}

/// The most stops one replay continues through on recorded resolutions.
const RECORDED_RESOLUTION_STOPS: usize = 64;

/// The paths Git said it settled from a recording when a rebase stopped:
/// `Resolved '<path>' using previous resolution.`, or `Staged` with
/// `rerere.autoupdate`. A name Git had to quote does not match its plain
/// form, which reads as not settled.
fn settled_from_recordings(stopped: &str) -> BTreeSet<&str> {
    stopped
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let rest = line
                .strip_prefix("Resolved '")
                .or_else(|| line.strip_prefix("Staged '"))?;
            rest.strip_suffix("' using previous resolution.")
        })
        .collect()
}

/// Carry a stopped rebase on while Git's recorded resolutions settle every
/// conflict of each stop. Only where the repository has `rerere.enabled`: a
/// conflict someone already resolved by hand, met again unchanged (the base
/// moved again mid-resolution, or each member of a stack hits it), then
/// replays without a second person.
///
/// Every conflicted path needs Git's own word that a recording settled it.
/// An empty `rerere remaining` is not that: rerere does not track a
/// conflict without markers (a binary file both sides changed), and adding
/// such a path would keep one side and drop the other. `stopped` is what
/// the rebase printed when it stopped. `false` leaves the rebase in
/// progress for the caller to abort, which restores the branch whole.
async fn continue_with_recorded_resolutions(
    runner: &ProcessRunner,
    cwd: &Path,
    step: &StackStep,
    stopped: String,
    cancellation: &CancellationToken,
    on_event: &mut (dyn FnMut(StackEvent) + Send),
) -> Result<bool, StackError> {
    let enabled = run_git(
        runner,
        cwd,
        ["config", "--type=bool", "--get", "rerere.enabled"],
        cancellation,
    )
    .await?;
    if !enabled.status.success() || enabled.stdout_text().trim() != "true" {
        return Ok(false);
    }
    let mut stopped = stopped;
    for _ in 0..RECORDED_RESOLUTION_STOPS {
        let unmerged = run_git(
            runner,
            cwd,
            ["diff", "--name-only", "--diff-filter=U", "-z"],
            cancellation,
        )
        .await?;
        let names = unmerged
            .stdout
            .split(|byte| *byte == 0)
            .filter(|value| !value.is_empty())
            .map(|value| String::from_utf8_lossy(value).into_owned())
            .collect::<Vec<_>>();
        if !unmerged.status.success() || names.is_empty() {
            return Ok(false);
        }
        let settled = settled_from_recordings(&stopped);
        if !names.iter().all(|name| settled.contains(name.as_str())) {
            return Ok(false);
        }
        let remaining = run_git(runner, cwd, ["rerere", "remaining"], cancellation).await?;
        if !remaining.status.success() || !remaining.stdout_text().trim().is_empty() {
            return Ok(false);
        }
        let mut add = vec!["add".to_owned(), "--".to_owned()];
        add.extend(names.iter().cloned());
        if !run_git(runner, cwd, add, cancellation)
            .await?
            .status
            .success()
        {
            return Ok(false);
        }
        on_event(StackEvent::Log(format!(
            "{}: reused recorded resolutions for {}",
            step.branch,
            names.join(", ")
        )));
        let continued = run_git_plain(
            runner,
            cwd,
            ["-c", "core.editor=true", "rebase", "--continue"],
            cancellation,
        )
        .await?;
        if continued.status.success() {
            return Ok(true);
        }
        if !rebase_in_progress(runner, step, cancellation).await? {
            return Ok(false);
        }
        stopped = format!("{}\n{}", continued.stdout_text(), continued.stderr_text());
    }
    Ok(false)
}

async fn abort_rebase(runner: &ProcessRunner, cwd: &Path) -> bool {
    let cleanup = CancellationToken::new();
    for _ in 0..4 {
        let _ = run_git(runner, cwd, ["rebase", "--abort"], &cleanup).await;
        let merge = run_git(
            runner,
            cwd,
            ["rev-parse", "--git-path", "rebase-merge"],
            &cleanup,
        )
        .await;
        let apply = run_git(
            runner,
            cwd,
            ["rev-parse", "--git-path", "rebase-apply"],
            &cleanup,
        )
        .await;
        let mut active = false;
        for output in [merge, apply].into_iter().flatten() {
            if output.status.success()
                && tokio::fs::try_exists(cwd.join(output.stdout_text().trim()))
                    .await
                    .unwrap_or(true)
            {
                active = true;
            }
        }
        if !active {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    false
}

async fn delete_backup(
    runner: &ProcessRunner,
    cwd: &Path,
    reference: &str,
    cancellation: &CancellationToken,
) {
    let _ = run_git(runner, cwd, ["branch", "-D", reference], cancellation).await;
}

async fn prune_superseded_backups(
    runner: &ProcessRunner,
    cwd: &Path,
    branch: &str,
    on_event: &mut (dyn FnMut(StackEvent) + Send),
) {
    let Ok(refs) = run_git(
        runner,
        cwd,
        [
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/backup/",
        ],
        &CancellationToken::new(),
    )
    .await
    else {
        return;
    };
    let stale = refs
        .stdout_text()
        .lines()
        .filter(|reference| backup_owner(reference) == Some(branch))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for reference in &stale {
        let _ = run_git(
            runner,
            cwd,
            ["branch", "-D", reference],
            &CancellationToken::new(),
        )
        .await;
    }
    if !stale.is_empty() {
        on_event(StackEvent::Log(format!(
            "pruned {} stale backup(s) of {branch}",
            stale.len()
        )));
    }
}

async fn retarget_if_needed(
    runner: &ProcessRunner,
    github: &GithubClient,
    step: &StackStep,
    expected_base: &str,
    cancellation: &CancellationToken,
    on_event: &mut (dyn FnMut(StackEvent) + Send),
) -> Result<(), StackError> {
    // The branch is already replayed and pushed; an unreadable PR leaves its
    // base for the user rather than abandoning the rest of the chain.
    let pr = match github.view_pr(&step.branch, cancellation).await {
        Ok(Some(pr)) => pr,
        Ok(None) => return Ok(()),
        Err(_) if cancellation.is_cancelled() => return Err(StackError::Cancelled),
        Err(error) => {
            on_event(StackEvent::Log(format!(
                "warning: could not read {}'s PR to retarget its base to {expected_base}: {error}",
                step.branch
            )));
            return Ok(());
        }
    };
    if pr.state == "CLOSED" && pr.base_ref_name != expected_base {
        if git_sha(
            runner,
            Path::new(&step.worktree_path),
            &format!("origin/{}", pr.base_ref_name),
            cancellation,
        )
        .await?
        .is_none()
        {
            on_event(StackEvent::Attention(format!(
                "{}: PR #{} was closed when its base was deleted; branch is restacked onto {expected_base}; open a fresh PR",
                step.branch, pr.number
            )));
        }
        return Ok(());
    }
    if pr.state != "OPEN" || pr.base_ref_name == expected_base {
        return Ok(());
    }
    let result = github
        .retarget_pr_base(pr.number, expected_base, cancellation)
        .await;
    if result.is_ok() {
        on_event(StackEvent::Log(format!(
            "retargeted PR #{} base to {expected_base}",
            pr.number
        )));
    } else {
        on_event(StackEvent::Log(format!(
            "warning: could not retarget PR #{} base: {}",
            pr.number,
            result.error.unwrap_or_default()
        )));
    }
    Ok(())
}

fn looks_like_lock_error(message: &str) -> bool {
    message.contains("another git process")
        || (message.contains("unable to create") && message.contains(".lock"))
}

fn short(sha: &str) -> &str {
    sha.get(..9).unwrap_or(sha)
}

#[cfg(test)]
mod tests {
    use super::pushed_by_another;

    /// Only origin's answer that the branch is still at the lease makes a
    /// refused push a plain one, whatever language git spoke.
    #[test]
    fn a_refused_push_is_someone_elses_unless_origin_still_holds_the_lease() {
        let german = "! [abgelehnt]        child -> child (veraltete Information)";
        assert!(pushed_by_another(german, Some("other"), "lease"));
        assert!(pushed_by_another(german, None, "lease"));
        assert!(!pushed_by_another(
            "remote: Zugriff verweigert",
            Some("lease"),
            "lease"
        ));
        assert!(pushed_by_another(
            "! [rejected] (stale info)",
            Some("lease"),
            "lease"
        ));
    }
}
