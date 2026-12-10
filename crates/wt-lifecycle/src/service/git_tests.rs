use super::*;
use crate::service::test_support::*;

#[tokio::test]
async fn a_failed_git_command_is_an_answer_raw_and_an_error_checked() {
    let (_scratch, service, _runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let absent = "refs/heads/absent";

    let raw = service
        .run_git_raw(
            &main,
            ["rev-parse", "--verify", "--quiet", absent],
            &cancellation,
            GitOp::Probe,
        )
        .await
        .unwrap();
    assert_eq!(raw.status.code(), Some(1));

    let checked = service
        .run_git(
            &main,
            vec![
                OsString::from("rev-parse"),
                "--verify".into(),
                "--quiet".into(),
                absent.into(),
            ],
            &cancellation,
            GitOp::Probe,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            &checked,
            LifecycleError::Process {
                operation: "probe",
                path,
                source: ProcessError::Exit { code: Some(1), .. },
            } if path == &main
        ),
        "{checked:?}"
    );

    let head = service
        .checked_text(&main, ["rev-parse", "HEAD"], &cancellation, GitOp::Probe)
        .await
        .unwrap();
    assert!(valid_object_id(&head), "{head:?}");
}

/// The lane, timeout and trace phase each operation had when they were
/// chosen by matching its wording, kept as that match was written.
fn chosen_by_wording(operation: &str) -> (GitLane, Duration, Option<TracePhase>) {
    let timeout = if operation == "create Git worktree" {
        WORKTREE_ADD_TIMEOUT
    } else {
        PROCESS_TIMEOUT
    };
    let phase = match operation {
        "refresh copied Git index" => Some("copied-index-refresh"),
        "switch Rift clone branch" | "create branch in Rift clone" => Some("rift-branch-checkout"),
        "create Git worktree" => Some("git-worktree-checkout"),
        "fetch stacked base into Rift clone" => Some("rift-stacked-base-fetch"),
        _ => None,
    }
    .map(|name| TracePhase {
        name,
        exit_one_succeeds: operation == "refresh copied Git index",
    });
    let lane = match operation {
        "create Git worktree" | "switch Rift clone branch" | "create branch in Rift clone" => {
            GitLane::Heavy
        }
        "fetch stacked base into Rift clone" | "fetch reviewed pull-request head" => GitLane::Bulk,
        _ => GitLane::Shared,
    };
    (lane, timeout, phase)
}

#[test]
fn every_git_operation_runs_as_its_wording_used_to_choose() {
    use GitOp::*;
    let all = [
        CheckGitRef,
        ResolveGitRef,
        ValidateBranchName,
        FetchReviewedPullRequestHead,
        RecordForkPoint,
        RecordReviewBranchForkPoint,
        RecordAdoptedBranchForkPoint,
        CreateGitWorktree,
        RefreshCopiedGitIndex,
        FetchStackedBaseIntoRiftClone,
        SwitchRiftCloneBranch,
        CreateBranchInRiftClone,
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
        Probe,
    ];
    for op in all {
        assert_eq!(
            (op.lane(), op.timeout(), op.phase()),
            chosen_by_wording(op.text()),
            "{op:?}"
        );
    }
    let texts: BTreeSet<_> = all.iter().map(|op| op.text()).collect();
    assert_eq!(texts.len(), all.len(), "two operations share a wording");
    // Only these leave the shared lane or the default timeout.
    let special: Vec<_> = all
        .into_iter()
        .filter(|op| op.lane() != GitLane::Shared || op.timeout() != PROCESS_TIMEOUT)
        .collect();
    assert_eq!(
        special,
        [
            FetchReviewedPullRequestHead,
            CreateGitWorktree,
            FetchStackedBaseIntoRiftClone,
            SwitchRiftCloneBranch,
            CreateBranchInRiftClone,
        ]
    );
}
