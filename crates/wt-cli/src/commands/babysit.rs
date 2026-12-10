//! `wt babysit`: record that this worktree's agent holds the merge of its
//! branch, so the board can say so until the merge is over.

use std::io::Write;

use anyhow::Result;
use clap::Args;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use wt_app_core::context::AppContext;
use wt_github::{GithubClient, GithubOptions};
use wt_ops::commands::resolve::worktree_label;
use wt_store::BabysatRecord;

use super::{mark::target_for, watch::agent};

#[derive(Debug, Clone, Args, Default)]
pub struct BabysitArgs {
    /// The worktree (default: the current one, then WT_AGENT).
    #[arg(long, value_name = "SLUG")]
    pub slug: Option<String>,
    /// Hand the merge back: clear the record.
    #[arg(long)]
    pub stop: bool,
}

pub async fn run(ctx: &AppContext, args: &BabysitArgs) -> Result<i32> {
    let client = GithubClient::new(
        ctx.processes.clone(),
        ctx.config.paths.main_clone.clone(),
        GithubOptions::from_config(&ctx.config, false),
    );
    run_with_client(
        ctx,
        args,
        &client,
        agent().as_deref(),
        &mut std::io::stdout(),
    )
    .await
}

/// Why the manager session is refused: the skill sends an agent here first,
/// so this line is what tells one loaded in the wrong session to stop.
const MANAGER_REFUSAL: &str = "wt babysit is for a worktree's own session, and this is the manager: \
     nothing was recorded. Fleet-wide merging is the shepherd skill; a branch's merge \
     belongs to its own worktree's session";

