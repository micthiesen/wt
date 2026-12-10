use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::Args;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{sync::Semaphore, task::JoinSet};
use wt_dev::{DevServerStatus, DevWorktree};
use wt_github::{GithubClient, GithubOptions, PullRequest};
use wt_store::{RemovedWorktree, WorkStatusRecord};
use wt_vcs::WorktreeSnapshot;

use wt_app_core::{context::AppContext, issue_identity};
use wt_ops::{
    commands::diagnostics::OperationLock,
    commands::issue::repo_web_url,
    commands::resolve::run_git,
    worktree_facts::{PushFacts, push_facts},
};

#[derive(Debug, Clone, Args, Default)]
pub struct ListArgs {
    /// Print a machine-readable array of live rows and recently removed ones,
    /// without PR data.
    #[arg(long)]
    pub json: bool,
    /// Include confirmed inventory from every configured host; fail if any host is unavailable.
    #[arg(long, requires = "json")]
    pub all: bool,
    /// Read every checkout's Git status now instead of taking a running
    /// host's recent reads where its scanner vouches for them.
    #[arg(long)]
    pub fresh: bool,
}

pub async fn run(ctx: &AppContext, args: &ListArgs) -> Result<i32> {
    // The main clone is never a row, so its status, as costly as any
    // checkout's, is not read.
    let records = ctx
        .repository
        .inventory(&ctx.cancellation)
        .await?
        .into_iter()
        .filter(|record| !record.is_main)
        .collect::<Vec<_>>();
    let (live_slugs, branches): (BTreeSet<_>, Vec<_>) = records
        .iter()
        .map(|record| {
            (
                record.target.slug().to_owned(),
                record.target.branch.clone(),
            )
        })
        .unzip();
    // Numbers missing from the store are issued before the state is read,
    // so the rows below carry them.
    wt_ops::commands::resolve::worktree_ids(ctx, &records).await?;
    let now = now_ms();
    // The PR column is the only network read of the table. It and the Git
    // statuses are the slow reads, and neither needs the other: they run
    // side by side once the worktrees are listed.
    // With GitHub switched off nothing is read from it.
    let github_off = std::env::var("WT_GITHUB").as_deref() == Ok("off");
    let wants_prs = !branches.is_empty() && !github_off;
    let ((snapshots, sources), stored, prs) = tokio::join!(
        wt_ops::worktree_facts::display_statuses(ctx, records, args.fresh),
        ctx.database.call(move |store| {
            Ok((
                store.read_wt_state()?,
                store.recently_removed_worktrees(&live_slugs, now)?,
            ))
        }),
        async {
            if wants_prs {
                Some(pull_requests(ctx, &branches).await)
            } else {
                None
            }
        },
    );
    let live = snapshots
        .iter()
        .filter(|snapshot| !snapshot.worktree.is_main)
        .collect::<Vec<_>>();
    let (state, removed) = stored?;
    let locks = collect_operation_locks(ctx, &live).await?;
    let mut removals = BTreeMap::new();
    for snapshot in &live {
        let target = &snapshot.worktree.target;
        if let Some(shown) = wt_ops::commands::_destroy::removal_display(ctx, &state, target).await
        {
            removals.insert(target.slug().to_owned(), shown);
        }
    }
    // A removal that failed after Git let go of its checkout keeps its
    // record; it is listed from that, or it would vanish unfinished.
    let left = {
        let records = live
            .iter()
            .map(|snapshot| snapshot.worktree.clone())
            .collect::<Vec<_>>();
        let mut left = Vec::new();
        for removal in wt_ops::commands::_destroy::left_removals(&state, &records) {
            let shown = wt_ops::commands::_destroy::removal_display(ctx, &state, &removal.target())
                .await
                .unwrap_or("failed");
            left.push((removal, shown));
        }
        left
    };
    if args.json {
        let (remote_url, pushes, dev) = tokio::join!(
            run_git(
                ctx,
                &ctx.config.paths.main_clone,
                ["remote", "get-url", "origin"],
            ),
            collect_push_facts(ctx, &live, &state),
            collect_dev_status(ctx, &live),
        );
        let remote_url = remote_url
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
        let pushes = pushes?;
        let dev = dev?;
        let records = live
            .iter()
            .map(|snapshot| snapshot.worktree.clone())
            .collect::<Vec<_>>();
        let mut state = state;
        wt_ops::other_branches::refresh(
            ctx,
            &records,
            &mut state,
            None,
            wt_ops::other_branches::Ask::Nothing,
        )
        .await;
        // A squash merge is proven only by its pull request: see `landing`.
        let landings =
            super::landing::read(ctx, &records, &state, super::landing::Want::Phases).await;
        let separate_production = ctx.config.branch.separate_production();
        let mut rows =
            live.iter()
                .map(|snapshot| {
                    let slug = snapshot.worktree.target.slug();
                    live_json(
                        ctx,
                        &state,
                        snapshot,
                        LiveFacts {
                            remote_url: remote_url.as_deref(),
                            push: pushes.get(slug).copied().unwrap_or_default(),
                            facts: sources.get(&snapshot.worktree.target.path).copied(),
                            removal: removals.get(slug).copied(),
                            lock: locks.get(slug).and_then(|lock| lock.as_ref()),
                            dev: dev.get(slug).and_then(|row| row.status.as_ref()),
                            dev_error: dev.get(slug).and_then(|row| row.error.as_deref()),
                            landing: landings.get(slug).copied().unwrap_or(
                                super::landing::RowLanding::known(wt_core::Landing::NONE),
                            ),
                        },
                    )
                })
                .chain(
                    left.iter()
                        .map(|(removal, shown)| left_json(removal, shown)),
                )
                .chain(
                    removed
                        .iter()
                        .map(|entry| removed_json(entry, separate_production)),
                )
                .collect::<Vec<_>>();
        // Live rows come first, in `live` order. A failed read says so on
        // each row: a missing pr must not read as "no pull request".
        let (pr_map, pr_error) = match &prs {
            Some((Ok(prs), _)) => (Some(prs), None),
            Some((Err(error), _)) => (None, Some(error.to_string())),
            None => (
                None,
                github_off.then(|| "GitHub reads are off (WT_GITHUB=off)".to_owned()),
            ),
        };
        for (row, snapshot) in rows.iter_mut().zip(&live) {
            let target = &snapshot.worktree.target;
            let pr = pr_map.and_then(|prs| {
                wt_github::pick_pr_for_worktree(Some(&target.branch), Path::new(&target.path), prs)
            });
            for (key, value) in pr_fields(pr, pr_error.as_deref()) {
                row[key] = value;
            }
        }
        if args.all {
            for row in &mut rows {
                row["host"] = json!("local");
            }
            // No cached snapshots: an unavailable host is not proof that an
            // issue has no active follow-up there. Never publish a partial list.
            for remote in &ctx.config.remotes {
                // Inventory is read-only: use the already provisioned runtime.
                // run_worker validates its role/protocol and fails closed when
                // it is missing; listing must never install or rewrite a host.
                let client = wt_remote::RemoteClient::new(ctx.processes.clone(), remote.clone())
                    .with_expected_build_id(wt_app_core::build_info::build_id().into());
                let mut worker_args = vec!["ls".to_owned(), "--json".to_owned()];
                if args.fresh {
                    worker_args.push("--fresh".to_owned());
                }
                let output = client.run_worker(&worker_args, &ctx.cancellation).await?;
                if output.exit_code != Some(0) {
                    anyhow::bail!(
                        "inventory unavailable on {}: {}",
                        remote.label,
                        output.stderr
                    );
                }
                let mut remote_rows: Vec<Value> = serde_json::from_str(&output.stdout)
                    .with_context(|| format!("invalid inventory from {}", remote.label))?;
                for row in &mut remote_rows {
                    if !row.is_object() {
                        anyhow::bail!("invalid inventory row from {}", remote.label);
                    }
                    row["host"] = json!(remote.key());
                    // That host numbers its worktrees from its own store; a
                    // number here names this controller's worktrees only.
                    row["id"] = Value::Null;
                }
                rows.extend(remote_rows);
            }
        }
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(0);
    }
    if live.is_empty() && left.is_empty() {
        if removed.is_empty() {
            println!("No worktrees.");
        } else {
            println!("No active worktrees ({} recently removed).", removed.len());
        }
        return Ok(0);
    }
    // Without PR data each row reads "—" and one line under the table
    // says why, as `wt fleet` does.
    let (prs, prs_held, pr_note) = match prs {
        Some((Ok(prs), held)) => (Some(prs), held, None),
        Some((Err(error), _)) => (None, None, Some(error.to_string())),
        None => (
            None,
            None,
            github_off.then(|| "GitHub is switched off (WT_GITHUB=off)".to_owned()),
        ),
    };
    let mut table = vec![
        ["ID", "SLUG", "BRANCH", "PR", "STATUS", "PATH"]
            .map(str::to_owned)
            .to_vec(),
    ];
    for snapshot in live {
        let row = &snapshot.worktree;
        let status = if let Some(removal) = removals.get(row.target.slug()) {
            if *removal == "removing" {
                "removing".to_owned()
            } else {
                "removal failed".to_owned()
            }
        } else {
            status_label(
                snapshot,
                locks.get(row.target.slug()).and_then(|lock| lock.as_ref()),
            )
        };
        let pr = prs
            .as_ref()
            .map(|prs| {
                pr_cell(wt_github::pick_pr_for_worktree(
                    Some(&row.target.branch),
                    Path::new(&row.target.path),
                    prs,
                ))
            })
            .unwrap_or_else(|| "—".into());
        table.push(vec![
            wt_store::stored_worktree_id(&state, row.target.slug())
                .map(|id| id.to_string())
                .unwrap_or_default(),
            row.target.slug().to_owned(),
            row.target.branch.clone(),
            pr,
            status,
            row.target.path.clone(),
        ]);
    }
    for (removal, shown) in &left {
        let status = if *shown == "removing" {
            "removing"
        } else {
            "removal failed"
        };
        table.push(vec![
            String::new(),
            removal.key.clone(),
            removal.branch.clone(),
            "—".to_owned(),
            status.to_owned(),
            removal.path.clone(),
        ]);
    }
    for line in super::table::lines(&table) {
        println!("{line}");
    }
    if let Some(note) = pr_note {
        println!("PR data unavailable: {note}");
    }
    let merged = removed
        .iter()
        .filter(|entry| is_merged(entry))
        .map(|entry| entry.slug.as_str())
        .collect::<Vec<_>>();
    if !merged.is_empty() {
        println!("\nrecently merged: {}", merged.join(", "));
    }
    if let Some(held) = prs_held {
        eprintln!("{held}");
    }
    Ok(0)
}

