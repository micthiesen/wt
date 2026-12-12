//! Bring a worktree nobody has worked in up to the branch it is based on,
//! before its agent starts. A stack is created up front and its members
//! start days apart, each on a checkout that predates its parent's work; a
//! restack would replay the whole stack and stop on a sibling's uncommitted
//! changes.
use std::path::Path;

use anyhow::{Context, Result};
use wt_platform::lock::FileLock;

use crate::commands::resolve::run_git;
use wt_app_core::{
    context::AppContext,
    harness::{AgentRoute, AgentTargetKind},
};

/// Fast-forwards the worktree `slug` to its recorded base when it is
/// unstarted: its head is still its recorded fork point. The caller has seen
/// that it has no agent session. The new tip becomes the fork point, and the dependency install
/// runs again in the background. Returns the tip it moved to, or `None` when
/// it left the worktree alone, which is every other case: commits of its
/// own, another operation holding it, a base that is not ahead
/// or not a fast-forward, or local changes the merge would overwrite.
pub async fn unstarted(ctx: &AppContext, slug: &str) -> Result<Option<String>> {
    // A restack, a removal or a base change of this worktree owns it.
    let Some(_lock) =
        FileLock::try_acquire(&ctx.config.paths.lock_dir, slug, "catch up with the base").await?
    else {
        return Ok(None);
    };
    let inventory = ctx.repository.inventory(&ctx.cancellation).await?;
    let Some(row) = inventory
        .iter()
        .find(|row| !row.is_main && !row.detached && row.target.slug() == slug)
    else {
        return Ok(None);
    };
    let lookup = slug.to_owned();
    let state = ctx
        .database
        .call(move |store| Ok(store.read_slug_state(&lookup)?))
        .await?
        .unwrap_or_default();
    let Some(anchor) = state["baseSha"].as_str() else {
        return Ok(None);
    };
    let trunk = &ctx.config.branch.base;
    let Some(recorded) = state["baseBranch"].as_str().map(str::to_owned) else {
        return Ok(None);
    };
    let path = Path::new(&row.target.path);
    let text = |output: wt_platform::process::ProcessOutput| output.stdout_text().trim().to_owned();
    let head = text(
        run_git(ctx, path, ["rev-parse", "HEAD"])
            .await?
            .checked("git")?,
    );
    if head != anchor {
        return Ok(None);
    }
    // A parent's work is in its local branch; the trunk's is on origin.
    let candidates = if wt_core::recorded_fork_base(Some(&recorded), trunk).is_some() {
        [
            format!("refs/heads/{recorded}"),
            format!("origin/{recorded}"),
        ]
    } else {
        [
            format!("origin/{recorded}"),
            format!("refs/heads/{recorded}"),
        ]
    };
    let mut tip = None;
    for reference in candidates {
        let found = run_git(
            ctx,
            path,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
        )
        .await?;
        if found.status.success() {
            tip = Some(text(found));
            break;
        }
    }
    let Some(tip) = tip.filter(|tip| *tip != head) else {
        return Ok(None);
    };
    // Git refuses a merge that is not a fast-forward, or that would
    // overwrite a local change, and leaves the checkout as it was.
    let merged = run_git(ctx, path, ["merge", "--ff-only", "--quiet", &tip]).await?;
    if !merged.status.success() {
        tracing::info!(
            target: "wt::catch_up",
            slug,
            base = %recorded,
            "an unstarted worktree was not fast-forwarded to its base"
        );
        return Ok(None);
    }
    let (record_slug, parent, sha) = (slug.to_owned(), recorded.clone(), tip.clone());
    let advanced = ctx
        .database
        .call(move |store| Ok(store.advance_base_anchor(&record_slug, &parent, &sha)?))
        .await
        .context("record the new fork point")?;
    if !advanced {
        // Only a base change could have rewritten the record, and those
        // hold this worktree's lock.
        anyhow::bail!("the fork base of {slug} changed while it was being caught up");
    }
    let short = &tip[..tip.len().min(9)];
    tracing::info!(
        target: "wt::catch_up",
        event_source = %wt_core::worktree_target_key(&row.target),
        event_text = %format!("brought up to {recorded} ({short}) before its agent starts"),
        "unstarted worktree fast-forwarded to its base"
    );
    // The checkout's packages were installed for the old tree.
    if let Err(error) = crate::commands::new::start_install(ctx, &row.target).await {
        tracing::warn!(target: "wt::catch_up", slug, %error, "dependency install did not start");
    }
    Ok(Some(tip))
}

