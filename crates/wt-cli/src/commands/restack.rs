use anyhow::Result;
use clap::Args;
use wt_github::{GithubClient, GithubOptions};
use wt_platform::process::CommandSpec;
use wt_stack::{
    RestackOptions, RestackOutcome, StackConfig, StackError, StackEvent, StackService, StateConfig,
};
use wt_store::RepositoryIdentity;

use wt_app_core::context::AppContext;

#[derive(Debug, Clone, Args, Default)]
pub struct RestackArgs {
    /// A worktree's branch, slug or ID; defaults to the branch checked out in
    /// the current directory. `prune-backups [--days <n>]` instead deletes
    /// old restack backup branches.
    #[arg(value_name = "WORKTREE")]
    pub branch: Option<String>,
    /// Rebase the selected stack onto a different target ref.
    #[arg(long)]
    pub onto: Option<String>,
    /// Keep backups newer than this many days (`0` removes all recognized backups).
    #[arg(long)]
    pub days: Option<u64>,
}

pub async fn run(ctx: &AppContext, args: &RestackArgs) -> Result<i32> {
    let config = StackConfig {
        main_clone: ctx.config.paths.main_clone.clone(),
        lock_dir: ctx.config.paths.lock_dir.clone(),
        trunk_branch: ctx.config.branch.base.clone(),
        fetch_options: wt_ops::origin::options(ctx),
        state: StateConfig {
            path: ctx.config.paths.state_db.clone(),
            identity: RepositoryIdentity::new(
                ctx.config.repo_id.clone(),
                ctx.config.repo_path.to_string_lossy(),
            ),
        },
    };
    let github = GithubClient::new(
        ctx.processes.clone(),
        ctx.config.paths.main_clone.clone(),
        GithubOptions::from_config(&ctx.config, false),
    );
    let service = StackService::new(
        config,
        (*ctx.repository).clone(),
        ctx.processes.clone(),
        github,
    );
    if args.branch.as_deref() == Some("prune-backups") {
        if args.onto.is_some() {
            eprintln!("usage: wt restack prune-backups [--days <n>]");
            return Ok(2);
        }
        let mut event = |event| print_event(event);
        let result = service
            .prune_backups(args.days.unwrap_or(0), &ctx.cancellation, &mut event)
            .await?;
        println!(
            "deleted {} backup branch(es) ({} kept)",
            result.deleted.len(),
            result.kept.len()
        );
        return Ok(0);
    }
    if args.days.is_some() {
        eprintln!("--days is only accepted with prune-backups");
        return Ok(2);
    }
    let branch = match args.branch.as_ref() {
        Some(name) => {
            let inventory = wt_ops::commands::resolve::Inventory::read(ctx).await?;
            match named_branch(&inventory, name) {
                Ok(branch) => {
                    if branch != *name {
                        println!("restacking {branch}, the branch of {name}");
                    }
                    branch
                }
                Err(error) => {
                    eprintln!("{error}");
                    return Ok(1);
                }
            }
        }
        None => match branch_from_cwd(ctx).await? {
            Some(branch) => {
                println!("restacking from current branch {branch}");
                branch
            }
            None => {
                eprintln!("usage: wt restack [<branch>|<slug>] [--onto <ref>]");
                eprintln!("(no branch given and the cwd is not on one)");
                return Ok(2);
            }
        },
    };
    let mut event = |event| print_event(event);
    let outcome = match service
        .restack(
            &branch,
            RestackOptions {
                onto: args.onto.clone(),
                ..Default::default()
            },
            &ctx.cancellation,
            &mut event,
        )
        .await
    {
        Err(StackError::Busy) => {
            eprintln!("{}", StackError::Busy);
            eprintln!("  {}", busy_advice(args));
            return Ok(1);
        }
        outcome => outcome?,
    };
    wt_ops::restack_action::record_outcome(ctx, &branch, args.onto.as_deref(), &outcome).await;
    match outcome {
        RestackOutcome::Complete { replayed, total } => {
            println!("✓ restacked {branch} ({replayed}/{total} worktree(s) replayed)");
            Ok(0)
        }
        RestackOutcome::Conflict {
            branch,
            backup_ref,
            error,
        } => {
            eprintln!("{error}");
            eprintln!("  failing branch: {branch}");
            eprintln!("  backup branch:  {backup_ref}");
            eprintln!("  resolve in that worktree, then re-run `wt restack` or use /restack.");
            Ok(3)
        }
        RestackOutcome::Refused { error } | RestackOutcome::Stuck { error, .. } => {
            eprintln!("{error}");
            Ok(1)
        }
    }
}

/// The lock is held for one restack, create or removal, so it frees within
/// minutes; nothing was changed, so the same command is safe to run again.
fn busy_advice(args: &RestackArgs) -> String {
    let mut again = String::from("wt restack");
    if let Some(branch) = &args.branch {
        again.push(' ');
        again.push_str(branch);
    }
    if let Some(onto) = &args.onto {
        again.push_str(" --onto ");
        again.push_str(onto);
    }
    format!("nothing was changed; wait for it (`wt wait 1m`), then run `{again}` again")
}

fn print_event(event: StackEvent) {
    match event {
        StackEvent::Log(message) => println!("  {message}"),
        StackEvent::Attention(message) => eprintln!("  attention: {message}"),
    }
}

