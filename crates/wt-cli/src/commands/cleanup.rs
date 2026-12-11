use std::{collections::BTreeSet, io::IsTerminal, path::PathBuf};

use anyhow::Result;
use clap::Args;
use wt_lifecycle::RemoveOptions;

use wt_app_core::context::AppContext;
use wt_core::cleanup_review::{KeptRow, phrase};
use wt_ops::{commands::resolve::run_git, lifecycle_ops};

use super::{
    landing::{self, Want},
    owed::{self, RowOwed},
    watch::clock,
};

#[derive(Debug, Clone, Args, Default)]
pub struct CleanupArgs {
    /// Skip confirmation (required when not interactive).
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Run removals synchronously (background is the default).
    #[arg(long)]
    pub foreground: bool,
    /// Dispatch removals as background jobs (the default).
    #[arg(long, conflicts_with = "foreground")]
    pub background: bool,
}

pub async fn run(ctx: &AppContext, args: &CleanupArgs) -> Result<i32> {
    let rows = ctx.repository.inventory(&ctx.cancellation).await?;
    wt_ops::origin::refresh(ctx, &ctx.cancellation).await?;
    // Linked worktrees share refs; Rift clones must each refresh their own refs.
    let mut fetch_roots = BTreeSet::new();
    for row in &rows {
        if row.kind == wt_vcs::RepositoryKind::RiftClone {
            fetch_roots.insert(PathBuf::from(&row.target.path));
        }
    }
    for root in fetch_roots {
        run_git(ctx, root, ["fetch", "--prune", "origin"])
            .await?
            .checked("git fetch")?;
    }
    let plans = lifecycle_ops::plan(ctx, rows).await?;
    if let Some(warning) = plans.warning {
        eprintln!("warning: {warning}");
    }
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    // A row that owes something is listed by what each item waits for,
    // which needs the stages its change has reached.
    let owing = plans
        .rows
        .iter()
        .filter(|plan| plan.hazards.iter().any(|hazard| owes(hazard)))
        .map(|plan| plan.row.clone())
        .collect::<Vec<_>>();
    let landings = landing::read(ctx, &owing, &state, Want::ListsAndGit).await;
    let clock = clock();
    let mut candidates = Vec::new();
    for plan in plans.rows {
        let slug = plan.row.target.slug();
        let stored = &state["slugs"][slug];
        let kept = KeptRow {
            landed: plan.landed,
            ended: plan.ended,
            dropped: wt_core::parse_work_status(&stored["work"])
                .is_some_and(|work| work.state == wt_core::WorkState::Dropped),
            pr_state: plan
                .removed_snapshot
                .extra
                .get("prState")
                .and_then(serde_json::Value::as_str),
        };
        let base = stored["baseBranch"]
            .as_str()
            .unwrap_or(&ctx.config.branch.base);
        let owed = landings.get(slug).map_or_else(Vec::new, |landing| {
            owed_phrases(&owed::derive(&state, slug, *landing, clock.now_ms), clock)
        });
        let pr = pr_number(&plan.removed_snapshot.extra);
        let label =
            wt_core::worktree_display_name(wt_store::stored_worktree_id(&state, slug), slug);
        match keeping(slug, kept, &plan.hazards, base, pr, &owed) {
            Kept::Listed(line) => println!(
                "{}",
                line.replacen(&format!("Keeping {slug}:"), &format!("Keeping {label}:"), 1)
            ),
            Kept::Unlisted => {}
            Kept::No => {
                // The removal checks this again under its lock; read here so
                // a busy agent's worktree is not offered.
                if let Err(why) = wt_ops::host_cleanup::hold_idle_agents(ctx, slug).await {
                    println!("Keeping {label}: {why}");
                    continue;
                }
                let merged = (kept.pr_state == Some("MERGED")).then_some(pr).flatten();
                let safe = if plan.landed {
                    phrase::safe(merged, false, base)
                } else {
                    phrase::NOTHING_TO_LAND.to_owned()
                };
                candidates.push((plan, safe));
            }
        }
    }
    if candidates.is_empty() {
        println!("Nothing is ready to clean.");
        return Ok(0);
    }
    println!("Cleanup candidates:");
    for (plan, safe) in &candidates {
        let slug = plan.row.target.slug();
        println!(
            "  {}  {safe}  {}",
            wt_core::worktree_display_name(wt_store::stored_worktree_id(&state, slug), slug),
            plan.row.target.branch
        );
    }
    let candidates: Vec<_> = candidates.into_iter().map(|(plan, _)| plan).collect();
    if !args.yes {
        if !std::io::stdin().is_terminal() {
            eprintln!("Confirming clean requires a TTY. Pass -y.");
            return Ok(2);
        }
        if !wt_app_core::prompt::confirm(
            &format!("Remove {}? [Y/n] ", candidates.len()),
            true,
            &ctx.cancellation,
        )
        .await?
        {
            return Ok(0);
        }
    }
    let mut failed = false;
    if args.background || !args.foreground {
        let requests: Vec<_> = candidates
            .into_iter()
            .map(|plan| {
                (
                    plan.row,
                    wt_ops::commands::_destroy::DestroyOptions {
                        force: false,
                        delete_branch: true,
                        landed: plan.landed,
                        ended: plan.ended,
                        expected_revision: Some(plan.revision),
                        removed_snapshot: Some(plan.removed_snapshot),
                        require_idle_agents: true,
                        by: Some(wt_core::RemovedBy::command(wt_core::RemovedVia::CliCleanup)),
                    },
                )
            })
            .collect();
        for ((row, _), result) in requests
            .iter()
            .zip(wt_ops::commands::_destroy::start_removals(ctx, &requests).await)
        {
            match result {
                Ok(job) => println!("✓ cleanup queued for {} (job {job})", row.target.slug()),
                Err(error) => {
                    failed = true;
                    eprintln!("{}: {error:#}", row.target.slug());
                }
            }
        }
    } else {
        let service = lifecycle_ops::service(ctx)?;
        for plan in candidates {
            let dev_port = wt_ops::host_cleanup::stored_dev_port(ctx, plan.row.target.slug()).await;
            let label =
                wt_ops::commands::resolve::worktree_label(ctx, plan.row.target.slug()).await;
            let result = service
                .remove_with_revision(
                    &plan.row.target,
                    RemoveOptions {
                        force: false,
                        delete_branch: true,
                        landed: plan.landed,
                        removed_snapshot: Some(plan.removed_snapshot),
                        require_idle_agents: true,
                        by: Some(wt_core::RemovedBy::command(wt_core::RemovedVia::CliCleanup)),
                    },
                    &plan.revision,
                    &ctx.cancellation,
                )
                .await;
            match result {
                Ok(result) => {
                    println!("✓ removed {label}");
                    if result.removed {
                        for warning in wt_ops::host_cleanup::after_remove(
                            ctx,
                            plan.row.target.slug(),
                            dev_port,
                        )
                        .await
                        {
                            eprintln!("warning: {warning}");
                        }
                    }
                    for warning in result.warnings {
                        eprintln!("warning: {warning}");
                    }
                }
                Err(error) => {
                    failed = true;
                    eprintln!("{}: {error}", plan.row.target.slug());
                }
            }
        }
    }
    Ok(i32::from(failed))
}