/// PRs for the table's display-only PR column: the events daemon's snapshot
/// while it covers every branch and is fresh or held back by GitHub's
/// budget, else one batched GitHub read. The second value is what to say of
/// a snapshot older than the board would use.
async fn pull_requests(
    ctx: &AppContext,
    branches: &[String],
) -> (
    Result<BTreeMap<String, PullRequest>, wt_github::GithubError>,
    Option<String>,
) {
    if let Some(shown) = wt_sources::github_events_source::load_for_display(ctx, branches).await {
        let held = shown.note();
        return (Ok(shown.read.data.prs), held);
    }
    // What some wt process read within the bound the snapshot itself is
    // fresh for is as good an answer, and costs GitHub nothing.
    if let Some((data, _)) = wt_sources::wait_facts::recent_read(ctx, branches).await {
        return (Ok(data.prs), None);
    }
    let github = GithubClient::new(
        ctx.processes.clone(),
        ctx.config.paths.main_clone.clone(),
        GithubOptions::from_config(&ctx.config, true),
    );
    let started_ms = u64::try_from(now_ms()).unwrap_or(0);
    let fetched = github.fetch_worktrees(branches, &ctx.cancellation).await;
    if let Ok(data) = &fetched {
        wt_sources::wait_facts::record_read(ctx, data, started_ms).await;
    }
    (fetched.map(|data| data.prs), None)
}