async fn run_with_client(
    ctx: &AppContext,
    args: &BabysitArgs,
    client: &GithubClient,
    agent: Option<&str>,
    out: &mut dyn Write,
) -> Result<i32> {
    if agent == Some("manager") {
        eprintln!("{MANAGER_REFUSAL}");
        return Ok(1);
    }
    let (slug, inventory) = match target_for(ctx, args.slug.as_deref(), agent, "a babysit").await {
        Ok(found) => found,
        Err(error) => {
            eprintln!("{error}");
            return Ok(1);
        }
    };
    let branch = inventory.resolve(Some(&slug))?.target.branch;
    let label = worktree_label(ctx, &slug).await;
    if args.stop {
        let (db_slug, db_branch) = (slug.clone(), branch.clone());
        // Read in the same call as the clear, only to name what was released.
        let (held, cleared) = ctx
            .database
            .call(move |store| {
                let held = wt_store::stored_babysat(&store.read_wt_state()?, &db_slug, &db_branch);
                Ok((held, store.clear_slug_babysat(&db_slug)?))
            })
            .await?;
        if cleared {
            let what = held
                .and_then(|held| held.pr)
                .map_or_else(|| branch.clone(), |pr| format!("#{pr}"));
            writeln!(
                out,
                "✓ {label} babysit stopped: the merge of {what} is the person's again"
            )?;
        } else {
            writeln!(out, "✓ {label} was not babysat")?;
        }
        return Ok(0);
    }
    // The pull request only annotates the record; one GitHub cannot show
    // now is opened later by the agent that holds the merge.
    let pr = match client.view_pr(&branch, &ctx.cancellation).await {
        Ok(Some(pr)) if pr.state != "OPEN" => {
            eprintln!(
                "#{} is {}: nothing left to babysit",
                pr.number,
                pr.state.to_lowercase()
            );
            return Ok(1);
        }
        Ok(pr) => pr.map(|pr| pr.number),
        Err(error) => {
            tracing::debug!(%error, "could not read the pull request to babysit");
            None
        }
    };
    let at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default();
    let record = BabysatRecord {
        at: at.clone(),
        branch: branch.clone(),
        pr,
    };
    let db_slug = slug.clone();
    let (stored, written) = ctx
        .database
        .call(move |store| Ok(store.set_slug_babysat(&db_slug, &record)?))
        .await?;
    let what = stored
        .pr
        .map_or_else(|| branch.clone(), |pr| format!("#{pr}"));
    if written && stored.at == at {
        writeln!(
            out,
            "✓ {label} babysat: the merge of {what} is yours until it lands"
        )?;
    } else {
        writeln!(
            out,
            "✓ {label} already babysat since {}: the merge of {what} is yours until it lands",
            stored.at
        )?;
    }
    Ok(0)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    use wt_app_core::test_support::CommandFixture;

    use super::*;

    /// A `gh` that answers `pr view` with `body`, or fails without one.
    fn client(fixture: &CommandFixture, name: &str, body: Option<&str>) -> GithubClient {
        let fake = fixture._root.path().join(name);
        let answer = body.map_or("sys.exit(1)".to_owned(), |body| format!("print({body:?})"));
        fs::write(
            &fake,
            format!("#!/usr/bin/env python3\nimport sys\n{answer}\n"),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        GithubClient::new(
            fixture.ctx.processes.clone(),
            fixture.ctx.config.paths.main_clone.clone(),
            GithubOptions::from_config(&fixture.ctx.config, false),
        )
        .with_gh_program(Path::new(&fake).to_path_buf())
    }

    fn pr(state: &str) -> String {
        format!(
            r#"{{"number": 42, "baseRefName": "main", "state": "{state}", "isDraft": false, "title": "T", "id": "PR_x", "headRefOid": "abc"}}"#
        )
    }

    async fn stored(fixture: &CommandFixture) -> Option<BabysatRecord> {
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        wt_store::stored_babysat(&state, "one", "feature/one")
    }

    #[tokio::test]
    async fn babysit_records_the_open_pr_once_and_stop_clears_it() {
        let fixture = CommandFixture::new().await.unwrap();
        let open = client(&fixture, "gh-open", Some(&pr("OPEN")));
        let args = |stop| BabysitArgs {
            slug: Some("one".into()),
            stop,
        };
        assert_eq!(
            run_with_client(&fixture.ctx, &args(false), &open, None, &mut Vec::new())
                .await
                .unwrap(),
            0
        );
        let first = stored(&fixture).await.unwrap();
        assert_eq!(first.pr, Some(42));
        // Asking again changes nothing, even when GitHub cannot be read.
        let down = client(&fixture, "gh-down", None);
        assert_eq!(
            run_with_client(&fixture.ctx, &args(false), &down, None, &mut Vec::new())
                .await
                .unwrap(),
            0
        );
        assert_eq!(stored(&fixture).await, Some(first));
        assert_eq!(
            run_with_client(&fixture.ctx, &args(true), &down, None, &mut Vec::new())
                .await
                .unwrap(),
            0
        );
        assert_eq!(stored(&fixture).await, None);
        // Before the PR exists the branch is handed over on its own.
        assert_eq!(
            run_with_client(&fixture.ctx, &args(false), &down, None, &mut Vec::new())
                .await
                .unwrap(),
            0
        );
        assert_eq!(stored(&fixture).await.unwrap().pr, None);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_merged_or_closed_pr_has_nothing_left_to_babysit() {
        let fixture = CommandFixture::new().await.unwrap();
        let args = BabysitArgs {
            slug: Some("one".into()),
            stop: false,
        };
        for state in ["MERGED", "CLOSED"] {
            let gh = client(&fixture, state, Some(&pr(state)));
            assert_eq!(
                run_with_client(&fixture.ctx, &args, &gh, None, &mut Vec::new())
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(stored(&fixture).await, None);
        }
        fixture.close().await.unwrap();
    }

    /// What one run prints and its exit code.
    async fn printed(
        fixture: &CommandFixture,
        gh: &GithubClient,
        stop: bool,
        agent: Option<&str>,
    ) -> (i32, String) {
        let args = BabysitArgs { slug: None, stop };
        let mut out = Vec::new();
        let code = run_with_client(&fixture.ctx, &args, gh, agent, &mut out)
            .await
            .unwrap();
        (code, String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn the_manager_session_is_refused_and_writes_nothing() {
        let fixture = CommandFixture::new().await.unwrap();
        let open = client(&fixture, "gh-open", Some(&pr("OPEN")));
        assert_eq!(
            printed(&fixture, &open, false, Some("manager")).await,
            (1, String::new())
        );
        assert_eq!(stored(&fixture).await, None);
        // The worktree's own session records it and names the row it marked,
        // which is how the skill's agent learns its slug.
        let records = fixture
            .ctx
            .repository
            .inventory(&fixture.ctx.cancellation)
            .await
            .unwrap();
        wt_ops::commands::resolve::worktree_ids(&fixture.ctx, &records)
            .await
            .unwrap();
        let label = worktree_label(&fixture.ctx, "one").await;
        assert_ne!(label, "one", "the fixture's worktree has an ID");
        assert_eq!(
            printed(&fixture, &open, false, Some("one")).await,
            (
                0,
                format!("✓ {label} babysat: the merge of #42 is yours until it lands\n")
            )
        );
        let held = stored(&fixture).await;
        assert_eq!(held.as_ref().unwrap().pr, Some(42));
        // Nor can the manager hand back a worktree's merge.
        assert_eq!(
            printed(&fixture, &open, true, Some("manager")).await,
            (1, String::new())
        );
        assert_eq!(stored(&fixture).await, held);
        assert_eq!(
            printed(&fixture, &open, true, Some("one")).await,
            (
                0,
                format!("✓ {label} babysit stopped: the merge of #42 is the person's again\n")
            )
        );
        assert_eq!(stored(&fixture).await, None);
        fixture.close().await.unwrap();
    }
}
