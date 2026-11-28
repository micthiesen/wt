use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Context, Result};
use clap::Args;
use wt_lifecycle::RemoveOptions;

use crate::{commands::resolve::resolve_exact_worktree, lifecycle_ops};
use wt_app_core::context::AppContext;

#[derive(Debug, Clone, Args, Default)]
pub struct RemoveArgs {
    /// Worktree slug or branch; omit to pick interactively (needs a TTY).
    #[arg(value_name = "SLUG")]
    pub slug: Option<String>,
    /// Skip confirmations.
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Discard work that would otherwise block removal: uncommitted or
    /// unpushed work, a stopped rebase/merge/cherry-pick, or an outstanding
    /// post-merge verification.
    #[arg(long)]
    pub force: bool,
    /// Destroy the SST stage (default: prompt when it looks deployed).
    #[arg(long, conflicts_with = "no_destroy_stage")]
    pub destroy_stage: bool,
    /// Keep the SST stage (default: prompt when it looks deployed).
    #[arg(long, conflicts_with = "destroy_stage")]
    pub no_destroy_stage: bool,
    /// Delete the branch; already the default, so this changes nothing.
    #[arg(long, conflicts_with = "keep_branch")]
    pub delete_branch: bool,
    /// Keep the branch instead of deleting it.
    #[arg(long, conflicts_with = "delete_branch")]
    pub keep_branch: bool,
    /// Remove as a background job (watch with `wt logs <slug>`).
    #[arg(short = 'b', long)]
    pub background: bool,
}

pub async fn run(ctx: &AppContext, args: &RemoveArgs) -> Result<i32> {
    let record = if let Some(slug) = &args.slug {
        match resolve_exact_worktree(ctx, slug).await {
            Ok(record) => record,
            Err(error) => {
                // A removal that failed after Git let go of the checkout
                // still has its record; this is how it is retried.
                if let Some(left) = left_removal_named(ctx, slug).await? {
                    return finish_left(ctx, &left).await;
                }
                eprintln!("{error}");
                return Ok(1);
            }
        }
    } else {
        let rows = ctx
            .repository
            .inventory(&ctx.cancellation)
            .await?
            .into_iter()
            .filter(|record| !record.is_main)
            .collect::<Vec<_>>();
        if rows.is_empty() {
            println!("No worktrees to remove.");
            return Ok(0);
        }
        if !std::io::stdin().is_terminal() {
            eprintln!("Picking a worktree requires a TTY.");
            return Ok(2);
        }
        let choices = rows
            .iter()
            .map(|row| format!("{}  {}", row.target.slug(), row.target.branch))
            .collect::<Vec<_>>();
        let Some(index) =
            wt_app_core::prompt::pick(&choices, "Remove which worktree?", &ctx.cancellation)
                .await?
        else {
            return Ok(0);
        };
        rows[index].clone()
    };
    if record.is_main {
        eprintln!("cannot remove the configured main clone");
        return Ok(1);
    }

    let plans = lifecycle_ops::plan(ctx, vec![record.clone()]).await?;
    if let Some(warning) = plans.warning {
        eprintln!("warning: {warning}");
    }
    let plan = plans
        .rows
        .into_iter()
        .next()
        .context("worktree disappeared")?;

    let mut destroy_stage = args.destroy_stage;
    if args.no_destroy_stage {
        destroy_stage = false;
    } else if !args.destroy_stage && plan.destroy_stage {
        if args.yes {
            destroy_stage = true;
        } else if std::io::stdin().is_terminal() {
            destroy_stage = wt_app_core::prompt::confirm(
                &format!(
                    "Stage {} looks deployed. Run `pnpm sst remove`? [Y/n] ",
                    record.target.stage
                ),
                true,
                &ctx.cancellation,
            )
            .await?;
        } else {
            println!(
                "Skipping sst remove for {} (non-interactive; pass --destroy-stage to run it)",
                record.target.stage
            );
        }
    }
    if args.background {
        let job = super::_destroy::start_remove(
            ctx,
            &record,
            super::_destroy::DestroyOptions {
                force: args.force,
                delete_branch: !args.keep_branch,
                landed: plan.landed,
                destroy_stage,
                expected_revision: Some(plan.revision),
                removed_snapshot: Some(plan.removed_snapshot.clone()),
            },
        )
        .await?;
        println!("✓ removal queued for {} (job {job})", record.target.slug());
        return Ok(0);
    }
    let service = lifecycle_ops::service(ctx)?;
    let dev_port = crate::host_cleanup::stored_dev_port(ctx, record.target.slug()).await;
    // Shown as removing while it runs, as a TUI removal is. One the plan
    // already refuses is not begun: a refusal is no failed removal.
    let shown = if plan.hazards.is_empty() || args.force {
        match super::_destroy::begin_foreground(ctx, &record, plan.landed).await? {
            Some(shown) => Some(shown),
            None => {
                eprintln!("Failed: another removal is already active for this worktree");
                return Ok(1);
            }
        }
    } else {
        None
    };
    let result = service
        .remove_with_revision_deferred(
            &record.target,
            RemoveOptions {
                force: args.force,
                delete_branch: !args.keep_branch,
                landed: plan.landed,
                destroy_stage,
                removed_snapshot: Some(plan.removed_snapshot),
            },
            &plan.revision,
            &ctx.cancellation,
        )
        .await;
    if let Some(shown) = shown {
        let outcome = result.as_ref().map(|_| ());
        if let Err(error) = super::_destroy::finish_foreground(ctx, shown, outcome).await {
            eprintln!("warning: could not record how the removal ended: {error:#}");
        }
    }
    match result {
        Ok((result, quarantined)) => {
            println!("✓ removed {}", record.target.slug());
            if result.removed {
                for warning in
                    crate::host_cleanup::after_remove(ctx, record.target.slug(), dev_port).await
                {
                    eprintln!("warning: {warning}");
                }
            }
            if result.destroyed_stage {
                println!("✓ destroyed stage {}", record.target.stage);
            }
            if result.deleted_branch {
                println!("✓ deleted branch {}", record.target.branch);
            }
            if let Some(kept) = &result.kept_branch {
                println!("✓ {kept}");
            }
            for warning in result.warnings {
                eprintln!("warning: {warning}");
            }
            // The worktree is already removed and reported; only its files
            // remain, and an interrupted delete is swept by a later removal.
            if let Some(checkout) = quarantined {
                println!("  deleting its files (safe to interrupt; a later removal finishes it)");
                if let Some(warning) = service
                    .delete_quarantined(checkout, &ctx.cancellation)
                    .await
                {
                    eprintln!("warning: {warning}");
                }
            }
            for warning in service.sweep_abandoned_quarantines(&ctx.cancellation).await {
                eprintln!("warning: {warning}");
            }
            Ok(0)
        }
        Err(error) => {
            // Forcing is advice for a refusal; past teardown there is
            // nothing left to force, only the rest to finish.
            let incomplete = matches!(
                error,
                wt_lifecycle::LifecycleError::IncompleteRemoval { .. }
            );
            let error = error.to_string();
            eprintln!("Failed: {error}");
            if incomplete {
                eprintln!(
                    "  fix the cause, then run `wt rm {}` again: it finishes what is left",
                    record.target.slug()
                );
            } else if let Some(hint) = force_hint(&error, record.target.slug(), args.force) {
                eprintln!("  {hint}");
            }
            Ok(1)
        }
    }
}

