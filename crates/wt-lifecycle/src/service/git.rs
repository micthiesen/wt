//! Git and other external commands, run on the service's process runner.

use super::*;

/// `git worktree add` writes a whole checkout, and several creations at
/// once on a large repository each take minutes of disk time.
const WORKTREE_ADD_TIMEOUT: Duration = Duration::from_secs(5 * 60);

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
                "check Git ref",
            )
            .await?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) | Some(128) => Ok(false),
            _ => Err(process_error(
                "check Git ref",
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
        operation: &'static str,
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
        operation: &'static str,
    ) -> Result<Vec<u8>, LifecycleError> {
        let output = self.run_git_raw(cwd, args, cancellation, operation).await?;
        output
            .checked("git")
            .map(|output| output.stdout)
            .map_err(|source| process_error(operation, cwd, source))
    }

    /// Git's whole output whatever its exit status, for callers that read the
    /// status as an answer. `operation` also picks the runner lane, the
    /// timeout and the creation trace phase.
    pub(super) async fn run_git_raw(
        &self,
        cwd: &Path,
        args: impl IntoIterator<Item = impl Into<OsString>>,
        cancellation: &CancellationToken,
        operation: &'static str,
    ) -> Result<wt_platform::process::ProcessOutput, LifecycleError> {
        let mut spec = git_spec(cwd, args.into_iter().map(Into::into).collect());
        if operation == "create Git worktree" {
            spec.timeout = WORKTREE_ADD_TIMEOUT;
        }
        let phase = match operation {
            "refresh copied Git index" => Some("copied-index-refresh"),
            "switch Rift clone branch" | "create branch in Rift clone" => {
                Some("rift-branch-checkout")
            }
            "create Git worktree" => Some("git-worktree-checkout"),
            "fetch stacked base into Rift clone" => Some("rift-stacked-base-fetch"),
            _ => None,
        }
        .map(|phase| crate::creation_trace::CreationPhase::new(cwd, phase));
        let runner = match operation {
            "create Git worktree" | "switch Rift clone branch" | "create branch in Rift clone" => {
                self.runner.heavy()
            }
            "fetch stacked base into Rift clone" | "fetch reviewed pull-request head" => {
                self.runner.bulk()
            }
            _ => self.runner.clone(),
        };
        let result = runner.run(spec, cancellation).await;
        if let Some(phase) = phase {
            phase.process(&result, operation == "refresh copied Git index");
        }
        result.map_err(|source| process_error(operation, cwd, source))
    }

    pub(super) async fn run_external<const N: usize>(
        &self,
        program: &OsString,
        cwd: &Path,
        args: [&str; N],
        cancellation: &CancellationToken,
        operation: &'static str,
    ) -> Result<(), LifecycleError> {
        let mut spec = CommandSpec::new(program.clone()).args(args);
        spec.cwd = Some(cwd.to_path_buf());
        spec.timeout = PROCESS_TIMEOUT;
        spec.output_limit = PROCESS_OUTPUT_LIMIT;
        let output = self
            .runner
            .run(spec, cancellation)
            .await
            .map_err(|source| process_error(operation, cwd, source))?;
        output
            .checked(program)
            .map(|_| ())
            .map_err(|source| process_error(operation, cwd, source))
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
