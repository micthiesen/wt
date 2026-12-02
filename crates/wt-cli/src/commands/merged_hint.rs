//! The one line that tells a worktree its pull request merged, so more work
//! there belongs to the next PR (`wt next`). `wt status` prints it and the
//! Claude Code hook returns it after a `git commit`. It is read only from
//! what this machine already holds, the worktree's recorded history and Git,
//! never GitHub: a hint costs no request, and says nothing when that record
//! does not settle it.

use std::path::Path;

use serde_json::Value;
use wt_app_core::context::AppContext;
use wt_core::{PrChange, WorktreeEvent, WorktreeEventKind};
use wt_ops::commands::resolve::run_git;
use wt_vcs::WorktreeRecord;

/// As many events as the landing's own history proof reads.
const HISTORY_EVENTS: usize = 200;

/// What merged, as far as the hint can name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Merged {
    Pr(u64),
    /// Landed with no pull request on record, by Git ancestry alone.
    Branch(String),
}

impl Merged {
    pub(crate) fn hint(&self) -> String {
        let what = match self {
            Self::Pr(number) => format!("PR #{number} merged"),
            Self::Branch(branch) => format!("{branch} landed"),
        };
        format!("{what}; more work here starts the next PR: wt next --title \"<outcome>\"")
    }
}

/// The pull request the history says merged last: the newest pull request
/// event is that merge (no newer PR was opened or reopened since), and the
/// landing was seen at a recorded head.
fn recorded_merge(events: &[WorktreeEvent]) -> Option<(u64, &str)> {
    let (number, change) = events.iter().rev().find_map(|event| match &event.event {
        WorktreeEventKind::Pr { number, change } => Some((*number, *change)),
        _ => None,
    })?;
    let head = events.iter().rev().find_map(|event| match &event.event {
        WorktreeEventKind::Landed {
            head: Some(head), ..
        } => Some(head.as_str()),
        _ => None,
    })?;
    (change == PrChange::Merged).then_some((number, head))
}

/// The merged pull request `row` is still on, from its recorded history.
///
/// The merged head must be in HEAD, so commits made on top of it after the
/// merge still count (the landing proper stops at the first one), and must
/// not be in the recorded fork base: after `wt next` the base is the trunk
/// tip that already holds that work, and the new branch's PR is another one.
/// Without a fork base, a history or a Git answer, there is no hint.
pub(crate) async fn merged_pr(
    ctx: &AppContext,
    row: &WorktreeRecord,
    state: &Value,
) -> Option<u64> {
    merged_head(ctx, row, state).await.map(|(number, _)| number)
}

/// [`merged_pr`] with the head it landed at, which `wt next` carries the
/// commits above to the next branch from.
pub(crate) async fn merged_head(
    ctx: &AppContext,
    row: &WorktreeRecord,
    state: &Value,
) -> Option<(u64, String)> {
    if row.is_main {
        return None;
    }
    let slug = row.target.slug().to_owned();
    let base = state["slugs"][slug.as_str()]["baseSha"]
        .as_str()
        .filter(|sha| !sha.is_empty())?
        .to_owned();
    let events = ctx
        .database
        .call(move |store| Ok(store.read_worktree_events(&slug, HISTORY_EVENTS)?))
        .await
        .ok()?;
    let (number, head) = recorded_merge(&events)?;
    let path = Path::new(&row.target.path);
    let ours =
        is_ancestor(ctx, path, head, "HEAD").await? && !is_ancestor(ctx, path, head, &base).await?;
    ours.then(|| (number, head.to_owned()))
}

