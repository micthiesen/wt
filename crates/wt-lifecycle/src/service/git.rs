//! Git and other external commands, run on the service's process runner.

use super::*;

/// `git worktree add` writes a whole checkout, and several creations at
/// once on a large repository each take minutes of disk time.
const WORKTREE_ADD_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// A Git command the service runs: its wording in errors, and how it runs.
/// The lane, timeout and trace phase hang off the operation rather than its
/// wording, so rewording a message cannot move a checkout off its lane.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GitOp {
    CheckGitRef,
    ResolveGitRef,
    ValidateBranchName,
    FetchReviewedPullRequestHead,
    RecordForkPoint,
    RecordReviewBranchForkPoint,
    RecordAdoptedBranchForkPoint,
    CreateGitWorktree,
    CheckBranchUpstream,
    SetBranchUpstream,
    ReadGitHubMergeBase,
    SetGitHubMergeBase,
    ReadGitWorktreeLocks,
    UnlockInterruptedGitWorktree,
    PruneAfterFailedCreation,
    RemoveBranchAfterFailedCreation,
    PruneGitWorktreeMetadata,
    ReadOriginDefaultBranch,
    DeleteWorktreeBranch,
    RevalidatePublishedRemovalBase,
    ReadOtherBranchTip,
    #[cfg(test)]
    Probe,
}

/// Such a write takes milliseconds; a lock that stays is a dead command's,
/// which the error then names.
const CONFIG_LOCK_WAIT: Duration = Duration::from_secs(5);
const CONFIG_LOCK_POLL: Duration = Duration::from_millis(50);

/// Which handle on the service's runner a Git command takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GitLane {
    Shared,
    Heavy,
    Bulk,
}

/// The creation trace phase a Git command is timed as.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TracePhase {
    pub(super) name: &'static str,
    /// Exit 1 is an answer, not a failure (`git update-index --refresh`
    /// reports stale entries that way).
    pub(super) exit_one_succeeds: bool,
}

impl GitOp {
    pub(super) const fn text(self) -> &'static str {
        match self {
            Self::CheckGitRef => "check Git ref",
            Self::ResolveGitRef => "resolve Git ref",
            Self::ValidateBranchName => "validate branch name",
            Self::FetchReviewedPullRequestHead => "fetch reviewed pull-request head",
            Self::RecordForkPoint => "record fork point",
            Self::RecordReviewBranchForkPoint => "record review branch fork point",
            Self::RecordAdoptedBranchForkPoint => "record adopted branch fork point",
            Self::CreateGitWorktree => "create Git worktree",
            Self::CheckBranchUpstream => "check branch upstream",
            Self::SetBranchUpstream => "set branch upstream",
            Self::ReadGitHubMergeBase => "read GitHub merge base",
            Self::SetGitHubMergeBase => "set GitHub merge base",
            Self::ReadGitWorktreeLocks => "read Git worktree locks",
            Self::UnlockInterruptedGitWorktree => "unlock interrupted Git worktree",
            Self::PruneAfterFailedCreation => "prune Git worktree metadata after failed creation",
            Self::RemoveBranchAfterFailedCreation => "remove branch after failed creation",
            Self::PruneGitWorktreeMetadata => "prune Git worktree metadata",
            Self::ReadOriginDefaultBranch => "read origin's default branch",
            Self::DeleteWorktreeBranch => "delete worktree branch",
            Self::RevalidatePublishedRemovalBase => "revalidate published removal base",
            Self::ReadOtherBranchTip => "read other branch tip",
            #[cfg(test)]
            Self::Probe => "probe",
        }
    }

    pub(super) const fn lane(self) -> GitLane {
        match self {
            Self::CreateGitWorktree => GitLane::Heavy,
            Self::FetchReviewedPullRequestHead => GitLane::Bulk,
            _ => GitLane::Shared,
        }
    }

    pub(super) const fn timeout(self) -> Duration {
        match self {
            Self::CreateGitWorktree => WORKTREE_ADD_TIMEOUT,
            _ => PROCESS_TIMEOUT,
        }
    }

    /// Whether it only sets keys in the repository's configuration, so that
    /// running it again does no harm.
    const fn sets_config(self) -> bool {
        matches!(self, Self::SetBranchUpstream | Self::SetGitHubMergeBase)
    }

    pub(super) const fn phase(self) -> Option<TracePhase> {
        let (name, exit_one_succeeds) = match self {
            Self::CreateGitWorktree => ("git-worktree-checkout", false),
            _ => return None,
        };
        Some(TracePhase {
            name,
            exit_one_succeeds,
        })
    }
}

