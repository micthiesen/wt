use anyhow::{Result, bail};
use clap::Args;
use wt_app_core::context::AppContext;
use wt_github::{GithubClient, GithubOptions, PrMergeTarget};
use wt_ops::{
    commands::resolve::{resolve_worktree, run_git},
    routine_merge::{Refusal, changed_files, merge_method, refusal},
};

#[derive(Debug, Clone, Args, Default)]
pub struct MergeArgs {
    /// The worktree, by slug, branch or ID (default: WT_AGENT, then the current one).
    pub slug: Option<String>,
    /// Cancel the actual merge-queue entry or classic auto-merge request.
    #[arg(long)]
    pub cancel: bool,
}

pub async fn run(context: &AppContext, args: &MergeArgs) -> Result<i32> {
    let client = GithubClient::new(
        context.processes.clone(),
        context.config.paths.main_clone.clone(),
        GithubOptions::from_config(&context.config, false),
    );
    run_with_client(context, args, &client).await
}

async fn run_with_client(
    context: &AppContext,
    args: &MergeArgs,
    client: &GithubClient,
) -> Result<i32> {
    let worktree = if args.slug.is_some() {
        resolve_worktree(context, args.slug.as_deref()).await?
    } else if let Ok(agent) = std::env::var("WT_AGENT") {
        match resolve_worktree(context, Some(&agent)).await {
            Ok(record) => record,
            Err(_) => resolve_worktree(context, None).await?,
        }
    } else {
        resolve_worktree(context, None).await?
    };
    if worktree.is_main {
        bail!("no worktree given, and this directory isn't in one");
    }
    let Some(pr) = client
        .view_pr(&worktree.target.branch, &context.cancellation)
        .await?
    else {
        bail!("no PR for {}", worktree.target.branch);
    };
    if pr.state != "OPEN" {
        bail!("#{} is {}", pr.number, pr.state.to_lowercase());
    }
    if !args.cancel && pr.is_draft {
        bail!(
            "#{} is a draft; mark it ready first: gh pr ready {}",
            pr.number,
            pr.number
        );
    }
    let mut own_run = false;
    if !args.cancel {
        match routine_check(
            context,
            client,
            &worktree,
            &pr,
            super::watch::agent().as_deref(),
        )
        .await?
        {
            RoutineCheck::NotARun => {}
            RoutineCheck::Allowed => own_run = true,
            RoutineCheck::Refused(why) => {
                return refuse(context, worktree.target.slug(), pr.number, why).await;
            }
        }
    }
    let landing = if args.cancel {
        // Cancelling merges nothing; the stack check applies to arming only.
        wt_github::MergeLanding::default()
    } else {
        wt_ops::fork_base::merge_landing(context, &worktree.target.branch).await?
    };
    let target = PrMergeTarget {
        id: pr.id,
        number: pr.number,
        base_ref_name: pr.base_ref_name,
        head_ref_oid: pr.head_ref_oid,
        landing,
    };
    if own_run {
        match client
            .base_has_queue(&target.base_ref_name, &context.cancellation)
            .await
        {
            Ok(true) => {}
            Ok(false) => return merge_run(context, client, worktree.target.slug(), &target).await,
            Err(unknown) => {
                eprintln!("{}", unknown.error.as_deref().unwrap_or("GitHub failed"));
                return Ok(75);
            }
        }
    }
    let result = if args.cancel {
        client
            .disable_auto_merge(&target, &context.cancellation)
            .await
    } else {
        client
            .enable_auto_merge(&target, &context.cancellation)
            .await
    };
    // Armed without a queue, it would merge whatever is pushed next, unchecked.
    if own_run && result.ok && !result.queued {
        let undone = client
            .disable_auto_merge(&target, &context.cancellation)
            .await;
        if !undone.ok {
            bail!(
                "#{} is armed to merge later and could not be disarmed: {}",
                target.number,
                undone.error.unwrap_or_default()
            );
        }
        let why = "the merge queue does not take it yet".to_owned();
        return refuse(
            context,
            worktree.target.slug(),
            target.number,
            Refusal::Wait(why),
        )
        .await;
    }
    // The same record the TUI's arm and cancel keep, so a merge GitHub
    // later drops is noticed whichever way it was armed.
    let slug = worktree.target.slug();
    if result.ok {
        if args.cancel {
            wt_ops::merge_arm::cancelled(&context.database, slug).await;
            println!("cancelled merge-when-ready on #{}", target.number);
        } else {
            wt_ops::merge_arm::armed(&context.database, slug, &target, &result).await;
            println!(
                "merge when ready armed on #{} → {}\n  GitHub merges it once its requirements are met.",
                target.number, target.base_ref_name
            );
        }
        Ok(0)
    } else {
        eprintln!(
            "{}",
            result.error.as_deref().unwrap_or("GitHub mutation failed")
        );
        if result.retryable == Some(true) && !args.cancel {
            eprintln!("  temporary refusal; retry once the check reports.");
            Ok(75)
        } else {
            Ok(1)
        }
    }
}