async fn is_ancestor(ctx: &AppContext, path: &Path, ancestor: &str, of: &str) -> Option<bool> {
    let output = run_git(ctx, path, ["merge-base", "--is-ancestor", ancestor, of])
        .await
        .ok()?;
    match output.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Print the hint on stderr, where it does not mix with what a reader parses.
pub(crate) fn print(merged: Option<&Merged>) {
    if let Some(merged) = merged {
        eprintln!("{}", merged.hint());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_app_core::test_support::CommandFixture;
    use wt_core::LandedOn;

    async fn git(ctx: &AppContext, args: &[&str]) -> String {
        let output = run_git(ctx, &ctx.cwd, args.iter().copied()).await.unwrap();
        assert!(output.status.success(), "git {args:?}");
        output.stdout_text().trim().to_owned()
    }

    async fn commit(ctx: &AppContext, text: &str) -> String {
        std::fs::write(ctx.cwd.join("work.txt"), text).unwrap();
        git(ctx, &["add", "work.txt"]).await;
        git(ctx, &["commit", "-m", text]).await;
        git(ctx, &["rev-parse", "HEAD"]).await
    }

    async fn record(ctx: &AppContext, event: WorktreeEventKind) {
        ctx.database
            .call(move |store| Ok(store.append_worktree_event("one", 1, &event)?))
            .await
            .unwrap();
    }

    async fn set_base(ctx: &AppContext, sha: &str) {
        let sha = sha.to_owned();
        ctx.database
            .call(move |store| Ok(store.set_slug_base("one", Some(("main", Some(&sha))))?))
            .await
            .unwrap();
    }

    async fn merged(ctx: &AppContext) -> Option<u64> {
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let row = wt_ops::commands::resolve::resolve_named_worktree(ctx, "one")
            .await
            .unwrap();
        merged_pr(ctx, &row, &state).await
    }

    fn landed(head: &str) -> WorktreeEventKind {
        WorktreeEventKind::Landed {
            on: LandedOn::Base,
            head: Some(head.to_owned()),
            landed_at_ms: None,
        }
    }

    fn pr(number: u64, change: PrChange) -> WorktreeEventKind {
        WorktreeEventKind::Pr { number, change }
    }

    #[tokio::test]
    async fn a_recorded_merge_hints_until_the_next_pr_and_nothing_else_does() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let anchor = git(ctx, &["rev-parse", "HEAD"]).await;
        let head = commit(ctx, "feature work\n").await;
        // No fork base: unknown, no hint.
        record(ctx, pr(42, PrChange::Opened)).await;
        record(ctx, landed(&head)).await;
        assert_eq!(merged(ctx).await, None);
        set_base(ctx, &anchor).await;
        // The pull request is still open.
        assert_eq!(merged(ctx).await, None);

        record(ctx, pr(42, PrChange::Merged)).await;
        assert_eq!(merged(ctx).await, Some(42));
        assert_eq!(
            Merged::Pr(42).hint(),
            "PR #42 merged; more work here starts the next PR: wt next --title \"<outcome>\""
        );
        // Commits on top of the merged head are still on the merged branch.
        commit(ctx, "more work on the merged branch\n").await;
        assert_eq!(merged(ctx).await, Some(42));

        // A newer pull request from the branch is the current one.
        record(ctx, pr(43, PrChange::Opened)).await;
        assert_eq!(merged(ctx).await, None);
        record(ctx, pr(43, PrChange::Closed)).await;
        assert_eq!(merged(ctx).await, None);
        record(ctx, pr(42, PrChange::Merged)).await;
        assert_eq!(merged(ctx).await, Some(42));

        // After `wt next` the fork base is a trunk tip that holds the merged
        // work: the next PR's commits are not the merged one's.
        let tip = git(ctx, &["rev-parse", "HEAD"]).await;
        set_base(ctx, &tip).await;
        assert_eq!(merged(ctx).await, None);
        set_base(ctx, &anchor).await;
        // A branch that does not hold the merged head (a squash merge's
        // next branch, cut from trunk) is not on it either.
        git(ctx, &["switch", "-q", "-c", "feature/one-2", &anchor]).await;
        assert_eq!(merged(ctx).await, None);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_merge_without_a_recorded_head_or_history_says_nothing() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let anchor = git(ctx, &["rev-parse", "HEAD"]).await;
        commit(ctx, "feature work\n").await;
        set_base(ctx, &anchor).await;
        assert_eq!(merged(ctx).await, None);
        record(ctx, pr(42, PrChange::Merged)).await;
        record(
            ctx,
            WorktreeEventKind::Landed {
                on: LandedOn::Base,
                head: None,
                landed_at_ms: None,
            },
        )
        .await;
        assert_eq!(merged(ctx).await, None);
        // A head Git does not know is no answer.
        record(ctx, landed(&"0".repeat(40))).await;
        assert_eq!(merged(ctx).await, None);
        fixture.close().await.unwrap();
    }
}