/// What the review does with one worktree.
#[derive(Debug, PartialEq, Eq)]
enum Kept {
    /// Kept, and a person could be surprised it is: say why.
    Listed(String),
    /// Kept because its work is unfinished or unstarted: not cleanup's
    /// business, so nothing is said.
    Unlisted,
    /// A candidate for removal.
    No,
}

fn owes(hazard: &str) -> bool {
    hazard.starts_with(wt_core::OWED_HAZARD)
}

/// The pull request number a plan's snapshot records.
fn pr_number(extra: &serde_json::Map<String, serde_json::Value>) -> Option<u64> {
    extra.get("prNumber").and_then(serde_json::Value::as_u64)
}

/// What each owed item waits for, in the words the board's `c` review
/// gives it (`wt_core::cleanup_review::phrase`), most urgent first.
fn owed_phrases(owed: &RowOwed, clock: wt_core::watch::LocalClock) -> Vec<String> {
    owed.items
        .iter()
        .map(|item| phrase::owed_item(item, clock))
        .collect()
}

/// The board's cleanup review lists the same rows for the same reasons
/// (`wt_core::cleanup_review`), in the same words. Nothing here loosens
/// what is removed: a row is a candidate only when its work landed (or ended
/// with nothing to land) and no hazard holds it. `owed` only words a kept row's line: each owed item's
/// phrase, which stands in for the removal hazard's `still owes` line.
fn keeping(
    slug: &str,
    kept: KeptRow<'_>,
    hazards: &[String],
    base: &str,
    pr: Option<u64>,
    owed: &[String],
) -> Kept {
    let owes_line = hazards.iter().find(|hazard| owes(hazard));
    // The owed hazard, as phrases when its items could be read.
    let owed_words = |hazard: &String| {
        if owed.is_empty() {
            vec![hazard.clone()]
        } else {
            owed.to_vec()
        }
    };
    // Removing a row is refused while it owes something, so that is the
    // reason given: the advice to remove a branch that will never land must
    // work when followed.
    let over = kept.landed || kept.ended;
    let phrases = if let (false, Some(owes_line)) = (over, owes_line) {
        owed_words(owes_line)
    } else if !over {
        let mut phrases = vec![phrase::unlanded(&kept, base, pr)];
        if kept.dropped || kept.pr_state == Some("CLOSED") {
            phrases.push(format!("remove with wt rm {slug}"));
        }
        phrases
    } else if hazards.is_empty() {
        return Kept::No;
    } else {
        hazards
            .iter()
            .flat_map(|hazard| {
                if owes(hazard) {
                    owed_words(hazard)
                } else {
                    vec![hazard.clone()]
                }
            })
            .collect()
    };
    if !kept.surprising() {
        return Kept::Unlisted;
    }
    Kept::Listed(format!("Keeping {slug}: {}", phrases.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::{CleanupArgs, Kept, KeptRow, keeping};
    use clap::Args;

    #[test]
    fn the_review_lists_only_kept_rows_a_person_expects_gone() {
        let row = |landed, dropped, pr_state| KeptRow {
            landed,
            ended: false,
            dropped,
            pr_state,
        };
        let held = ["still owes: check: open /health (in staging)".to_owned()];
        // Unfinished or unstarted work is kept without a word, hazards or not.
        assert_eq!(
            keeping("one", row(false, false, None), &[], "main", None, &[]),
            Kept::Unlisted
        );
        assert_eq!(
            keeping(
                "one",
                row(false, false, Some("OPEN")),
                &held,
                "main",
                None,
                &[]
            ),
            Kept::Unlisted
        );
        // Landed: removed when nothing holds it, listed with why otherwise.
        assert_eq!(
            keeping("one", row(true, false, None), &[], "main", None, &[]),
            Kept::No
        );
        assert_eq!(
            keeping(
                "one",
                row(true, false, Some("MERGED")),
                &held,
                "main",
                None,
                &[]
            ),
            Kept::Listed("Keeping one: still owes: check: open /health (in staging)".into())
        );
        // A branch that will never land is never a candidate; the line says
        // how to remove it on purpose, in the board's words.
        assert_eq!(
            keeping("one", row(false, true, None), &[], "main", None, &[]),
            Kept::Listed("Keeping one: dropped (not on main), remove with wt rm one".into())
        );
        assert_eq!(
            keeping(
                "one",
                row(false, false, Some("CLOSED")),
                &[],
                "develop",
                Some(9),
                &[]
            ),
            Kept::Listed("Keeping one: PR #9 closed unmerged, remove with wt rm one".into())
        );
        // While it still owes something `wt rm` would be refused: that is
        // what holds it, and what the line says.
        assert_eq!(
            keeping(
                "one",
                row(false, true, None),
                &held,
                "main",
                None,
                &["staging check after deploy".into()]
            ),
            Kept::Listed("Keeping one: staging check after deploy".into())
        );
        // Commits made since a merged pull request may still land.
        assert_eq!(
            keeping(
                "one",
                row(false, false, Some("MERGED")),
                &[],
                "main",
                Some(9),
                &[]
            ),
            Kept::Listed("Keeping one: landing not proven".into())
        );
        // Work that ended with nothing to land is removed as landed work is,
        // and listed by what holds it otherwise.
        let ended = KeptRow {
            ended: true,
            ..row(false, false, None)
        };
        assert_eq!(keeping("one", ended, &[], "main", None, &[]), Kept::No);
        assert_eq!(
            keeping("one", ended, &held, "main", None, &["step waiting".into()]),
            Kept::Listed("Keeping one: step waiting".into())
        );
    }

    #[test]
    fn a_row_that_owes_is_listed_by_what_each_item_waits_for() {
        use super::{super::landing::RowLanding, super::owed::derive, owed_phrases};
        use wt_core::{Landing, VerifyStage, WorkState, WorkStatusRecord};

        let mut work = WorkStatusRecord::new(WorkState::Ready, "2026-11-24T12:00:00Z");
        work.set_check(VerifyStage::Staging, "open /health");
        work.set_check(VerifyStage::Production, "read the logs");
        let state = serde_json::json!({"slugs": {"one": {"work": work}}});
        let clock = wt_core::watch::LocalClock {
            now_ms: 1_795_608_000_000,
            utc_offset_minutes: 0,
        };
        let phrases_at =
            |landing| owed_phrases(&derive(&state, "one", landing, clock.now_ms), clock);
        let landed = KeptRow {
            landed: true,
            ended: false,
            dropped: false,
            pr_state: Some("MERGED"),
        };
        let held = [
            "uncommitted changes".to_owned(),
            "still owes: check: open /health (in staging); check: read the logs (in production)"
                .to_owned(),
            "2 unpushed commits".to_owned(),
        ];

        let on_staging = phrases_at(RowLanding::known(Landing::new(true, false, true)));
        assert_eq!(
            on_staging,
            ["staging check due", "production check after deploy"]
        );
        // The board's `c` review words the same row the same way.
        assert_eq!(
            keeping("one", landed, &held, "main", Some(4), &on_staging),
            Kept::Listed(
                "Keeping one: uncommitted changes, staging check due, production check after deploy, 2 unpushed commits"
                    .into()
            )
        );
        // Without its items the removal hazard's own words stand.
        assert_eq!(
            keeping("one", landed, &held[1..2], "main", None, &[]),
            Kept::Listed(format!("Keeping one: {}", held[1]))
        );
        assert_eq!(
            keeping("one", landed, &held[..1], "main", None, &on_staging),
            Kept::Listed("Keeping one: uncommitted changes".into())
        );
    }

    #[test]
    fn clean_rejects_force_and_conflicting_flags() {
        let command = || CleanupArgs::augment_args(clap::Command::new("clean"));
        assert!(
            command()
                .try_get_matches_from(["clean", "--force"])
                .is_err()
        );
        assert!(
            command()
                .try_get_matches_from(["clean", "--yes", "--foreground"])
                .is_ok()
        );
    }

    #[test]
    fn clean_accepts_background_alias_and_rejects_conflicting_mode() {
        use clap::Parser;

        #[derive(Parser)]
        #[command(name = "wt")]
        struct Cli {
            #[command(subcommand)]
            command: TestCommand,
        }
        #[derive(clap::Subcommand)]
        enum TestCommand {
            #[command(name = "clean")]
            Cleanup(CleanupArgs),
        }

        let parsed = Cli::try_parse_from(["wt", "clean", "--background"]).unwrap();
        let TestCommand::Cleanup(args) = parsed.command;
        assert!(args.background);
        assert!(!args.foreground);
        assert!(Cli::try_parse_from(["wt", "clean", "--background", "--foreground"]).is_err());
        let parsed = Cli::try_parse_from(["wt", "clean"]).unwrap();
        let TestCommand::Cleanup(args) = parsed.command;
        assert!(!args.background && !args.foreground);
    }
}
