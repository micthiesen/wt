//! `wt next`: keep a worktree whose PR landed and start its next PR there.
//!
//! The worktree keeps its slug, directory, sessions, section and status
//! history. Only its branch changes: a fresh branch from the latest trunk has
//! no PR history, so every PR-keyed surface (board, automations, `wt fleet`)
//! sees "no PR yet" and then the new PR, never the merged one.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use clap::Args;
use serde::Deserialize;
use wt_platform::{lock::FileLock, process::CommandSpec};
use wt_store::{BaseUpdate, TitleSource};
use wt_tui::CreationTitle;

use wt_app_core::context::AppContext;
use wt_ops::commands::new::{IssueTitleLookup, initial_title};
use wt_ops::commands::resolve::{resolve_worktree, run_git};

const USAGE: &str =
    "usage: wt next [BRANCH] (--title TITLE | --issue ID) [--slug SLUG] [--gh N|none]";

#[derive(Debug, Clone, Args, Default)]
pub struct NextArgs {
    /// Branch for the next PR; a name without `/` gets the configured prefix.
    /// Defaults to `<prefix>/<slug>-<n>`, the first unused name.
    #[arg(value_name = "BRANCH")]
    pub branch: Option<String>,
    /// The worktree to continue, by slug, branch or ID (default: the current one).
    #[arg(long, value_name = "SLUG")]
    pub slug: Option<String>,
    /// What the next PR delivers. Required unless `--issue` names a tracker
    /// issue to take the title from.
    #[arg(long, short = 't', value_name = "TITLE")]
    pub title: Option<String>,
    /// Tracker issue of the next PR (`none` asserts that it has none).
    #[arg(long, value_name = "ID")]
    pub issue: Option<String>,
    /// GitHub issue of the next PR (`none` clears the link).
    #[arg(long, value_name = "N")]
    pub gh: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BranchPr {
    number: u64,
    state: String,
    head_ref_oid: String,
    base_ref_name: String,
    is_cross_repository: bool,
}

pub async fn run(ctx: &AppContext, args: &NextArgs) -> Result<i32> {
    run_with(ctx, args, true).await
}

/// `github` false reads no pull requests, as with `WT_GITHUB=off`.
async fn run_with(ctx: &AppContext, args: &NextArgs, github: bool) -> Result<i32> {
    let issue = match args.issue.as_deref().map(str::trim) {
        None => None,
        Some(value) if value.eq_ignore_ascii_case("none") => Some(String::new()),
        Some(value) if wt_ops::commands::issue::valid_issue_id(&value.to_ascii_uppercase()) => {
            Some(value.to_ascii_uppercase())
        }
        Some(value) => {
            eprintln!("not an issue id: {value} (expected e.g. COZ-2185, or none)\n{USAGE}");
            return Ok(2);
        }
    };
    let gh = match args.gh.as_deref().map(str::trim) {
        None => None,
        Some(value) if value.eq_ignore_ascii_case("none") => Some(None),
        Some(value) => match value.trim_start_matches('#').parse::<u64>() {
            Ok(number) if number > 0 => Some(Some(number)),
            _ => {
                eprintln!("--gh takes an issue number or none\n{USAGE}");
                return Ok(2);
            }
        },
    };
    // The old title names work that landed, so the new PR must bring its own.
    let given = args.title.as_deref().map(str::trim).unwrap_or_default();
    let title = match issue.as_deref() {
        _ if !given.is_empty() => CreationTitle::Given(given.to_owned()),
        Some(id) if !id.is_empty() => CreationTitle::Issue(id.to_owned()),
        _ => {
            eprintln!("wt next needs the next PR's title: pass --title or --issue <ID>\n{USAGE}");
            return Ok(2);
        }
    };
    if given.chars().any(char::is_control) {
        eprintln!("a title is one line of text");
        return Ok(2);
    }
    let row = match resolve_worktree(ctx, args.slug.as_deref()).await {
        Ok(row) if !row.is_main => row,
        Ok(_) => {
            eprintln!("the main clone stays on trunk; run wt next inside a worktree");
            return Ok(1);
        }
        Err(error) => {
            eprintln!("{error}");
            return Ok(1);
        }
    };
    let slug = row.target.slug().to_owned();
    let path = Path::new(&row.target.path).to_path_buf();
    let old_branch = row.target.branch.clone();
    let trunk = ctx.config.branch.base.clone();
    if old_branch.is_empty() || row.detached {
        eprintln!("{slug} is not on a branch; check out its branch before wt next");
        return Ok(1);
    }
    // Removal, restack and creation hold this lock while they change the
    // checkout; never wait behind one.
    let Some(_lock) = FileLock::try_acquire(&ctx.config.paths.lock_dir, &slug, "next").await?
    else {
        eprintln!("{slug} is busy with another wt operation; retry when it finishes");
        return Ok(1);
    };

    let checked_out = git_text(ctx, &path, ["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .unwrap_or_default();
    if checked_out.trim() != old_branch {
        eprintln!("{slug} switched branches while wt next started; retry");
        return Ok(1);
    }
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    // A live worktree stacked on this branch would be left based on a
    // deleted branch. Its restack reparents it once this PR landed. Removed
    // worktrees keep their records, so only checkouts that exist count.
    let live = ctx
        .repository
        .inventory(&ctx.cancellation)
        .await?
        .into_iter()
        .filter(|row| !row.is_main)
        .map(|row| row.target.slug().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    if let Some(child) = live.iter().find(|other| {
        **other != slug
            && state["slugs"][other.as_str()]["baseBranch"].as_str() == Some(old_branch.as_str())
    }) {
        eprintln!(
            "{child} is stacked on {old_branch}; restack it (`wt restack {child}`) before starting the next PR here"
        );
        return Ok(1);
    }
    let previous = (
        state["slugs"][&slug]["baseBranch"]
            .as_str()
            .map(str::to_owned),
        state["slugs"][&slug]["baseSha"].as_str().map(str::to_owned),
    );

    let dirty = git_text(
        ctx,
        &path,
        ["status", "--porcelain", "--untracked-files=no"],
    )
    .await?;
    if !dirty.trim().is_empty() {
        eprintln!(
            "{slug} has uncommitted changes to tracked files; commit them to {old_branch} (and land them) or discard them first"
        );
        return Ok(1);
    }
    let trunk_ref = format!("refs/remotes/origin/{trunk}");
    let fetched = run_git(
        ctx,
        &path,
        [
            "fetch",
            "--quiet",
            "origin",
            &format!("+refs/heads/{trunk}:{trunk_ref}"),
        ],
    )
    .await?;
    if !fetched.status.success() {
        eprintln!(
            "could not fetch origin/{trunk}: {}",
            fetched.stderr_text().trim()
        );
        return Ok(1);
    }
    let trunk_tip = rev(ctx, &path, &trunk_ref).await?;
    let head = rev(ctx, &path, "HEAD").await?;

    let prs = branch_prs(ctx, &path, &old_branch, github).await?;
    let mut contained = run_git(
        ctx,
        &path,
        ["merge-base", "--is-ancestor", &head, &trunk_tip],
    )
    .await?
    .status
    .success();
    // A checkout rebased, or with trunk merged in, after the push that
    // merged holds only copies of that work: judge it as the merged head.
    let mut landed_head = head.clone();
    if !contained {
        for pr in prs.iter().filter(|pr| {
            !pr.is_cross_repository
                && pr.state == "MERGED"
                && pr.base_ref_name == trunk
                && pr.head_ref_oid != head
        }) {
            let held = wt_vcs::published_head_holds_everything(
                &pr.head_ref_oid,
                &head,
                &trunk_tip,
                |args| async {
                    let output = run_git(ctx, &path, args).await.ok()?;
                    (!output.stdout_truncated).then(|| wt_vcs::GitRead {
                        code: output.status.code(),
                        stdout: output.stdout_text(),
                    })
                },
            )
            .await;
            if matches!(held, wt_vcs::BeyondBase::Nothing(_)) {
                landed_head.clone_from(&pr.head_ref_oid);
                break;
            }
        }
    }
    // Commits made on top of the head a recorded merge landed at are the
    // next PR's work: they go to the new branch instead of being refused.
    // Only that recorded head, itself proven landed, is carried from.
    let mut carried = None;
    if landed(&prs, &landed_head, &trunk, contained) == Landed::No
        && let Some((_, merged)) = super::merged_hint::merged_head(ctx, &row, &state).await
        && merged != head
    {
        let merged_contained = run_git(
            ctx,
            &path,
            ["merge-base", "--is-ancestor", &merged, &trunk_tip],
        )
        .await?
        .status
        .success();
        if matches!(
            landed(&prs, &merged, &trunk, merged_contained),
            Landed::Yes(_)
        ) {
            let range = format!("{merged}..{head}");
            // A rebase lays merges flat and drops what a merge commit itself
            // changed, and the old branch is deleted afterwards: never carry
            // a merge.
            let merges = git_text(ctx, &path, ["rev-list", "--merges", &range]).await?;
            if let Some(merge) = merges.lines().next() {
                eprintln!(
                    "{old_branch} has merge commit {} after the merged head {}; wt next carries only plain commits, and replaying a merge would lose what it changed. Move the work with `wt new --base {old_branch}`, or rebase it onto {} without merges first",
                    short(merge),
                    short(&merged),
                    short(&merged)
                );
                return Ok(1);
            }
            let count =
                git_text(ctx, &path, ["rev-list", "--count", "--no-merges", &range]).await?;
            carried = Some(count.trim().parse::<usize>().unwrap_or(0));
            landed_head = merged;
            contained = merged_contained;
        }
    }
    match landed(&prs, &landed_head, &trunk, contained) {
        Landed::Yes(proof) if carried.is_some() => {
            let count = carried.unwrap_or_default();
            println!(
                "{old_branch} landed at {} ({proof}); the {count} commit(s) on top of it go to the next branch",
                short(&landed_head)
            );
        }
        Landed::Yes(proof) if landed_head != head => {
            println!("{old_branch} landed ({proof}; this checkout holds only copies of it)");
        }
        Landed::Yes(proof) => println!("{old_branch} landed ({proof})"),
        Landed::Open(number) => {
            eprintln!(
                "#{number} from {old_branch} is still open; land or close it before starting the next PR here"
            );
            return Ok(1);
        }
        Landed::No => {
            eprintln!(
                "{old_branch} has commits that are not in origin/{trunk} or in the head of a PR merged into {trunk}; land them first, or move them with `wt new --base {old_branch}`"
            );
            return Ok(1);
        }
    }

    let branch = match &args.branch {
        Some(name) => {
            let name = name.trim();
            let name = if name.contains('/') {
                name.to_owned()
            } else {
                prefixed(ctx, name)
            };
            if name.is_empty() || !valid_branch_name(ctx, &path, &name).await? {
                eprintln!("not a valid branch name: {name}\n{USAGE}");
                return Ok(2);
            }
            if local_branch_exists(ctx, &path, &name).await?
                || remote_branches(ctx, &path, &format!("refs/heads/{name}"))
                    .await?
                    .contains(&name)
            {
                eprintln!("branch {name} already exists locally or on origin; choose another name");
                return Ok(1);
            }
            if let Some(pr) = branch_prs(ctx, &path, &name, github)
                .await?
                .into_iter()
                .find(|pr| !pr.is_cross_repository)
            {
                eprintln!(
                    "branch {name} already had PR #{}; GitHub would refuse another from it; choose another name",
                    pr.number
                );
                return Ok(1);
            }
            name
        }
        None => {
            let stem = prefixed(ctx, &format!("{slug}-"));
            let taken = remote_branches(ctx, &path, &format!("refs/heads/{stem}*")).await?;
            let mut found = None;
            for n in 2..1000 {
                let candidate = format!("{stem}{n}");
                // A merged branch is usually deleted (locally by wt next, on
                // origin by GitHub or a rule), but its name still carries
                // the pull request, and GitHub refuses a second one from it.
                if candidate != old_branch
                    && !taken.contains(&candidate)
                    && !local_branch_exists(ctx, &path, &candidate).await?
                    && !branch_prs(ctx, &path, &candidate, github)
                        .await?
                        .iter()
                        .any(|pr| !pr.is_cross_repository)
                {
                    found = Some(candidate);
                    break;
                }
            }
            found.context("no unused <slug>-<n> branch name; pass a branch name")?
        }
    };

    let lookup = IssueTitleLookup::start(ctx, &title);
    // Record the base first. With the trunk tip as the anchor and HEAD still
    // on the landed branch (contained in, or squashed into, the trunk), the
    // worktree has no own commits, so a later failure can never leave it
    // reading as landed and clean against a stale anchor.
    match write_base(
        ctx,
        &slug,
        (previous.0.as_deref(), previous.1.as_deref()),
        &trunk,
        &trunk_tip,
    )
    .await?
    {
        BaseUpdate::Updated => {}
        BaseUpdate::Stale => {
            eprintln!(
                "{slug}'s fork base changed while wt next ran; nothing was switched, retry from the current state"
            );
            return Ok(1);
        }
        BaseUpdate::Cycle => {
            eprintln!(
                "recording {trunk} as {slug}'s fork base would create a stack cycle; nothing was switched"
            );
            return Ok(1);
        }
    }
    // The agent session is not under the operation lock: refuse if it
    // committed since the landing proof.
    if rev(ctx, &path, "HEAD").await? != head {
        restore_base(ctx, &slug, &previous, &trunk, &trunk_tip).await;
        eprintln!("{old_branch} moved while wt next ran; nothing was switched, retry");
        return Ok(1);
    }
    // With commits to carry, the new branch starts at the old head (the
    // tree does not change) and those commits are replayed onto the trunk
    // tip; any failure puts the checkout back as it was.
    let start = if carried.is_some() {
        head.as_str()
    } else {
        trunk_tip.as_str()
    };
    // The board sees the checkout change before the new branch is recorded
    // below, and would tell the session it left its branch. Taking that
    // notice's one claim first keeps it unsent.
    let claim = (slug.clone(), branch.clone());
    let claimed = ctx
        .database
        .call(move |store| Ok(store.claim_off_branch_notice(&claim.0, &claim.1)?))
        .await
        .unwrap_or(false);
    let unclaim = || async {
        if claimed {
            let claim = (slug.clone(), branch.clone());
            let _ = ctx
                .database
                .call(move |store| Ok(store.release_off_branch_notice(&claim.0, &claim.1)?))
                .await;
        }
    };
    let switched = run_git(
        ctx,
        &path,
        ["switch", "--no-track", "-c", branch.as_str(), start],
    )
    .await?;
    if switched.status.success()
        && carried.is_some()
        && let Err(refusal) = replay(
            ctx,
            &path,
            Replay {
                merged: &landed_head,
                onto: &trunk_tip,
                trunk: &trunk,
                old_branch: &old_branch,
                branch: &branch,
            },
        )
        .await?
    {
        restore_base(ctx, &slug, &previous, &trunk, &trunk_tip).await;
        unclaim().await;
        eprintln!("{refusal}");
        return Ok(1);
    }
    if !switched.status.success() {
        restore_base(ctx, &slug, &previous, &trunk, &trunk_tip).await;
        unclaim().await;
        eprintln!(
            "could not create {branch} at origin/{trunk}: {}",
            switched.stderr_text().trim()
        );
        return Ok(1);
    }
    // As `wt new` does: a bare `gh pr create` otherwise targets the
    // repository's default branch, which need not be this trunk.
    let merge_base_key = format!("branch.{branch}.gh-merge-base");
    let merge_base_note = match run_git(
        ctx,
        &path,
        ["config", merge_base_key.as_str(), trunk.as_str()],
    )
    .await
    {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(output.stderr_text().trim().to_owned()),
        Err(error) => Some(format!("{error:#}")),
    }
    .map(|error| {
        format!(
            "  warning: {merge_base_key} was not set ({error}); pass --base {trunk} to gh pr create"
        )
    });
    // The worktree is for the new branch now; the landed one was left on
    // purpose and is not one of its other branches.
    let record = (slug.clone(), branch.clone());
    if let Err(error) = ctx
        .database
        .call(move |store| Ok(store.set_slug_branch(&record.0, &record.1)?))
        .await
    {
        eprintln!("warning: {branch} was not recorded as {slug}'s branch ({error:#})");
    }
    // A review stamp vouches for the landed work, not the next PR's.
    let write_slug = slug.clone();
    let stamp_note = match ctx
        .database
        .call(move |store| Ok(store.clear_stamp(&write_slug)?))
        .await
    {
        Ok(Some(stamp)) => Some(format!(
            "  cleared the {} stamp: it was for the landed work",
            stamp.skill
        )),
        Ok(None) => None,
        Err(error) => Some(format!(
            "  warning: the review stamp was not cleared ({error:#}); `wt status --clear` removes it"
        )),
    };
    // A check still owed belongs to the work being left: mark it, so the
    // next pull request's check cannot replace it unseen.
    let mut left_notes = Vec::new();
    let left = left_for(&prs, &landed_head, &trunk);
    let label = left.label();
    if let wt_core::LeftFor::Pr(pr) = &left
        && let Err(error) = wt_ops::provider::track(ctx, &slug, *pr).await
    {
        left_notes.push(format!(
            "  warning: #{pr} was not recorded for the verification provider ({error}); its checks may not be listed for this worktree"
        ));
    }
    let write_slug = slug.clone();
    match ctx
        .database
        .call(move |store| Ok(store.leave_checks(&write_slug, &left)?))
        .await
    {
        Ok(marked) => left_notes.extend(marked.into_iter().map(|(stage, check)| {
            let stage = stage.as_str();
            format!(
                "  still owed for {label}, the {stage} check: {}\n    --verify-in-{stage} with other steps keeps it as a step; the same steps take it up for the next PR",
                wt_app_core::watch_view::headline(&check.steps)
            )
        })),
        Err(error) => left_notes.push(format!(
            "  warning: the checks still owed were not marked as {label}'s ({error:#}); a new --verify-in-<stage> would replace them"
        )),
    }
    let issue_title = lookup.finish().await;
    let (new_title, source) = initial_title(title, TitleSource::Agent, issue_title)
        .context("wt next always has a title")?;
    let write_slug = slug.clone();
    let shown = new_title.clone();
    let title_note = ctx
        .database
        .call(move |store| Ok(store.reset_slug_title(&write_slug, &new_title, source)?))
        .await
        .err()
        .map(|error| {
            format!("  warning: the title was not updated ({error:#}); set it with `wt title`")
        })
        .unwrap_or_else(|| format!("  title: {shown}"));
    let mut issue_note = None;
    if issue.is_some() || gh.is_some() {
        let write_slug = slug.clone();
        let written = ctx
            .database
            .call(move |store| {
                if let Some(issue) = issue.as_deref() {
                    store.set_slug_issue_id(&write_slug, Some(issue))?;
                }
                if let Some(gh) = gh {
                    store.set_slug_github_issue(&write_slug, gh)?;
                }
                Ok(())
            })
            .await;
        issue_note = Some(match written {
            Ok(()) => "  issue links updated; `wt issue` shows them".to_owned(),
            Err(error) => format!(
                "  warning: issue links were not updated ({error:#}); set them with `wt issue {slug}`"
            ),
        });
    }
    // Last, and only at the proven head: a branch that moved is kept.
    let deleted = run_git(
        ctx,
        &path,
        [
            "update-ref",
            "-d",
            &format!("refs/heads/{old_branch}"),
            head.as_str(),
        ],
    )
    .await?
    .status
    .success();

    println!(
        "✓ {} is on {branch} at origin/{trunk} {}",
        wt_ops::commands::resolve::worktree_label(ctx, &slug).await,
        short(&trunk_tip)
    );
    if let Some(count) = carried {
        let now = git_text(
            ctx,
            &path,
            ["rev-list", "--count", &format!("{trunk_tip}..HEAD")],
        )
        .await
        .unwrap_or_default();
        let now = now.trim().parse::<usize>().unwrap_or(count);
        let dropped = if now < count {
            format!("; origin/{trunk} already held the other {}", count - now)
        } else {
            String::new()
        };
        println!("  carried {now} of the {count} commit(s) made after the merge{dropped}");
    }
    if deleted {
        println!("  deleted local branch {old_branch} (its work landed)");
    } else {
        println!("  kept local branch {old_branch}: it could not be deleted at its landed head");
    }
    println!("{title_note}");
    if let Some(note) = issue_note {
        println!("{note}");
    }
    if let Some(note) = stamp_note {
        println!("{note}");
    }
    if let Some(note) = merge_base_note {
        println!("{note}");
    }
    for note in left_notes {
        println!("{note}");
    }
    println!(
        "next: `wt status working -m <what this PR does>`, commit, then `git push -u origin HEAD` and open the PR"
    );
    Ok(0)
}

#[derive(Debug, PartialEq, Eq)]
enum Landed {
    Yes(String),
    Open(u64),
    No,
}

/// The current branch's work is safe to leave when trunk contains its head,
/// or a PR from this repository merged into trunk with exactly this head
/// (squash merges leave trunk without the branch's own commits). A PR merged
/// into another branch is not landing, and an open PR is never left behind.
fn landed(prs: &[BranchPr], head: &str, trunk: &str, contained: bool) -> Landed {
    let own = prs.iter().filter(|pr| !pr.is_cross_repository);
    if let Some(open) = own.clone().find(|pr| pr.state == "OPEN") {
        return Landed::Open(open.number);
    }
    if contained {
        return Landed::Yes(format!("origin/{trunk} contains {}", short(head)));
    }
    match own
        .filter(|pr| pr.state == "MERGED" && pr.base_ref_name == trunk)
        .find(|pr| pr.head_ref_oid == head)
    {
        Some(pr) => Landed::Yes(format!("#{} merged into {trunk} at this head", pr.number)),
        None => Landed::No,
    }
}

/// The landed work a branch is left for: the pull request merged into
/// trunk at exactly this head, else the head itself, which trunk then
/// contains (see [`landed`]). A pull request merged at another head is not
/// taken for this work: its number could name something long deployed.
fn left_for(prs: &[BranchPr], head: &str, trunk: &str) -> wt_core::LeftFor {
    prs.iter()
        .find(|pr| {
            !pr.is_cross_repository
                && pr.state == "MERGED"
                && pr.base_ref_name == trunk
                && pr.head_ref_oid == head
        })
        .map_or_else(
            || wt_core::LeftFor::Commit(head.to_owned()),
            |pr| wt_core::LeftFor::Pr(pr.number),
        )
}

/// The branch's pull requests; none with GitHub switched off, where a
/// landing rests on trunk containing the head.
async fn branch_prs(
    ctx: &AppContext,
    path: &Path,
    branch: &str,
    github: bool,
) -> Result<Vec<BranchPr>> {
    if !github || std::env::var("WT_GITHUB").as_deref() == Ok("off") {
        return Ok(Vec::new());
    }
    let output = ctx
        .processes
        .run(
            CommandSpec::new("gh")
                .args([
                    "pr",
                    "list",
                    "--state",
                    "all",
                    "--head",
                    branch,
                    "--json",
                    "number,state,headRefOid,baseRefName,isCrossRepository",
                ])
                .cwd(path),
            &ctx.cancellation,
        )
        .await?
        .checked("gh pr list")?;
    serde_json::from_slice(&output.stdout).context("parse `gh pr list` output")
}

/// Commits to carry: those above `merged` on the new `branch`, which is
/// checked out at the old branch's head, go onto `onto`.
struct Replay<'a> {
    merged: &'a str,
    onto: &'a str,
    trunk: &'a str,
    old_branch: &'a str,
    branch: &'a str,
}

/// How long the replay may run: a long series of commits on a large tree
/// takes longer than the ordinary 45 s git bound.
const REPLAY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// One git command of the replay or its rollback. The rollback runs even
/// after the command was cancelled (Ctrl+C), so it does not take the
/// command's cancellation.
async fn replay_git<const N: usize>(
    ctx: &AppContext,
    path: &Path,
    args: [&str; N],
    timeout: Option<Duration>,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<wt_platform::process::ProcessOutput> {
    let mut spec = CommandSpec::new("git").args(args).cwd(path);
    if let Some(timeout) = timeout {
        spec.timeout = timeout;
    }
    Ok(ctx.processes.run(spec, cancellation).await?)
}

/// Rebase the carried commits onto the trunk tip. When that fails, times
/// out or is cancelled (a conflict, untracked files in the way) the rebase
/// is aborted, the old branch is checked out again and the new one deleted,
/// so branch, HEAD and tree are as they were; the `Err` says what happened,
/// which rollback steps did not succeed, and what to do.
async fn replay(ctx: &AppContext, path: &Path, replay: Replay<'_>) -> Result<Result<(), String>> {
    let Replay {
        merged,
        onto,
        trunk,
        old_branch,
        branch,
    } = replay;
    // The user's configuration must not stash, squash fixups or move other
    // branches' refs as a side effect, and no hook may veto, edit or react
    // to the replayed commits.
    let rebased = replay_git(
        ctx,
        path,
        [
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "rebase.autoStash=false",
            "-c",
            "rebase.autoSquash=false",
            "-c",
            "rebase.updateRefs=false",
            "rebase",
            "--no-verify",
            "--onto",
            onto,
            merged,
        ],
        Some(REPLAY_TIMEOUT),
        &ctx.cancellation,
    )
    .await;
    let failure = match &rebased {
        Ok(output) if output.status.success() => return Ok(Ok(())),
        Ok(output) => output.stderr_text().trim().to_owned(),
        Err(error) => format!("{error:#}"),
    };
    let rollback = tokio_util::sync::CancellationToken::new();
    let run = |args: &[&str]| {
        let mut spec = CommandSpec::new("git").args(args).cwd(path);
        spec.timeout = Duration::from_secs(60);
        let rollback = rollback.clone();
        async move {
            ctx.processes
                .run(spec, &rollback)
                .await
                .is_ok_and(|output| output.status.success())
        }
    };
    let stopped = replay_git(
        ctx,
        path,
        ["log", "-1", "--format=%h %s", "REBASE_HEAD"],
        None,
        &rollback,
    )
    .await
    .ok()
    .filter(|output| output.status.success())
    .map(|output| output.stdout_text().trim().to_owned())
    .filter(|line| !line.is_empty());
    // Fails harmlessly when the rebase never started.
    run(&["rebase", "--abort"]).await;
    let switched_back = run(&["switch", old_branch]).await;
    let deleted = switched_back && run(&["branch", "-D", branch]).await;
    let short_merged = short(merged);
    let what = match stopped {
        Some(commit) => format!("commit {commit} conflicts with origin/{trunk}"),
        None => format!(
            "the commits after the merge could not be replayed onto origin/{trunk}: {failure}"
        ),
    };
    let state = match (switched_back, deleted) {
        (true, true) => {
            format!("nothing was switched: {old_branch} and its checkout are as they were")
        }
        (true, false) => format!(
            "{old_branch} and its checkout are as they were, but the new branch {branch} could not be deleted: delete it with `git branch -D {branch}`"
        ),
        (false, _) => format!(
            "the checkout could not be put back on {old_branch}: check `git status` (finish with `git rebase --abort` if a rebase is in progress), then `git switch {old_branch}` and `git branch -D {branch}`"
        ),
    };
    Ok(Err(format!(
        "{what}; {state}.\nTo carry them by hand: `git branch {old_branch}-carry && git reset --hard {short_merged}`, then `wt next --title \"<outcome>\"` and `git cherry-pick {short_merged}..{old_branch}-carry`, resolving the conflict there."
    )))
}

/// Write the base only while the record is still what this run read.
async fn write_base(
    ctx: &AppContext,
    slug: &str,
    expected: (Option<&str>, Option<&str>),
    branch: &str,
    sha: &str,
) -> Result<BaseUpdate> {
    let branches = ctx
        .repository
        .inventory(&ctx.cancellation)
        .await?
        .into_iter()
        .map(|row| (row.target.branch.clone(), row.target.slug().to_owned()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let expected = (expected.0.map(str::to_owned), expected.1.map(str::to_owned));
    let (slug, branch, sha) = (slug.to_owned(), branch.to_owned(), sha.to_owned());
    let outcome = ctx
        .database
        .call(move |store| {
            Ok(store.set_slug_base_checked(
                &slug,
                (expected.0.as_deref(), expected.1.as_deref()),
                &branch,
                &sha,
                &branches,
            )?)
        })
        .await?;
    Ok(outcome)
}

/// Undo `write_base` when the switch did not happen. Best effort: a record
/// at the trunk tip only understates the old branch's own work.
async fn restore_base(
    ctx: &AppContext,
    slug: &str,
    previous: &(Option<String>, Option<String>),
    trunk: &str,
    trunk_tip: &str,
) {
    let (Some(branch), Some(sha)) = previous else {
        return;
    };
    let _ = write_base(ctx, slug, (Some(trunk), Some(trunk_tip)), branch, sha).await;
}

async fn local_branch_exists(ctx: &AppContext, path: &Path, branch: &str) -> Result<bool> {
    Ok(run_git(
        ctx,
        path,
        [
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .await?
    .status
    .success())
}

/// Branch names on origin matching an exact `refs/heads/...` pattern.
async fn remote_branches(
    ctx: &AppContext,
    path: &Path,
    pattern: &str,
) -> Result<std::collections::BTreeSet<String>> {
    let output = run_git(ctx, path, ["ls-remote", "origin", pattern]).await?;
    if !output.status.success() {
        anyhow::bail!(
            "could not list branches on origin: {}",
            output.stderr_text().trim()
        );
    }
    Ok(output
        .stdout_text()
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter_map(|reference| reference.strip_prefix("refs/heads/"))
        .map(str::to_owned)
        .collect())
}

async fn valid_branch_name(ctx: &AppContext, path: &Path, name: &str) -> Result<bool> {
    Ok(run_git(ctx, path, ["check-ref-format", "--branch", name])
        .await?
        .status
        .success())
}

/// `wt new` names branches `<prefix>/<name>`.
fn prefixed(ctx: &AppContext, name: &str) -> String {
    match ctx.config.branch.prefix.trim_end_matches('/') {
        "" => name.to_owned(),
        prefix => format!("{prefix}/{name}"),
    }
}

async fn rev(ctx: &AppContext, path: &Path, reference: &str) -> Result<String> {
    Ok(git_text(
        ctx,
        path,
        ["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )
    .await?
    .trim()
    .to_owned())
}

async fn git_text<const N: usize>(
    ctx: &AppContext,
    path: &Path,
    args: [&str; N],
) -> Result<String> {
    Ok(run_git(ctx, path, args)
        .await?
        .checked("git")?
        .stdout_text())
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_ops::commands::resolve::Inventory;

    #[tokio::test]
    async fn the_next_pr_needs_a_title_or_an_issue_to_take_one_from() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        for args in [
            NextArgs::default(),
            NextArgs {
                title: Some("  ".into()),
                ..Default::default()
            },
            NextArgs {
                issue: Some("none".into()),
                ..Default::default()
            },
            NextArgs {
                title: Some("two\nlines".into()),
                ..Default::default()
            },
        ] {
            assert_eq!(run(&fixture.ctx, &args).await.unwrap(), 2, "{args:?}");
        }
        fixture.close().await.unwrap();
    }

    fn pr(number: u64, state: &str, head: &str, base: &str, fork: bool) -> BranchPr {
        BranchPr {
            number,
            state: state.into(),
            head_ref_oid: head.into(),
            base_ref_name: base.into(),
            is_cross_repository: fork,
        }
    }

    #[test]
    fn landing_needs_trunk_containment_or_an_exact_merge_into_trunk() {
        let staging = "staging";
        // Merge-commit and rebase merges: trunk contains the head.
        assert!(matches!(landed(&[], "h", staging, true), Landed::Yes(_)));
        // Squash merge: only an exact merged head into trunk proves it.
        let squash = [pr(7, "MERGED", "h", staging, false)];
        assert!(matches!(
            landed(&squash, "h", staging, false),
            Landed::Yes(_)
        ));
        // New commits after that merge are not landed.
        assert_eq!(landed(&squash, "newer", staging, false), Landed::No);
        // A PR merged into its stack parent is not in trunk.
        let stacked = [pr(8, "MERGED", "h", "parent", false)];
        assert_eq!(landed(&stacked, "h", staging, false), Landed::No);
        // A fork's same-named branch proves nothing about this one.
        let fork = [pr(9, "MERGED", "h", staging, true)];
        assert_eq!(landed(&fork, "h", staging, false), Landed::No);
        // An open PR blocks even when trunk contains the head.
        let open = [
            pr(7, "MERGED", "h", staging, false),
            pr(10, "OPEN", "h", staging, false),
        ];
        assert_eq!(landed(&open, "h", staging, true), Landed::Open(10));
        // A fork's open PR does not.
        let fork_open = [pr(11, "OPEN", "h", staging, true)];
        assert!(matches!(
            landed(&fork_open, "h", staging, true),
            Landed::Yes(_)
        ));
    }

    #[test]
    fn the_checks_still_owed_belong_to_the_pull_request_merged_at_this_head_or_to_the_head() {
        use wt_core::LeftFor;
        let staging = "staging";
        // A branch that landed without a pull request is named by its head.
        assert_eq!(left_for(&[], "h", staging), LeftFor::Commit("h".into()));
        let prs = [
            pr(5, "MERGED", "old", staging, false),
            pr(8, "CLOSED", "h", staging, false),
            pr(9, "MERGED", "h", "parent", false),
            pr(12, "MERGED", "h", staging, true),
            pr(7, "MERGED", "h", staging, false),
        ];
        assert_eq!(left_for(&prs, "h", staging), LeftFor::Pr(7));
        // No pull request merged at this head: an older one is not this work.
        assert_eq!(
            left_for(&prs, "moved", staging),
            LeftFor::Commit("moved".into())
        );
        assert_eq!(
            left_for(&prs[..4], "h", staging),
            LeftFor::Commit("h".into())
        );
    }

    async fn git(ctx: &AppContext, args: &[&str]) -> std::process::ExitStatus {
        run_git(ctx, &ctx.cwd, args.iter().copied())
            .await
            .unwrap()
            .status
    }

    use wt_app_core::test_support::git as out;

    async fn commit(ctx: &AppContext, file: &str, text: &str) -> String {
        std::fs::write(ctx.cwd.join(file), text).unwrap();
        out(ctx, &["add", file]).await;
        out(ctx, &["commit", "-qm", text]).await;
        out(ctx, &["rev-parse", "HEAD"]).await
    }

    /// What one row holds at a moment: branch, HEAD, tracked changes, the
    /// branches named like it and its recorded fork base.
    /// The branch the off-branch notice is claimed for, if any.
    async fn notice_claim(ctx: &AppContext) -> Option<String> {
        ctx.database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap()["slugs"]["one"][wt_core::OFF_BRANCH_NOTICE]
            .as_str()
            .map(str::to_owned)
    }

    async fn snapshot(ctx: &AppContext) -> (String, String, String, String, Option<String>) {
        let base = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap()["slugs"]["one"]["baseSha"]
            .as_str()
            .map(str::to_owned);
        (
            out(ctx, &["symbolic-ref", "--short", "HEAD"]).await,
            out(ctx, &["rev-parse", "HEAD"]).await,
            out(ctx, &["status", "--porcelain"]).await,
            out(ctx, &["branch", "--list", "feature/one*"]).await,
            base,
        )
    }

    struct Merged {
        /// The head the pull request merged at.
        merged: String,
        /// origin's trunk, one commit past the merged head.
        trunk: String,
        /// The commit made on the branch after the merge.
        after: String,
    }

    /// Worktree "one" whose work merged into origin's main, which has moved
    /// on since, with one more commit made on the branch after the merge.
    /// `clash` makes that commit and trunk's change the same file;
    /// `recorded` writes the merge into the worktree's history.
    async fn merged_then_committed(
        fixture: &wt_app_core::test_support::CommandFixture,
        clash: bool,
        recorded: bool,
    ) -> Merged {
        let ctx = &fixture.ctx;
        let anchor = out(ctx, &["rev-parse", "HEAD"]).await;
        let merged = commit(ctx, "work.txt", "merged work\n").await;
        fixture.add_empty_origin().await;
        let trunk = commit(
            ctx,
            if clash { "work.txt" } else { "trunk.txt" },
            "trunk moved on\n",
        )
        .await;
        out(ctx, &["push", "-q", "origin", "HEAD:refs/heads/main"]).await;
        out(ctx, &["reset", "-q", "--hard", &merged]).await;
        let after = commit(
            ctx,
            if clash { "work.txt" } else { "after.txt" },
            "after the merge\n",
        )
        .await;
        let landed_at = merged.clone();
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                if recorded {
                    use wt_core::{LandedOn, PrChange, WorktreeEventKind};
                    for (at, event) in [
                        (
                            1,
                            WorktreeEventKind::Pr {
                                number: 7,
                                change: PrChange::Opened,
                            },
                        ),
                        (
                            2,
                            WorktreeEventKind::Landed {
                                on: LandedOn::Base,
                                head: Some(landed_at),
                                landed_at_ms: None,
                            },
                        ),
                        (
                            3,
                            WorktreeEventKind::Pr {
                                number: 7,
                                change: PrChange::Merged,
                            },
                        ),
                    ] {
                        store.append_worktree_event("one", at, &event)?;
                    }
                }
                Ok(())
            })
            .await
            .unwrap();
        Merged {
            merged,
            trunk,
            after,
        }
    }

    fn titled() -> NextArgs {
        NextArgs {
            title: Some("The next thing".into()),
            ..NextArgs::default()
        }
    }

    #[tokio::test]
    async fn commits_made_on_a_recorded_merged_head_are_carried_to_the_next_branch() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let Merged { trunk, after, .. } = merged_then_committed(&fixture, false, true).await;
        let id = Inventory::read(ctx).await.unwrap().id("one").unwrap();
        assert_eq!(run_with(ctx, &titled(), false).await.unwrap(), 0);
        // Claimed before the switch, so the board's read of the new
        // checkout does not tell the session it left its branch.
        assert_eq!(notice_claim(ctx).await.as_deref(), Some("feature/one-2"));
        assert_eq!(
            out(ctx, &["symbolic-ref", "--short", "HEAD"]).await,
            "feature/one-2"
        );
        // The worktree keeps its ID on its next branch.
        let inventory = Inventory::read(ctx).await.unwrap();
        assert_eq!(inventory.id("one"), Some(id));
        let label = id.to_string();
        assert_eq!(
            inventory.resolve(Some(&label)).unwrap().target.branch,
            "feature/one-2"
        );
        // The commit, replayed onto origin's trunk tip, and nothing else.
        assert_eq!(out(ctx, &["rev-parse", "HEAD^"]).await, trunk);
        assert_eq!(
            out(ctx, &["log", "-1", "--format=%s"]).await,
            "after the merge"
        );
        assert_ne!(out(ctx, &["rev-parse", "HEAD"]).await, after);
        assert!(ctx.cwd.join("after.txt").exists() && ctx.cwd.join("trunk.txt").exists());
        assert_eq!(out(ctx, &["status", "--porcelain"]).await, "");
        // The old branch is gone and the fork base is the trunk tip.
        assert!(
            !git(
                ctx,
                &["show-ref", "--verify", "--quiet", "refs/heads/feature/one"]
            )
            .await
            .success()
        );
        assert_eq!(snapshot(ctx).await.4.as_deref(), Some(trunk.as_str()));
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_carried_commit_that_conflicts_leaves_everything_as_it_was() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let Merged { merged, after, .. } = merged_then_committed(&fixture, true, true).await;
        let before = snapshot(ctx).await;
        assert_eq!(before.1, after);
        assert_eq!(run_with(ctx, &titled(), false).await.unwrap(), 1);
        assert_eq!(snapshot(ctx).await, before);
        assert_eq!(notice_claim(ctx).await, None, "the claim is given back");
        assert!(
            !git(ctx, &["rev-parse", "--verify", "--quiet", "REBASE_HEAD"])
                .await
                .success()
        );
        // The refusal names the commit that conflicts.
        let onto = out(ctx, &["rev-parse", "origin/main"]).await;
        out(ctx, &["switch", "-q", "--no-track", "-c", "feature/one-2"]).await;
        let replayed = Replay {
            merged: &merged,
            onto: &onto,
            trunk: "main",
            old_branch: "feature/one",
            branch: "feature/one-2",
        };
        let refusal = replay(ctx, &ctx.cwd, replayed).await.unwrap().unwrap_err();
        assert!(
            refusal.starts_with(&format!("commit {}", &after[..7]))
                && refusal.contains(
                    "after the merge conflicts with origin/main; nothing was switched: feature/one and its checkout are as they were"
                ),
            "{refusal}"
        );
        assert_eq!(snapshot(ctx).await, before);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn commits_after_a_merge_the_history_does_not_record_are_still_refused() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        merged_then_committed(&fixture, false, false).await;
        let before = snapshot(ctx).await;
        assert_eq!(run_with(ctx, &titled(), false).await.unwrap(), 1);
        assert_eq!(snapshot(ctx).await, before);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_merge_commit_after_the_merged_head_is_never_carried() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let Merged { after, .. } = merged_then_committed(&fixture, false, true).await;
        // A side line merged in: the merge commit carries a change of its own.
        out(ctx, &["switch", "-q", "-c", "side", "HEAD^"]).await;
        commit(ctx, "side.txt", "side work\n").await;
        out(ctx, &["switch", "-q", "feature/one"]).await;
        out(ctx, &["merge", "-q", "--no-ff", "--no-commit", "side"]).await;
        std::fs::write(ctx.cwd.join("resolved.txt"), "made in the merge\n").unwrap();
        out(ctx, &["add", "resolved.txt"]).await;
        out(ctx, &["commit", "-qm", "merge side"]).await;
        assert_ne!(out(ctx, &["rev-parse", "HEAD^"]).await, "");
        assert_eq!(out(ctx, &["rev-parse", "HEAD^1"]).await, after);
        let before = snapshot(ctx).await;
        assert_eq!(run_with(ctx, &titled(), false).await.unwrap(), 1);
        assert_eq!(snapshot(ctx).await, before);
        assert!(ctx.cwd.join("resolved.txt").exists());
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_replay_that_errors_or_is_cancelled_still_rolls_everything_back() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let Merged { merged, trunk, .. } = merged_then_committed(&fixture, false, true).await;
        let before = snapshot(ctx).await;
        out(ctx, &["switch", "-q", "--no-track", "-c", "feature/one-2"]).await;
        // The rebase itself returns an error, as a timeout or Ctrl+C does.
        let mut cancelled = ctx.clone();
        cancelled.cancellation = tokio_util::sync::CancellationToken::new();
        cancelled.cancellation.cancel();
        let refusal = replay(
            &cancelled,
            &ctx.cwd,
            Replay {
                merged: &merged,
                onto: &trunk,
                trunk: "main",
                old_branch: "feature/one",
                branch: "feature/one-2",
            },
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            refusal
                .starts_with("the commits after the merge could not be replayed onto origin/main")
                && refusal.contains(
                    "nothing was switched: feature/one and its checkout are as they were"
                ),
            "{refusal}"
        );
        assert_eq!(snapshot(ctx).await, before);
        fixture.close().await.unwrap();
    }
}