async fn collect_push_facts(
    ctx: &AppContext,
    rows: &[&WorktreeSnapshot],
    state: &Value,
) -> Result<BTreeMap<String, PushFacts>> {
    let semaphore = Arc::new(Semaphore::new(8));
    let mut tasks = JoinSet::new();
    for row in rows {
        let target = row.worktree.target.clone();
        let slug = target.slug().to_owned();
        let base = state
            .get("slugs")
            .and_then(|slugs| slugs.get(&slug))
            .and_then(|entry| entry.get("baseBranch"))
            .and_then(Value::as_str)
            .unwrap_or(&ctx.config.branch.base)
            .to_owned();
        let context = ctx.clone();
        let semaphore = semaphore.clone();
        tasks.spawn(async move {
            let _permit = semaphore
                .acquire_owned()
                .await
                .context("acquire bounded Git fact slot")?;
            let facts = push_facts(&context, Path::new(&target.path), &target.branch, &base).await;
            Ok::<_, anyhow::Error>((slug, facts))
        });
    }
    let mut result = BTreeMap::new();
    while let Some(row) = tasks.join_next().await {
        let (slug, facts) = row.context("worktree fact task panicked")??;
        result.insert(slug, facts);
    }
    Ok(result)
}

async fn collect_operation_locks(
    ctx: &AppContext,
    rows: &[&WorktreeSnapshot],
) -> Result<BTreeMap<String, Option<OperationLock>>> {
    let semaphore = Arc::new(Semaphore::new(8));
    let mut tasks = JoinSet::new();
    for row in rows {
        let slug = row.worktree.target.slug().to_owned();
        let context = ctx.clone();
        let semaphore = semaphore.clone();
        tasks.spawn(async move {
            let _permit = semaphore
                .acquire_owned()
                .await
                .context("acquire bounded operation-lock slot")?;
            let lock = wt_ops::commands::diagnostics::operation_lock(&context, &slug).await?;
            Ok::<_, anyhow::Error>((slug, lock))
        });
    }
    let mut result = BTreeMap::new();
    while let Some(row) = tasks.join_next().await {
        let (slug, lock) = row.context("operation-lock task panicked")??;
        result.insert(slug, lock);
    }
    Ok(result)
}