/// What a merge asked for by a session is held to.
#[derive(Debug, PartialEq, Eq)]
enum RoutineCheck {
    /// A person or an ordinary session asked: it merges as any other.
    NotARun,
    Allowed,
    Refused(Refusal),
}

/// Hold a merge that a routine's run asks for to its rule
/// (`wt_ops::routine_merge`). `agent` is the session asking.
async fn routine_check(
    context: &AppContext,
    client: &GithubClient,
    worktree: &wt_vcs::WorktreeRecord,
    pr: &wt_github::LivePrInfo,
    agent: Option<&str>,
) -> Result<RoutineCheck> {
    let Some(agent) = agent else {
        return Ok(RoutineCheck::NotARun);
    };
    let state = context
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let Some((id, _)) = wt_store::stored_routine_run(&state, agent) else {
        return Ok(RoutineCheck::NotARun);
    };
    let slug = worktree.target.slug();
    if agent != slug {
        bail!("a run of the routine {id} merges only its own pull request, not {slug}'s");
    }
    let Some((_, routine)) = context.config.routines().find(|(rule, _)| rule.id == id) else {
        return Ok(RoutineCheck::Refused(Refusal::Person(
            "its routine is no longer configured".to_owned(),
        )));
    };
    let trunk = &context.config.branch.base;
    let head = run_git(context, &worktree.target.path, ["rev-parse", "HEAD"])
        .await?
        .checked("git rev-parse")?
        .stdout_text();
    let files = changed_files(context, &worktree.target.path, trunk).await?;
    let status = wt_store::stored_work_status(&state, slug).and_then(|work| work.to_core());
    let branch = &worktree.target.branch;
    let read = client
        .fetch_worktrees(std::slice::from_ref(branch), &context.cancellation)
        .await?;
    let Some(read) = read.prs.get(branch).filter(|read| read.number == pr.number) else {
        bail!("GitHub did not return #{}; try again", pr.number);
    };
    // `pr` is what the merge pins, so it has to be the commit checked.
    if pr.head_ref_oid != head.trim() {
        return Ok(RoutineCheck::Refused(Refusal::Fix(
            "the pull request is not at this worktree's HEAD: push first".to_owned(),
        )));
    }
    Ok(
        match refusal(routine, status.as_ref(), read, head.trim(), trunk, &files) {
            Some(why) => RoutineCheck::Refused(why),
            None => RoutineCheck::Allowed,
        },
    )
}

/// Say who acts next on a run's pull request that does not merge now.
async fn refuse(context: &AppContext, slug: &str, number: u64, why: Refusal) -> Result<i32> {
    Ok(match why {
        Refusal::Wait(why) => {
            eprintln!("not merging #{number} yet: {why}. Try again later.");
            75
        }
        Refusal::Fix(why) => {
            eprintln!("not merging #{number}: {why}.");
            1
        }
        Refusal::Person(why) => {
            // The agent's part is over, so its time stops counting.
            let owner = slug.to_owned();
            context
                .database
                .call(move |store| Ok(store.clear_slug_babysat(&owner)?))
                .await?;
            eprintln!(
                "a person merges #{number}: {why}. Leave the status ready and end the run here; do not merge it another way."
            );
            1
        }
    })
}