impl LifecycleService {
    pub(super) async fn ref_exists(
        &self,
        cwd: &Path,
        reference: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, LifecycleError> {
        let commit_ref = format!("{reference}^{{commit}}");
        let output = self
            .run_git_raw(
                cwd,
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &commit_ref,
                ],
                cancellation,
                GitOp::CheckGitRef,
            )
            .await?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) | Some(128) => Ok(false),
            _ => Err(process_error(
                GitOp::CheckGitRef.text(),
                cwd,
                output.checked("git").unwrap_err(),
            )),
        }
    }

    pub(super) async fn checked_text(
        &self,
        cwd: &Path,
        args: impl IntoIterator<Item = impl Into<OsString>>,
        cancellation: &CancellationToken,
        operation: GitOp,
    ) -> Result<String, LifecycleError> {
        let output = self.run_git(cwd, args, cancellation, operation).await?;
        Ok(String::from_utf8_lossy(&output).trim().to_owned())
    }

    /// Git's stdout, with a failed exit as an error naming `operation`.
    pub(super) async fn run_git(
        &self,
        cwd: &Path,
        args: impl IntoIterator<Item = impl Into<OsString>>,
        cancellation: &CancellationToken,
        operation: GitOp,
    ) -> Result<Vec<u8>, LifecycleError> {
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        // Git gives up at once on a configuration another command is writing,
        // as when two worktrees are created together.
        let deadline = tokio::time::Instant::now() + CONFIG_LOCK_WAIT;
        let output = loop {
            let output = self
                .run_git_raw(cwd, args.clone(), cancellation, operation)
                .await?;
            let locked = !output.status.success()
                && operation.sets_config()
                && output.stderr_text().contains("could not lock config file");
            if !locked || tokio::time::Instant::now() >= deadline {
                break output;
            }
            tokio::time::sleep(CONFIG_LOCK_POLL).await;
        };
        output
            .checked("git")
            .map(|output| output.stdout)
            .map_err(|source| process_error(operation.text(), cwd, source))
    }

    /// Git's whole output whatever its exit status, for callers that read the
    /// status as an answer.
    pub(super) async fn run_git_raw(
        &self,
        cwd: &Path,
        args: impl IntoIterator<Item = impl Into<OsString>>,
        cancellation: &CancellationToken,
        operation: GitOp,
    ) -> Result<wt_platform::process::ProcessOutput, LifecycleError> {
        let mut spec = git_spec(cwd, args.into_iter().map(Into::into).collect());
        spec.timeout = operation.timeout();
        let phase = operation.phase().map(|phase| {
            (
                crate::creation_trace::CreationPhase::new(cwd, phase.name),
                phase.exit_one_succeeds,
            )
        });
        let runner = match operation.lane() {
            GitLane::Shared => self.runner.clone(),
            GitLane::Heavy => self.runner.heavy(),
            GitLane::Bulk => self.runner.bulk(),
        };
        let result = runner.run(spec, cancellation).await;
        if let Some((phase, exit_one_succeeds)) = phase {
            phase.process(&result, exit_one_succeeds);
        }
        result.map_err(|source| process_error(operation.text(), cwd, source))
    }
}

pub(super) fn git_spec(cwd: &Path, args: Vec<OsString>) -> CommandSpec {
    let mut spec = CommandSpec::new("git");
    spec.args = args;
    spec.cwd = Some(cwd.to_path_buf());
    spec.env = vec![
        ("GIT_OPTIONAL_LOCKS".into(), Some("0".into())),
        ("GIT_TERMINAL_PROMPT".into(), Some("0".into())),
        ("LC_ALL".into(), Some("C".into())),
    ];
    spec.timeout = PROCESS_TIMEOUT;
    spec.output_limit = PROCESS_OUTPUT_LIMIT;
    spec
}

pub(super) fn args<const N: usize>(values: [&str; N]) -> Vec<OsString> {
    values.into_iter().map(Into::into).collect()
}

#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;