async fn collect_dev_status(
    ctx: &AppContext,
    rows: &[&WorktreeSnapshot],
) -> Result<BTreeMap<String, wt_dev::DevStatusRow>> {
    if rows.is_empty() || ctx.config.dev_server.is_none() {
        return Ok(BTreeMap::new());
    }
    let service = wt_app_core::dev::service(ctx).context("build dev-server status service")?;
    let worktrees = rows
        .iter()
        .map(|row| DevWorktree::from(&row.worktree))
        .collect::<Vec<_>>();
    let snapshot = service
        .status_all(&worktrees, &ctx.cancellation)
        .await
        .context("read batched dev-server status")?;
    Ok(snapshot
        .worktrees
        .into_iter()
        .map(|row| (row.slug.clone(), row))
        .collect())
}

fn status_label(snapshot: &WorktreeSnapshot, lock: Option<&OperationLock>) -> String {
    if let Some(lock) = lock {
        return lock_label(lock);
    }
    match snapshot.status.as_ref() {
        Some(status) if status.dirty => "dirty".into(),
        Some(_) => "clean".into(),
        None => "missing".into(),
    }
}

fn lock_label(lock: &OperationLock) -> String {
    match (lock.op.as_deref(), lock.phase.as_deref()) {
        (Some(op), Some(phase)) if phase != op => format!("{op}: {phase}"),
        (_, Some(phase)) => phase.to_owned(),
        (Some(op), None) => op.to_owned(),
        (None, None) => "busy".into(),
    }
}

fn lock_age(lock: &OperationLock) -> Option<String> {
    let started = lock
        .phase_started
        .as_deref()
        .or(lock.started_at.as_deref())?;
    let timestamp = OffsetDateTime::parse(started, &Rfc3339).ok()?;
    let seconds = (OffsetDateTime::now_utc() - timestamp)
        .whole_seconds()
        .max(0);
    Some(if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}d", seconds / 86_400)
    })
}