/// [`unstarted`] for a delivery that is about to start the worktree's first
/// session. A failure is logged and the start goes ahead on the checkout as
/// it is.
pub async fn before_start(ctx: &AppContext, route: &AgentRoute) {
    let target = &route.target;
    // An unreadable session list is not proof that nothing runs there.
    if target.remote
        || target.kind != AgentTargetKind::Worktree
        || route
            .choice
            .live
            .as_ref()
            .is_none_or(|live| !live.is_empty())
    {
        return;
    }
    if let Err(error) = unstarted(ctx, &target.slug).await {
        tracing::warn!(target: "wt::catch_up", slug = %target.slug, error = %format!("{error:#}"), "catch-up before start failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_app_core::test_support::{CommandFixture, git, git_in};

    async fn head(ctx: &AppContext, slug: &str) -> String {
        git_in(
            ctx,
            &ctx.config.paths.worktree_root.join(slug),
            &["rev-parse", "HEAD"],
        )
        .await
    }

    async fn commit(ctx: &AppContext, slug: &str, file: &str) -> String {
        let path = ctx.config.paths.worktree_root.join(slug);
        std::fs::write(path.join(file), file).unwrap();
        git_in(ctx, &path, &["add", file]).await;
        git_in(ctx, &path, &["commit", "-qm", file]).await;
        head(ctx, slug).await
    }

    async fn anchor(ctx: &AppContext, slug: &'static str) -> serde_json::Value {
        ctx.database
            .call(move |store| Ok(store.read_slug_state(slug)?))
            .await
            .unwrap()
            .unwrap()["baseSha"]
            .clone()
    }

    #[tokio::test]
    async fn an_unstarted_child_moves_to_its_parents_tip_and_a_started_one_stays() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        crate::fork_base::set(ctx, "one", Some("feature/two".into()), None)
            .await
            .unwrap();
        // Nothing to catch up with yet.
        assert_eq!(unstarted(ctx, "one").await.unwrap(), None);

        let parent = commit(ctx, "two", "parent.txt").await;
        assert_eq!(unstarted(ctx, "one").await.unwrap(), Some(parent.clone()));
        assert_eq!(head(ctx, "one").await, parent);
        assert_eq!(anchor(ctx, "one").await, parent);

        // With work of its own it is the restack's to move.
        let own = commit(ctx, "one", "child.txt").await;
        commit(ctx, "two", "more.txt").await;
        assert_eq!(unstarted(ctx, "one").await.unwrap(), None);
        assert_eq!(head(ctx, "one").await, own);
        assert_eq!(anchor(ctx, "one").await, parent);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_local_change_the_merge_would_overwrite_keeps_the_checkout() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        crate::fork_base::set(ctx, "one", Some("feature/two".into()), None)
            .await
            .unwrap();
        let before = head(ctx, "one").await;
        commit(ctx, "two", "shared.txt").await;
        let path = ctx.config.paths.worktree_root.join("one");
        std::fs::write(path.join("shared.txt"), "mine").unwrap();
        assert_eq!(unstarted(ctx, "one").await.unwrap(), None);
        assert_eq!(head(ctx, "one").await, before);
        assert_eq!(anchor(ctx, "one").await, before);
        assert_eq!(
            std::fs::read_to_string(path.join("shared.txt")).unwrap(),
            "mine"
        );
        let _ = git(ctx, &["status", "--short"]).await;
        fixture.close().await.unwrap();
    }
}