/// The branch `name` restacks: itself when a checkout is on it, else the
/// branch of the worktree it names by slug, ID or unique slug prefix, as
/// every other command takes a worktree. A name that is neither goes to the
/// restack as given, which answers that no worktree is on it.
fn named_branch(inventory: &wt_ops::commands::resolve::Inventory, name: &str) -> Result<String> {
    let on_branch = |record: &wt_vcs::WorktreeRecord| record.target.branch == name;
    if inventory.records().iter().any(on_branch) {
        return Ok(name.to_owned());
    }
    match inventory.resolve(Some(name)) {
        Ok(record) if record.detached || record.target.branch.is_empty() => {
            anyhow::bail!(
                "{} is not on a branch; check out its branch before restacking",
                inventory.label(record.target.slug())
            )
        }
        Ok(record) => Ok(record.target.branch),
        // Several worktrees share the prefix, or the one it names is on
        // another host: the resolver's answer says which.
        Err(error)
            if inventory
                .worktrees()
                .any(|record| record.target.slug().starts_with(name)) =>
        {
            Err(error)
        }
        Err(_) => Ok(name.to_owned()),
    }
}

async fn branch_from_cwd(ctx: &AppContext) -> Result<Option<String>> {
    let output = ctx
        .processes
        .run(
            CommandSpec::new("git")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .cwd(ctx.cwd.clone()),
            &ctx.cancellation,
        )
        .await?;
    if !output.status.success() {
        return Ok(None);
    }
    let branch = output.stdout_text().trim().to_owned();
    if branch.is_empty() || branch == "HEAD" {
        Ok(None)
    } else {
        Ok(Some(branch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::process::Command;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: RestackArgs,
    }

    #[test]
    fn parser_accepts_branch_onto_and_backup_prune_forms() {
        let parsed = TestCli::try_parse_from(["wt", "feature/a", "--onto", "origin/main"]).unwrap();
        assert_eq!(parsed.args.branch.as_deref(), Some("feature/a"));
        assert_eq!(parsed.args.onto.as_deref(), Some("origin/main"));
        let parsed = TestCli::try_parse_from(["wt", "prune-backups", "--days", "3"]).unwrap();
        assert_eq!(parsed.args.branch.as_deref(), Some("prune-backups"));
        assert_eq!(parsed.args.days, Some(3));
    }

    #[test]
    fn a_worktree_is_named_by_its_slug_as_well_as_its_branch() {
        let record = |slug: &str, branch: &str| wt_vcs::WorktreeRecord {
            target: wt_core::local_worktree_target(
                slug.to_owned(),
                branch.to_owned(),
                format!("/fixture/{slug}"),
            ),
            is_main: false,
            head_sha: None,
            detached: branch.is_empty(),
            locked: false,
            prunable: false,
            git_dir: None,
            common_dir: None,
        };
        let inventory = wt_ops::commands::resolve::Inventory::of(
            vec![
                record("eng-12-import-loop", "me/eng-12-import-loop"),
                record("eng-13-import-runtime", "me/eng-13-import-runtime"),
                // A branch named as another worktree's slug is still a branch.
                record("other", "eng-12-import-loop"),
                record("headless", ""),
            ],
            std::path::Path::new("/elsewhere"),
        );
        let named = |name: &str| named_branch(&inventory, name).map_err(|error| error.to_string());
        assert_eq!(
            named("eng-13-import-runtime").unwrap(),
            "me/eng-13-import-runtime"
        );
        assert_eq!(named("eng-13").unwrap(), "me/eng-13-import-runtime");
        assert_eq!(
            named("me/eng-12-import-loop").unwrap(),
            "me/eng-12-import-loop"
        );
        assert_eq!(named("eng-12-import-loop").unwrap(), "eng-12-import-loop");
        assert!(named("eng-1").unwrap_err().contains("ambiguous"));
        assert!(named("headless").unwrap_err().contains("not on a branch"));
        // No worktree: the restack itself says so, as before.
        assert_eq!(named("feature/gone").unwrap(), "feature/gone");
    }

    #[test]
    fn busy_names_the_wait_and_the_same_restack() {
        let parsed = TestCli::try_parse_from(["wt", "feature/a", "--onto", "origin/main"]).unwrap();
        assert_eq!(
            busy_advice(&parsed.args),
            "nothing was changed; wait for it (`wt wait 1m`), then run `wt restack feature/a --onto origin/main` again"
        );
        let bare = TestCli::try_parse_from(["wt"]).unwrap();
        assert!(busy_advice(&bare.args).ends_with("run `wt restack` again"));
    }

    #[test]
    fn parser_rejects_unknown_flags_and_extra_branches() {
        assert!(TestCli::try_parse_from(["wt", "feature", "another"]).is_err());
        assert!(TestCli::try_parse_from(["wt", "--unknown"]).is_err());
    }

    #[tokio::test]
    async fn detached_checkout_has_no_current_branch() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let mut context = fixture.ctx.clone();
        let path = context.config.paths.worktree_root.join("one");
        let output = Command::new("git")
            .args(["checkout", "--detach"])
            .current_dir(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        context.cwd = path;
        let result = branch_from_cwd(&context).await.unwrap();
        assert_eq!(result, None);
        fixture.close().await.unwrap();
    }
}