/// A live row's pull request in `--json`: `pr_error` set means the read
/// failed, so a null `pr` is unknown rather than "no pull request".
fn pr_fields(pr: Option<&PullRequest>, error: Option<&str>) -> [(&'static str, Value); 4] {
    [
        ("pr", json!(pr.map(|pr| pr.number))),
        ("pr_url", json!(pr.map(|pr| pr.url.as_str()))),
        (
            "pr_state",
            json!(pr.map(|pr| if pr.is_draft && pr.state == "OPEN" {
                "DRAFT"
            } else {
                pr.state.as_str()
            })),
        ),
        ("pr_error", json!(error)),
    ]
}

fn pr_cell(pr: Option<&PullRequest>) -> String {
    let Some(pr) = pr else {
        return "—".into();
    };
    let state = if pr.state == "MERGED" {
        " (merged)"
    } else if pr.state == "CLOSED" {
        " (closed)"
    } else if pr.is_draft {
        " (draft)"
    } else {
        ""
    };
    format!("#{}{state}", pr.number)
}

struct LiveFacts<'a> {
    remote_url: Option<&'a str>,
    push: PushFacts,
    lock: Option<&'a OperationLock>,
    dev: Option<&'a DevServerStatus>,
    dev_error: Option<&'a str>,
    /// What this command could establish of the row's landing, for what it
    /// owes.
    landing: super::landing::RowLanding,
    facts: Option<wt_ops::worktree_facts::FactSource>,
    /// The row's removal as `removal_display` reads it.
    removal: Option<&'static str>,
}

fn live_json(
    ctx: &AppContext,
    state: &Value,
    snapshot: &WorktreeSnapshot,
    facts: LiveFacts<'_>,
) -> Value {
    let LiveFacts {
        remote_url,
        push,
        facts,
        lock,
        dev,
        dev_error,
        landing,
        removal,
    } = facts;
    let target = &snapshot.worktree.target;
    let clock = super::watch::clock();
    let owed = super::owed::derive(state, target.slug(), landing, clock.now_ms);
    let entry = state
        .get("slugs")
        .and_then(|slugs| slugs.get(target.slug()));
    let work = entry
        .and_then(|entry| entry.get("work"))
        .and_then(|value| serde_json::from_value::<WorkStatusRecord>(value.clone()).ok());
    let issue_override = entry
        .and_then(|entry| entry.get("issueId"))
        .and_then(Value::as_str);
    let issue_id = issue_identity::resolve(target.slug(), issue_override);
    let removing = removal == Some("removing");
    let status = match (lock, snapshot.status.as_ref()) {
        _ if removing => ("busy", "removing".into()),
        (Some(lock), _) => ("busy", lock_label(lock)),
        (None, Some(status)) if status.dirty => ("dirty", "dirty".into()),
        (None, Some(_)) => ("clean", "clean".into()),
        (None, None) => ("missing", "missing".into()),
    };
    // No configured service is a known stopped state. A configured service
    // whose observation failed stays null, with dev_error explaining why.
    let unconfigured_dev = DevServerStatus::default();
    let dev = dev.or_else(|| ctx.config.dev_server.is_none().then_some(&unconfigured_dev));
    let base = entry
        .and_then(|entry| entry.get("baseBranch"))
        .and_then(Value::as_str)
        .unwrap_or(&ctx.config.branch.base);
    json!({
        "slug": target.slug(),
        "id":wt_store::stored_worktree_id(state, target.slug()),
        "branch": target.branch,
        "path": target.path,
        "kind": "live",
        "other_prs": wt_core::other_prs_json(entry.unwrap_or(&Value::Null)),
        "section": if ctx.config.instance.role == wt_config::InstanceRole::Worker { None } else { entry.and_then(|entry| entry.get("section")).and_then(Value::as_str) },
        "base": base,
        "exists": true,
        "status": status.0,
        "status_label": status.1,
        "status_age": lock.and_then(lock_age),
        "status_op": if removing { Some("remove") } else { lock.and_then(|lock| lock.op.as_deref()) },
        "removal": removal,
        "dev": dev,
        "dev_error": dev_error,
        "dirty": snapshot.status.as_ref().is_some_and(|status| status.dirty),
        "babysat": wt_store::stored_babysat(state, target.slug(), &target.branch).is_some(),
        "facts": facts,
        "unpushed": push.unpushed,
        "pushed": push.pushed,
        "ahead_of_base": push.ahead_of_base,
        "issue_id": issue_id,
        "issue_url": issue_id.as_deref().and_then(|id| issue_url(ctx, id, remote_url)),
        "gh_issue": entry.and_then(|entry| entry.get("githubIssue")),
        "gh_issue_url": entry
            .and_then(|entry| entry.get("githubIssue"))
            .and_then(Value::as_u64)
            .and_then(|issue| remote_url.and_then(repo_web_url).map(|repo| format!("{repo}/issues/{issue}"))),
        "work_state": work.as_ref().map(|work| work.state.as_str()),
        "work_note": work.as_ref().and_then(|work| work.note.as_deref()),
        "work_risk": work.as_ref().and_then(|work| work.risk.as_deref()),
        "work_blocked_on": work.as_ref().and_then(|work| work.blocked_on.as_deref()),
        "work_verify_after_merge": work.as_ref().and_then(|work| work.verify_after_merge.as_deref()),
        "work_verify_in": work.as_ref().and_then(|work| work.verify_after_merge.as_ref().map(|_| wt_core::VerifyStage::of_stored(work.verify_in.as_deref()).as_str())),
        "work_at": work.as_ref().map(|work| work.at.as_str()),
        "owes": super::owed::owes_json(&owed.items, clock),
        "owed_phase": super::owed::phase_json(owed.phase),
        "landing": owed.landing.word(),
        "inventory_error": snapshot.error,
    })
}