/// Merge a run's checked pull request where no queue does. GitHub arms
/// merge-when-ready only while something is still missing, and nothing is.
async fn merge_run(
    context: &AppContext,
    client: &GithubClient,
    slug: &str,
    target: &PrMergeTarget,
) -> Result<i32> {
    let ready = client
        .merge_readiness(target, &context.cancellation)
        .await?;
    let method = match merge_method(&ready, &target.head_ref_oid) {
        Ok(method) => method,
        Err(why) => return refuse(context, slug, target.number, why).await,
    };
    let result = client
        .merge_now(target, method, &context.cancellation)
        .await;
    if result.ok {
        println!("merged #{} into {}", target.number, target.base_ref_name);
        return Ok(0);
    }
    let error = result.error.unwrap_or_else(|| "GitHub refused".to_owned());
    if result.ambiguous {
        eprintln!(
            "cannot tell whether #{} merged: {error}. Read the pull request before trying again.",
            target.number
        );
        return Ok(1);
    }
    // Another pull request landed since the state was read; the next try reads
    // it again.
    if result.retryable == Some(true) || error.contains("Base branch was modified") {
        return refuse(context, slug, target.number, Refusal::Wait(error)).await;
    }
    refuse(context, slug, target.number, Refusal::Person(error)).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};
    use wt_app_core::test_support::CommandFixture;

    #[tokio::test]
    async fn draft_refusal_never_attempts_a_github_write() {
        let fixture = CommandFixture::new().await.unwrap();
        let fake = fixture._root.path().join("fake-gh");
        let trace = fixture._root.path().join("calls");
        fs::write(
            &fake,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
with open({trace:?}, 'a') as f: f.write(json.dumps(sys.argv[1:]) + '\n')
print(json.dumps({{'number': 42, 'baseRefName': 'main', 'state': 'OPEN', 'isDraft': True,
                  'title': 'Draft', 'id': 'PR_fake', 'headRefOid': 'abc'}}))
"#,
                trace = trace.to_string_lossy()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let client = GithubClient::new(
            fixture.ctx.processes.clone(),
            fixture.ctx.config.paths.main_clone.clone(),
            GithubOptions::from_config(&fixture.ctx.config, false),
        )
        .with_gh_program(fake);
        let result = run_with_client(
            &fixture.ctx,
            &MergeArgs {
                slug: Some("one".into()),
                cancel: false,
            },
            &client,
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("is a draft"));
        let calls = fs::read_to_string(trace).unwrap();
        assert_eq!(calls.lines().count(), 1);
        assert!(calls.contains("feature/one"));
        fixture.close().await.unwrap();
    }
    /// A routine's run is held to its rule, and to its own pull request. Any
    /// other session, and a person, merges as before.
    #[tokio::test]
    async fn a_routines_run_merges_only_what_its_rule_allows() {
        let mut fixture = CommandFixture::new().await.unwrap();
        let mut config = (*fixture.ctx.config).clone();
        config.automations = vec![wt_config::AutomationDef {
            id: "docs".into(),
            on: wt_config::AutomationTrigger::Schedule,
            routine: Some(wt_config::RoutineDef {
                schedule: "0 9 * * *".into(),
                prompt: "x".into(),
                model: None,
                max_hours: 3.0,
                auto_merge: false,
                merge_paths: Vec::new(),
                merge_max_lines: 500,
            }),
            ..Default::default()
        }];
        fixture.ctx.config = std::sync::Arc::new(config);
        let ctx = &fixture.ctx;
        let fake = fixture._root.path().join("fake-gh");
        fs::write(&fake, "#!/bin/sh\necho 'HTTP 502' >&2\nexit 1\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let client = GithubClient::new(
            ctx.processes.clone(),
            ctx.config.paths.main_clone.clone(),
            GithubOptions::from_config(&ctx.config, false),
        )
        .with_gh_program(fake);
        let worktree = resolve_worktree(ctx, Some("one")).await.unwrap();
        let pr = wt_github::LivePrInfo {
            number: 42,
            base_ref_name: "main".into(),
            state: "OPEN".into(),
            is_draft: false,
            title: "x".into(),
            id: "PR".into(),
            head_ref_oid: "abc".into(),
        };
        let check = |agent| routine_check(ctx, &client, &worktree, &pr, agent);
        let free = RoutineCheck::NotARun;
        assert_eq!(check(Some("one")).await.unwrap(), free, "no routine");
        ctx.database
            .call(|store| {
                store.change_routine("docs", |record| {
                    let due = wt_core::routine::DueRun {
                        routine: "docs".into(),
                        due_ms: 1,
                        attempt: 1,
                    };
                    record.begin(&due, 1, || "one".into());
                    record.started("one", 1);
                })?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(check(None).await.unwrap(), free, "a person");
        assert_eq!(check(Some("two")).await.unwrap(), free, "another session");
        // GitHub cannot be read, which allows nothing.
        assert!(check(Some("one")).await.is_err());

        let mut unconfigured = ctx.clone();
        let mut config = (*ctx.config).clone();
        config.automations.clear();
        unconfigured.config = std::sync::Arc::new(config);
        let own = routine_check(&unconfigured, &client, &worktree, &pr, Some("one")).await;
        assert!(matches!(
            own.unwrap(),
            RoutineCheck::Refused(Refusal::Person(_))
        ));
        let mut elsewhere = worktree.clone();
        elsewhere.target = resolve_worktree(ctx, Some("two")).await.unwrap().target;
        let error = routine_check(ctx, &client, &elsewhere, &pr, Some("one"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("only its own"), "{error}");
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_run_merges_the_checked_commit_only_while_github_calls_it_clean() {
        let fixture = CommandFixture::new().await.unwrap();
        let root = fixture._root.path();
        let (fake, state, puts) = (
            root.join("fake-gh"),
            root.join("merge-state"),
            root.join("puts"),
        );
        fs::write(
            &fake,
            format!(
                r#"#!/usr/bin/env python3
import json, sys
argv = sys.argv[1:]
args = ' '.join(argv)
if argv[:2] == ['repo', 'view']:
    print(json.dumps({{'nameWithOwner': 'o/r'}}))
elif 'mergeStateStatus' in args:
    print(json.dumps({{'data': {{'node': {{
        'mergeStateStatus': open({state:?}).read(), 'headRefOid': 'abc',
        'repository': {{'rebaseMergeAllowed': True, 'squashMergeAllowed': True,
                       'mergeCommitAllowed': True}}}}}}}}))
elif 'PUT' in argv:
    open({puts:?}, 'a').write(args + '\n')
    print('{{}}')
else:
    print('{{}}')
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let client = GithubClient::new(
            fixture.ctx.processes.clone(),
            fixture.ctx.config.paths.main_clone.clone(),
            GithubOptions::from_config(&fixture.ctx.config, false),
        )
        .with_gh_program(fake);
        let target = PrMergeTarget {
            id: "PR".into(),
            number: 42,
            base_ref_name: "main".into(),
            head_ref_oid: "abc".into(),
            landing: Default::default(),
        };
        fs::write(&state, "BLOCKED").unwrap();
        let merge = || merge_run(&fixture.ctx, &client, "one", &target);
        assert_eq!(merge().await.unwrap(), 1);
        assert!(!puts.exists(), "a blocked pull request is left to a person");
        fs::write(&state, "CLEAN").unwrap();
        assert_eq!(merge().await.unwrap(), 0);
        let sent = fs::read_to_string(&puts).unwrap();
        assert!(sent.contains("repos/o/r/pulls/42/merge"), "{sent}");
        assert!(sent.contains("sha=abc") && sent.contains("merge_method=rebase"));
        fixture.close().await.unwrap();
    }

    /// `wt merge` leaves the record `pr.merge_dropped` compares GitHub
    /// against, and `wt merge --cancel` takes it away.
    #[tokio::test]
    async fn arming_records_the_merge_and_cancelling_forgets_it() {
        let fixture = CommandFixture::new().await.unwrap();
        let fake = fixture._root.path().join("fake-gh");
        fs::write(
            &fake,
            r#"#!/usr/bin/env python3
import json, sys
argv = sys.argv[1:]
args = ' '.join(argv)
if argv[:2] == ['repo', 'view']:
    print(json.dumps({'nameWithOwner': 'o/r'}))
elif argv[:2] == ['pr', 'merge']:
    pass
elif 'repos/o/r/pulls/42' in args:
    print('{}')
elif 'mergeQueue(branch' in args:
    print(json.dumps({'data': {'repository': {'mergeQueue': None}}}))
elif 'enablePullRequestAutoMerge' in args:
    print(json.dumps({'data': {'enablePullRequestAutoMerge': {'pullRequest': {'number': 42}}}}))
elif 'autoMergeRequest' in args:
    print(json.dumps({'data': {'node': {'mergeQueueEntry': None, 'autoMergeRequest': {'enabledAt': 'x'}}}}))
else:
    print(json.dumps({'number': 42, 'baseRefName': 'main', 'state': 'OPEN', 'isDraft': False,
                      'title': 'Ready', 'id': 'PR_fake', 'headRefOid': 'abc'}))
"#,
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let client = GithubClient::new(
            fixture.ctx.processes.clone(),
            fixture.ctx.config.paths.main_clone.clone(),
            GithubOptions::from_config(&fixture.ctx.config, false),
        )
        .with_gh_program(fake);
        let args = |cancel| MergeArgs {
            slug: Some("one".into()),
            cancel,
        };
        let stored = || async {
            fixture
                .ctx
                .database
                .call(|store| Ok(store.read_slug_state("one")?))
                .await
                .unwrap()
                .unwrap_or_default()["mergeArm"]
                .clone()
        };
        assert_eq!(
            run_with_client(&fixture.ctx, &args(false), &client)
                .await
                .unwrap(),
            0
        );
        let arm: wt_core::MergeArm = serde_json::from_value(stored().await).unwrap();
        assert_eq!((arm.pr, arm.head.as_deref()), (42, Some("abc")));
        assert_eq!(arm.mechanism, wt_core::MergeMechanism::AutoMerge);
        assert_eq!(
            run_with_client(&fixture.ctx, &args(true), &client)
                .await
                .unwrap(),
            0
        );
        assert!(stored().await.is_null());
        fixture.close().await.unwrap();
    }
}