async fn left_removal_named(
    ctx: &AppContext,
    name: &str,
) -> Result<Option<super::_destroy::LeftRemoval>> {
    let inventory = ctx.repository.inventory(&ctx.cancellation).await?;
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let left = super::_destroy::left_removals(&state, &inventory);
    Ok(left
        .iter()
        .find(|left| left.key == name)
        .or_else(|| left.iter().find(|left| left.branch == name))
        .cloned())
}

async fn finish_left(ctx: &AppContext, left: &super::_destroy::LeftRemoval) -> Result<i32> {
    match super::_destroy::finish_left_removal(ctx, left).await? {
        super::_destroy::Finished::Cleared { emptied, branch } => {
            println!(
                "✓ finished the failed removal of {} (its checkout was already out of Git)",
                left.key
            );
            if emptied {
                println!("  deleted the empty directory {}", left.path);
            }
            if let Some(branch) = branch {
                println!(
                    "  branch {branch} is still in Git: wt deletes a branch only after checking it for unpushed work, which needs the checkout; delete it with `git branch -D {branch}` once you know it holds nothing you need"
                );
            }
            Ok(0)
        }
        super::_destroy::Finished::Kept(why) => {
            eprintln!("{}: the failed removal is not finished: {why}", left.key);
            Ok(1)
        }
    }
}

/// The advice to force, for a refusal that has not given its own. One that
/// already names `--force` (a failed teardown hook) says what forcing would
/// leave behind; forcing past a hook discards no work, so this line would
/// be wrong there as well as said twice.
fn force_hint(error: &str, slug: &str, forced: bool) -> Option<String> {
    (!forced && !error.contains("--force"))
        .then(|| format!("retry with `wt rm {slug} --force` only if discarding work is intended"))
}

pub fn is_our_stage_deployed(path: &Path, stage: &str, prefix: &str) -> bool {
    matches!(wt_sst::observe_local_deployment(path, prefix),
        wt_sst::DeploymentObservation::Deployed {stage: pinned} if pinned == stage)
}

#[cfg(test)]
mod tests {
    use super::{force_hint, is_our_stage_deployed};

    #[test]
    fn the_force_hint_is_given_once_and_only_where_it_fits() {
        assert_eq!(
            force_hint(
                "refusing lifecycle operation: uncommitted changes",
                "one",
                false
            )
            .unwrap(),
            "retry with `wt rm one --force` only if discarding work is intended"
        );
        // The hook refusal carries its own, differently worded advice.
        let hook = "refusing lifecycle operation: the dev server's stop_command failed, so \
                    nothing was removed: volume is gone; fix the hook, or run `wt rm one --force` \
                    to remove the worktree anyway and leave behind whatever the hook would have \
                    cleaned up";
        assert_eq!(force_hint(hook, "one", false), None);
        assert_eq!(hook.matches("--force").count(), 1);
        // Already forced: there is nothing further to suggest.
        assert_eq!(force_hint("git failed", "one", true), None);
    }
    use wt_sst::safe_pinned_stage;

    #[test]
    fn stage_safety_requires_owned_pin_and_matching_outputs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".sst")).unwrap();
        std::fs::write(dir.path().join(".sst/stage"), "personal-eng-4-a1b2\n").unwrap();
        assert_eq!(
            safe_pinned_stage(dir.path(), "personal-").unwrap(),
            "personal-eng-4-a1b2"
        );
        std::fs::write(
            dir.path().join(".sst/outputs.json"),
            r#"{"url":"https://personal-eng-4-a1b2.example"}"#,
        )
        .unwrap();
        assert!(is_our_stage_deployed(
            dir.path(),
            "personal-eng-4-a1b2",
            "personal-"
        ));
        assert!(!is_our_stage_deployed(
            dir.path(),
            "production",
            "personal-"
        ));
        std::fs::write(
            dir.path().join(".sst/outputs.json"),
            "broken personal-eng-4-a1b2",
        )
        .unwrap();
        assert!(!is_our_stage_deployed(
            dir.path(),
            "personal-eng-4-a1b2",
            "personal-"
        ));
    }
}