fn issue_url(ctx: &AppContext, id: &str, remote_url: Option<&str>) -> Option<String> {
    if id.to_ascii_uppercase().starts_with("GH-") {
        let repo = repo_web_url(remote_url?)?;
        return Some(format!("{repo}/issues/{}", id.split_once('-')?.1));
    }
    Some(
        ctx.config
            .issue_tracker
            .as_ref()?
            .url_template
            .as_ref()?
            .replace("{id}", &id.to_ascii_uppercase()),
    )
}

/// A row kept only by its removal record: its checkout is out of Git.
/// `wt rm <slug>` finishes it.
fn left_json(removal: &wt_ops::commands::_destroy::LeftRemoval, shown: &str) -> Value {
    json!({
        "slug": removal.key,
        "branch": removal.branch,
        "path": removal.path,
        "kind": "removal",
        "exists": Path::new(&removal.path).exists(),
        "removal": shown,
        "removal_error": removal.error,
        "status_label": if shown == "removing" { "removing" } else { "removal failed" },
    })
}

fn removed_json(entry: &RemovedWorktree, separate_production: bool) -> Value {
    let clock = super::watch::clock();
    let owed = super::owed::derive_removed(entry, separate_production, clock.now_ms);
    let work = entry.work.as_ref();
    let verify = work.and_then(|work| work.verify_after_merge.as_deref());
    let verification_owed = wt_store::verification_owed_at_removal(entry);
    json!({
        "slug": entry.slug,
        "branch": entry.branch,
        "kind": if is_merged(entry) { "merged" } else { "removed" },
        "pr": entry.extra.get("prNumber").or_else(|| entry.extra.get("pr")),
        "pr_url": entry.extra.get("prUrl").or_else(|| entry.extra.get("pr_url")),
        "title": entry.extra.get("title"),
        "archived_at": entry.removed_at,
        "work_state": work.map(|work| work.state.as_str()),
        "verify_after_merge": verify,
        "verify_in": work.and_then(|work| work.verify_after_merge.as_ref().map(|_| wt_core::VerifyStage::of_stored(work.verify_in.as_deref()).as_str())),
        "verification_owed": verification_owed,
        "owes": super::owed::owes_json(&owed.items, clock),
        "owed_phase": super::owed::phase_json(owed.phase),
        "landing": owed.landing.word(),
    })
}

fn is_merged(entry: &RemovedWorktree) -> bool {
    wt_store::is_merged_removal(entry)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::{is_merged, left_json, pr_fields, removed_json};

    /// A live row names its open pull request; a failed read says so rather
    /// than leaving a null that reads as "no pull request".
    #[test]
    fn a_live_rows_pull_request_or_why_it_is_unknown() {
        let pr = |draft: bool| -> wt_github::PullRequest {
            serde_json::from_value(serde_json::json!({
                "number": 4111, "url": "https://example.invalid/pull/4111",
                "headRefName": "feature/one", "baseRefName": "main", "mergeCommitOid": null,
                "title": "Feature", "isDraft": draft, "state": "OPEN",
                "checks": "pass", "failedChecks": [], "review": "none",
                "reviewRequests": 0, "requestedReviewers": [], "suggestedReviewers": [],
                "comments": [], "unresolvedThreads": 0, "unresolvedThreadsTotal": 0
            }))
            .unwrap()
        };
        let row = |pr: Option<&wt_github::PullRequest>, error: Option<&str>| {
            serde_json::Value::Object(
                pr_fields(pr, error)
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), value))
                    .collect(),
            )
        };
        assert_eq!(
            row(Some(&pr(false)), None),
            serde_json::json!({"pr": 4111, "pr_url": "https://example.invalid/pull/4111", "pr_state": "OPEN", "pr_error": null})
        );
        assert_eq!(row(Some(&pr(true)), None)["pr_state"], "DRAFT");
        assert_eq!(
            row(None, Some("timeout")),
            serde_json::json!({"pr": null, "pr_url": null, "pr_state": null, "pr_error": "timeout"})
        );
    }

    /// A removal that failed after Git let go of its checkout is a row of
    /// its own kind, from its record, so it never vanishes unfinished.
    #[test]
    fn a_left_removal_is_listed_from_its_record() {
        let left = wt_ops::commands::_destroy::LeftRemoval {
            key: "plain-b".into(),
            job_id: "1-a".into(),
            path: "/nowhere/plain-b".into(),
            branch: "fx/plain-b".into(),
            error: Some("Permission denied".into()),
        };
        let row = left_json(&left, "failed");
        assert_eq!(row["kind"], "removal");
        assert_eq!(row["slug"], "plain-b");
        assert_eq!(row["removal"], "failed");
        assert_eq!(row["status_label"], "removal failed");
        assert_eq!(row["removal_error"], "Permission denied");
        assert_eq!(row["exists"], false);
    }

    /// A host's cached Git facts are display data: only the two listings
    /// may take them. Every other command, and everything that decides
    /// (removal, cleanup, landings, `wt next`), reads statuses directly.
    #[test]
    fn only_the_listings_take_a_hosts_cached_git_facts() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut users = Vec::new();
        let mut pending = vec![crates.clone()];
        while let Some(path) = pending.pop() {
            for entry in std::fs::read_dir(&path).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|name| name != "target") {
                        pending.push(path);
                    }
                } else if path.extension().is_some_and(|ext| ext == "rs")
                    && std::fs::read_to_string(&path)
                        .unwrap()
                        .contains(concat!("display_", "statuses("))
                {
                    users.push(path.strip_prefix(&crates).unwrap().display().to_string());
                }
            }
        }
        users.sort();
        assert_eq!(
            users,
            [
                "wt-cli/src/commands/fleet.rs",
                "wt-cli/src/commands/list.rs",
                "wt-ops/src/worktree_facts.rs",
            ]
        );
        // And the reader of the files is reached through that one function.
        let worktree_facts = include_str!("../../../wt-ops/src/worktree_facts.rs");
        assert_eq!(worktree_facts.matches("host_facts::read(").count(), 1);
    }
    use serde_json::json;
    use wt_store::RemovedWorktree;

    #[test]
    fn removed_history_keeps_kind_and_verification_contract() {
        let row = RemovedWorktree {
            slug: "feature".into(),
            branch: "michael/feature".into(),
            removed_at: "2026-10-09T00:00:00Z".into(),
            work: Some(wt_store::WorkStatusRecord {
                state: "ready".into(),
                at: "2026-10-01T00:00:00Z".into(),
                verify_after_merge: Some("check staging".into()),
                verify_in: None,
                ..serde_json::from_value(json!({"state":"ready","at":"2026-10-01T00:00:00Z"}))
                    .unwrap()
            }),
            automations_paused: None,
            extra: serde_json::Map::from_iter([("prState".into(), json!("MERGED"))]),
        };
        assert!(is_merged(&row));
        let json = removed_json(&row, false);
        assert_eq!(json["kind"], "merged");
        assert_eq!(json["verify_after_merge"], "check staging");
        assert_eq!(json["verify_in"], "staging");
        assert_eq!(json["verification_owed"], true);
        // The row landed before it was removed: its check is due.
        assert_eq!(json["owed_phase"], "due");
        assert_eq!(
            json["owes"],
            json!([{
                "id": null, "kind": "check", "state": "due", "stage": "staging",
                "when": "overdue in staging", "what": "check staging",
                "before_release": false, "overdue": true, "due_at": null,
            }])
        );
    }
}
