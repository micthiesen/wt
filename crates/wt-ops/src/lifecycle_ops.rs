//! Shared lifecycle planning for CLI, TUI and automation callers. A plan is
//! presentation data, not permission to skip the service's locked rechecks.
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use futures_util::{
    StreamExt,
    stream::{self, FuturesUnordered},
};
use wt_github::{GithubClient, GithubData, GithubOptions};
use wt_lifecycle::{LifecycleService, ServiceConfig};
use wt_runtime::Confirmed;
use wt_vcs::WorktreeRecord;

use crate::commands::resolve::run_git;
use wt_app_core::context::AppContext;

pub fn service(ctx: &AppContext) -> Result<LifecycleService> {
    let context = ctx.clone();
    let checking = ctx.clone();
    let service = LifecycleService::new(
        ServiceConfig::from_config(&ctx.config),
        (*ctx.repository).clone(),
        ctx.processes.clone(),
    )
    .with_idle_agent_check(move |target, _cancellation| {
        let context = checking.clone();
        async move { crate::host_cleanup::hold_idle_agents(&context, target.slug()).await }
    })
    .with_before_remove(move |target, cancellation| {
        let context = context.clone();
        async move {
            match crate::host_cleanup::before_remove(
                &context,
                target.slug(),
                Path::new(&target.path),
                &cancellation,
            )
            .await
            {
                Ok(cleanup) => {
                    for session in cleanup.stopped_sessions {
                        tracing::info!(%session, "stopped worktree session before removal");
                    }
                    for pid in cleanup.reaped_listeners {
                        tracing::info!(pid, "reaped worktree listener before removal");
                    }
                    cleanup.warnings
                }
                Err(_) if cancellation.is_cancelled() => Vec::new(),
                Err(error) => vec![format!("host cleanup failed: {error:#}")],
            }
        }
    });
    let service = with_detached_maintenance(ctx, service);
    Ok(if ctx.config.dev_server.is_some() {
        service.with_dev_server(wt_app_core::dev::service(ctx)?)
    } else {
        service
    })
}

/// Name of the hidden command that runs the ref maintenance a creation owes.
pub const MAINTENANCE_WORKER_COMMAND: &str = "_maintain-origin";

/// The wt executable this process is, once it has said so.
static WORKER_EXECUTABLE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Called once by the wt binary at startup: this process's own executable
/// accepts [`MAINTENANCE_WORKER_COMMAND`], so maintenance may be handed to a
/// copy of it. A process that never calls this runs maintenance inline.
pub fn register_worker_executable() {
    if let Ok(executable) = std::env::current_exe() {
        let _ = WORKER_EXECUTABLE.set(executable);
    }
}

/// Let creations return at their checkout: the maintenance they owe (local
/// base branches, the main clone's checkout and dependencies) runs in a
/// process of its own, which neither the creation's caller going away nor
/// this process exiting interrupts. That matters because the maintenance
/// can fast-forward the main clone and install its dependencies, and
/// neither may be cut short. Workers queue on the repository's fetch lock,
/// and one with nothing left to do ends after a few ref reads.
pub fn with_detached_maintenance(ctx: &AppContext, service: LifecycleService) -> LifecycleService {
    // Only a wt binary has the worker command, and only it says so
    // ([`register_worker_executable`]). Anything else linking this crate (a
    // test harness, an embedding tool) keeps the maintenance inline.
    let Some(executable) = WORKER_EXECUTABLE.get().cloned() else {
        return service;
    };
    let (main_clone, home, selectors) = (
        ctx.config.paths.main_clone.clone(),
        ctx.home.clone(),
        ctx.config.selectors(),
    );
    service.with_deferred_maintenance(move || {
        // On failure the next origin fetch by the board or the events
        // daemon runs the same maintenance.
        if let Err(error) = spawn_worker(
            &executable,
            MAINTENANCE_WORKER_COMMAND,
            &main_clone,
            &home,
            &selectors,
        ) {
            tracing::warn!(target: "wt::origin", %error, "could not start ref maintenance after creation")
        }
    })
}

/// Start a hidden worker command in a process group of its own, so it
/// outlives this process and the terminal it runs in.
fn spawn_worker(
    executable: &Path,
    worker: &str,
    main_clone: &Path,
    home: &Path,
    selectors: &[(&'static str, String); 2],
) -> std::io::Result<()> {
    let mut command = std::process::Command::new(executable);
    command
        .arg(worker)
        .current_dir(main_clone)
        .env("HOME", home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command.envs(selectors.iter().map(|(name, value)| (name, value)));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    // Reaped here when it ends; it outlives this process otherwise.
    drop(std::thread::spawn(move || child.wait()));
    Ok(())
}

/// Name of the hidden command that deletes removed checkouts no removal is
/// going to delete.
pub const QUARANTINE_WORKER_COMMAND: &str = "_delete-removed-checkouts";

/// Hand the abandoned removed checkouts to a process of its own. Deleting
/// one can take minutes, and done here it would hold this process's budget
/// for bulk commands (shared with fetches and creations) all that time and
/// stop when this process exits. `None` when this process is not a wt
/// binary and has no such command to start.
pub fn start_quarantine_worker(ctx: &AppContext) -> Option<std::io::Result<()>> {
    let executable = WORKER_EXECUTABLE.get()?;
    Some(spawn_worker(
        executable,
        QUARANTINE_WORKER_COMMAND,
        &ctx.config.paths.main_clone,
        &ctx.home,
        &ctx.config.selectors(),
    ))
}

/// Delete the removed checkouts no worker is going to delete, and return
/// the ones this call deleted. The lifecycle service takes each one's own
/// lock first, which a live removal worker holds, and deletes within the
/// machine's bound on such deletions.
pub async fn delete_abandoned_quarantines(ctx: &AppContext) -> Vec<PathBuf> {
    let service = LifecycleService::new(
        ServiceConfig::from_config(&ctx.config),
        (*ctx.repository).clone(),
        ctx.processes.clone(),
    );
    let sweep = service.sweep_quarantines(&ctx.cancellation).await;
    for warning in &sweep.warnings {
        tracing::warn!(target: "wt::maintenance", %warning, "a removed checkout could not be deleted");
    }
    if !sweep.deleted.is_empty() {
        tracing::info!(
            target: "wt::maintenance",
            removed_checkouts = ?sweep.deleted,
            "deleted removed checkouts no removal was going to delete"
        );
    }
    sweep.deleted
}

/// Body of [`QUARANTINE_WORKER_COMMAND`]. It has no caller to answer.
pub async fn run_quarantine_worker(ctx: &AppContext) -> Result<i32> {
    delete_abandoned_quarantines(ctx).await;
    Ok(0)
}

/// Body of [`MAINTENANCE_WORKER_COMMAND`]. It has no caller to answer:
/// what it finds is logged like any other origin maintenance.
pub async fn run_maintenance_worker(ctx: &AppContext) -> Result<i32> {
    let started = std::time::Instant::now();
    let service = LifecycleService::new(
        ServiceConfig::from_config(&ctx.config),
        (*ctx.repository).clone(),
        ctx.processes.clone(),
    );
    match service.maintain_origin(&ctx.cancellation).await {
        Ok(report) => {
            for warning in &report.warnings {
                tracing::warn!(target: "wt::origin", %warning, "Git ref maintenance after creation");
            }
            tracing::info!(
                target: "wt::origin",
                elapsed_ms = started.elapsed().as_millis() as u64,
                warnings = report.warnings.len(),
                "ref maintenance after creation finished"
            );
            Ok(0)
        }
        Err(error) => {
            tracing::warn!(target: "wt::origin", %error, "Git ref maintenance after creation failed");
            Ok(1)
        }
    }
}

pub async fn resolve_key(ctx: &AppContext, key: &str) -> Result<WorktreeRecord> {
    ctx.repository
        .inventory(&ctx.cancellation)
        .await?
        .into_iter()
        .find(|row| !row.is_main && wt_core::worktree_target_key(&row.target) == key)
        .context("worktree disappeared before the operation could run")
}

/// The lifecycle evidence automations evaluate for one worktree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LifecycleFacts {
    pub local_merged: Option<bool>,
    pub clean_candidate: bool,
    /// The landing reached `[branch] production`. False is unknown.
    pub in_production: bool,
    /// Deploy proof for the stages an owed check or a watch asks about.
    /// Every other stage with a probe reads not deployed; `None` is only a
    /// stage without one.
    pub deploys: wt_core::StageDeploys,
}

pub struct RemovalPlan {
    pub row: WorktreeRecord,
    pub landed: bool,
    /// Its work ended with nothing to land (`wt_core::ended_with_nothing_to_land`):
    /// asserted verified or dropped with no commits beyond its recorded base
    /// and no open pull request. Cleanup removes it as a landed row, but
    /// without a landed removal's waivers: `hazards` still counts every
    /// unpushed commit.
    pub ended: bool,
    pub hazards: Vec<String>,
    /// What removal will do with the branch instead of deleting it, without
    /// force (`kept branch main: ...`). Shown with the hazards; a removal
    /// reads it again when it gets there.
    pub branch_note: Option<String>,
    pub revision: wt_lifecycle::RemovalRevision,
    pub removed_snapshot: wt_store::RemovedWorktree,
}

pub struct RemovalPlans {
    pub rows: Vec<RemovalPlan>,
    pub warning: Option<String>,
}

/// Per-row landing evidence for automation facts. Each row's failure stays
/// with that row; no row here carries a removal witness.
#[derive(Default)]
pub struct AutomationLifecycleEvidence {
    pub rows: BTreeMap<String, LifecycleFacts>,
    pub row_errors: BTreeMap<String, String>,
}

/// What pending watches need known about one worktree's landing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WatchWants {
    pub staging: bool,
    pub production: bool,
}

impl WatchWants {
    fn stage(self, stage: wt_core::VerifyStage) -> bool {
        match stage {
            wt_core::VerifyStage::Staging => self.staging,
            wt_core::VerifyStage::Production => self.production,
        }
    }
}

/// The worktrees pending watches depend on, by slug: every watch's owner,
/// and each worktree a condition names, with the stages asked about.
pub fn watch_wants(state: &serde_json::Value) -> BTreeMap<String, WatchWants> {
    wants_of(&wt_store::stored_watches(state))
}

/// [`watch_wants`] for watches the caller holds, stored or not.
pub fn wants_of(watches: &[wt_core::watch::Watch]) -> BTreeMap<String, WatchWants> {
    use wt_core::watch::{Condition, RowState};
    let mut wants: BTreeMap<String, WatchWants> = BTreeMap::new();
    for watch in watches {
        wants.entry(watch.slug.clone()).or_default();
        if watch.is_met() {
            continue;
        }
        for cond in watch.when.iter().filter(|cond| !cond.latched) {
            let (slug, state) = match &cond.cond {
                Condition::Own(state) => (&watch.slug, *state),
                Condition::Worktree { slug, state } => (slug, *state),
                _ => continue,
            };
            let entry = wants.entry(slug.clone()).or_default();
            match state {
                RowState::Staging => entry.staging = true,
                RowState::Production => entry.production = true,
                _ => {}
            }
        }
    }
    wants
}

pub async fn plan(ctx: &AppContext, rows: Vec<WorktreeRecord>) -> Result<RemovalPlans> {
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let (github, warning) = fresh_github(ctx, &rows).await?;
    crate::other_branches::observe(
        ctx,
        &rows,
        &state,
        Some(&github),
        crate::other_branches::Ask::Github,
    )
    .await;
    plan_with_evidence(ctx, rows, &state, &github, warning).await
}

/// This process's own GitHub read for the rows' branches. A failed read is
/// no evidence, with a warning saying so; only cancellation is an error.
async fn fresh_github(
    ctx: &AppContext,
    rows: &[WorktreeRecord],
) -> Result<(GithubData, Option<String>)> {
    if std::env::var("WT_GITHUB").as_deref() == Ok("off") {
        return Ok((GithubData::default(), None));
    }
    let branches = rows
        .iter()
        .map(|row| row.target.branch.clone())
        .collect::<Vec<_>>();
    let client = GithubClient::new(
        ctx.processes.clone(),
        ctx.config.paths.main_clone.clone(),
        GithubOptions::from_config(&ctx.config, false),
    );
    match client.fetch_worktrees(&branches, &ctx.cancellation).await {
        Ok(data) => Ok((data, None)),
        Err(error) if !ctx.cancellation.is_cancelled() => Ok((
            GithubData::default(),
            Some(format!("GitHub merge evidence unavailable: {error}")),
        )),
        Err(error) => Err(error.into()),
    }
}

/// Read local hazards with the host's confirmed GitHub evidence. A merged PR
/// must still match the current HEAD; Git ancestry keeps its published-base
/// check. `None` (GitHub still loading, or only restored data) is no evidence:
/// no branch lands through a PR.
pub async fn plan_cached(
    ctx: &AppContext,
    rows: Vec<WorktreeRecord>,
    github: Option<&Confirmed<GithubData>>,
) -> Result<RemovalPlans> {
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    // A person asked for this removal: the board's GitHub data covers each
    // row's own branch, so its other branches get one read of their own.
    crate::other_branches::observe(
        ctx,
        &rows,
        &state,
        github.map(|github| &**github),
        crate::other_branches::Ask::Github,
    )
    .await;
    plan_with_facts(ctx, rows, &state, github, None).await
}

/// Build removal evidence from caller-prepared wtstate and confirmed GitHub
/// data. This keeps automation evaluation on the same authoritative safety
/// path as explicit cleanup without launching another GitHub fetch.
pub async fn plan_with_facts(
    ctx: &AppContext,
    rows: Vec<WorktreeRecord>,
    state: &serde_json::Value,
    github: Option<&Confirmed<GithubData>>,
    warning: Option<String>,
) -> Result<RemovalPlans> {
    let empty = GithubData::default();
    let github = github.map_or(&empty, |github| &**github);
    plan_with_evidence(ctx, rows, state, github, warning).await
}

/// Local evidence failure belongs to its checkout. Automations for other rows
/// can proceed, but the failed row contributes no cleanup or landing proof.
/// GitHub remains a single confirmed, all-or-nothing batch input.
///
/// Facts use only `local_merged` and "landed with no hazards", so this reads
/// the hazards alone and never captures a removal revision: that digests the
/// whole checkout, untracked contents included, and this pass reruns on every
/// input change for every landed checkout awaiting cleanup. The one hazard a
/// capture adds (untracked content it could not hash) implies untracked files,
/// which the hazards already report as uncommitted changes. That is not a
/// safety shortcut: the fired cleanup plans afresh, and removal recaptures and
/// rechecks everything under its own lock.
pub async fn plan_automation_facts(
    ctx: &AppContext,
    rows: Vec<WorktreeRecord>,
    state: &serde_json::Value,
    github: Option<&Confirmed<GithubData>>,
) -> Result<AutomationLifecycleEvidence> {
    let empty = GithubData::default();
    let github = github.map_or(&empty, |github| &**github);
    landing_facts(ctx, rows, state, github, &watch_wants(state)).await
}

/// [`plan_automation_facts`] over a GitHub read the caller made itself, for
/// the worktrees and stages `wants` names.
pub async fn landing_facts(
    ctx: &AppContext,
    rows: Vec<WorktreeRecord>,
    state: &serde_json::Value,
    github: &GithubData,
    wants: &BTreeMap<String, WatchWants>,
) -> Result<AutomationLifecycleEvidence> {
    let lifecycle = service(ctx)?;
    // Timer-driven: record what is at hand and ask GitHub nothing more.
    crate::other_branches::observe(
        ctx,
        &rows,
        state,
        Some(github),
        crate::other_branches::Ask::Nothing,
    )
    .await;
    let published_bases = PublishedBases::default();
    let mut warning = None;
    let mut evidence = AutomationLifecycleEvidence::default();
    for row in rows {
        if row.is_main {
            continue;
        }
        let slug = row.target.slug().to_owned();
        let stored = &state["slugs"][row.target.slug()];
        let landing =
            landing_evidence(ctx, &row, stored, github, &published_bases, &mut warning).await;
        let landing = match landing {
            Ok(landing) => landing,
            Err(error) if !ctx.cancellation.is_cancelled() => {
                evidence.row_errors.insert(slug, format!("{error:#}"));
                continue;
            }
            Err(error) => return Err(error),
        };
        let clean_candidate = if landing.landed() && !wt_lifecycle::checkout_missing(&row).await {
            let base_tip = if landing.on_published_base() {
                published_bases.known(proof_repository(ctx)).await
            } else {
                None
            };
            match lifecycle
                .removal_hazards_on(&row.target, true, base_tip.as_deref(), &ctx.cancellation)
                .await
            {
                Ok(hazards) => hazards.is_empty(),
                Err(error) if !ctx.cancellation.is_cancelled() => {
                    evidence
                        .row_errors
                        .insert(slug, format!("{:#}", anyhow::Error::from(error)));
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            false
        };
        let owed = landing.landed().then(|| owed_check_stages(stored));
        // A watch asks the same questions an owed check does, of the stages
        // its conditions name.
        let watched = wants.get(&slug).copied().filter(|_| landing.landed());
        let asked = |stage| {
            owed.is_some_and(|owed| owed.stage(stage))
                || watched.is_some_and(|watched| watched.stage(stage))
        };
        let StageReach {
            in_production,
            deploys,
        } = stage_reach(ctx, &row, github, landing.through_merged_pr(), asked).await;
        evidence.rows.insert(
            slug,
            LifecycleFacts {
                local_merged: landing.on_published_base().then_some(true),
                clean_candidate,
                in_production,
                deploys,
            },
        );
    }
    if let Some(warning) = warning {
        tracing::debug!(%warning, "automation landing evidence is partial");
    }
    Ok(evidence)
}

/// How far a landed row's work travelled past the base branch.
struct StageReach {
    in_production: bool,
    deploys: wt_core::StageDeploys,
}

/// Production and deploy proof for the stages `asked` about. The probes
/// cost several Git calls per row, so a stage nobody asks about is not
/// read: it reads not promoted and, where it has a probe, not deployed.
async fn stage_reach(
    ctx: &AppContext,
    row: &WorktreeRecord,
    github: &GithubData,
    copy_of_merged_head: bool,
    asked: impl Fn(wt_core::VerifyStage) -> bool,
) -> StageReach {
    let separate_production = ctx.config.branch.separate_production();
    let in_production = separate_production
        && asked(wt_core::VerifyStage::Production)
        && reached_production(ctx, row, github, copy_of_merged_head).await;
    let probed = wt_core::VerifyStage::ALL
        .into_iter()
        .filter(|stage| asked(*stage) && ctx.config.environments.get(*stage).is_some())
        .collect::<Vec<_>>();
    let commits = if !probed.is_empty() {
        landing_commits(ctx, row, github, copy_of_merged_head).await
    } else {
        None
    };
    // A probed stage nobody asked about is still not shown deployed.
    let mut deploys = wt_core::StageDeploys::default()
        .for_probes(|stage| ctx.config.environments.get(stage).is_some());
    for stage in probed {
        // A deploy cannot be ahead of the Git landing it ships.
        let landed = match stage {
            wt_core::VerifyStage::Staging => true,
            wt_core::VerifyStage::Production => in_production || !separate_production,
        };
        let deployed = landed
            && match &commits {
                Some(commits) => {
                    crate::deploys::landing_deployed(ctx, stage, commits, &ctx.cancellation).await
                        == Some(true)
                }
                None => false,
            };
        deploys.set(stage, Some(deployed));
    }
    StageReach {
        in_production,
        deploys,
    }
}

/// What this process can prove of each row's landing, for saying what the
/// row owes: the base landing, and production and deploy proof for the
/// stages its checks name. `github` is the caller's own fresh read; without
/// one only Git ancestry proves a landing, or the row's own history where it
/// records the pull request merged and the work landed at the current HEAD
/// (see [`history_landed`]). A squash-merged row with neither reads as not
/// landed. A row whose evidence cannot be read is left out. Display only:
/// removal takes its proof from [`plan`].
pub async fn row_landings(
    ctx: &AppContext,
    rows: &[WorktreeRecord],
    state: &serde_json::Value,
    github: Option<&GithubData>,
    published_bases: &PublishedBases,
) -> BTreeMap<String, wt_core::Landing> {
    let empty = GithubData::default();
    let github = github.unwrap_or(&empty);
    let read: Vec<(&WorktreeRecord, bool, bool)> =
        stream::iter(rows.iter().filter(|row| !row.is_main))
            .map(|row| async move {
                let stored = &state["slugs"][row.target.slug()];
                let mut warning = None;
                landing_evidence(ctx, row, stored, github, published_bases, &mut warning)
                    .await
                    .ok()
                    .map(|landing| (row, landing.landed(), landing.through_merged_pr()))
            })
            .buffer_unordered(ROW_READS)
            .filter_map(std::future::ready)
            .collect()
            .await;
    // GitHub not returning a pull request is no answer about it, and one it
    // returns merged agrees with a history that says so. One that it
    // returns open or closed stands against the history.
    let silent: Vec<String> = read
        .iter()
        .filter(|(row, landed, _)| {
            !landed
                && github
                    .prs
                    .get(&row.target.branch)
                    .is_none_or(|pr| pr.state == "MERGED")
        })
        .map(|(row, _, _)| row.target.slug().to_owned())
        .collect();
    let history = if silent.is_empty() {
        BTreeMap::new()
    } else {
        ctx.database
            .call(move |store| Ok(store.read_worktree_events_for(&silent, HISTORY_PROOF_EVENTS)?))
            .await
            .unwrap_or_default()
    };
    let history = &history;
    stream::iter(read)
        .map(|(row, landed, through_merged_pr)| async move {
            let slug = row.target.slug();
            let stored = &state["slugs"][slug];
            let by_history = !landed
                && match history.get(slug) {
                    Some(events) => history_landed(ctx, row, events).await,
                    None => false,
                };
            let landed = landed || by_history;
            let owed = landed.then(|| owed_check_stages(stored));
            let asked = |stage| owed.is_some_and(|owed| owed.stage(stage));
            // The history's landing is the merge of the row's pull request.
            let reach = stage_reach(ctx, row, github, through_merged_pr || by_history, asked).await;
            (
                slug.to_owned(),
                wt_core::Landing::new(
                    landed,
                    reach.in_production,
                    ctx.config.branch.separate_production(),
                )
                .with_deploys(reach.deploys),
            )
        })
        .buffer_unordered(ROW_READS)
        .collect()
        .await
}

/// How many rows [`row_landings`] reads at once. Each read is a handful of
/// short Git calls; the process runner bounds the subprocesses themselves.
const ROW_READS: usize = 8;

/// How much of a row's newest history is read for [`history_landed`].
const HISTORY_PROOF_EVENTS: usize = 200;

/// Whether the row's own history proves the landing GitHub is silent about:
/// it records the pull request merged, and the work landed at the HEAD the
/// checkout is on now (see [`wt_core::history_landed_at`]). A stopped rebase
/// or merge has a transient HEAD and proves nothing.
async fn history_landed(
    ctx: &AppContext,
    row: &WorktreeRecord,
    events: &[wt_core::WorktreeEvent],
) -> bool {
    if wt_vcs::operation_in_progress(row.git_dir.as_deref()).await
        || wt_lifecycle::checkout_missing(row).await
    {
        return false;
    }
    let head = run_git(
        ctx,
        Path::new(&row.target.path),
        ["rev-parse", "--verify", "HEAD"],
    )
    .await
    .ok()
    .filter(|output| output.status.success())
    .map(|output| output.stdout_text().trim().to_owned());
    head.is_some_and(|head| wt_core::history_landed_at(events, &head))
}

/// The board's "in production" proof: HEAD, or the merge commit of the PR
/// its work merged through, is contained in the production branch. The production
/// branch is in `keep_fresh`, so its local head is current; its remote-tracking
/// ref is the fallback. Any failure is unknown, which reads as not yet.
async fn reached_production(
    ctx: &AppContext,
    row: &WorktreeRecord,
    github: &GithubData,
    copy_of_merged_head: bool,
) -> bool {
    let Some(production) = ctx.config.branch.production.as_deref() else {
        return false;
    };
    let path = Path::new(&row.target.path);
    let mut production_ref = None;
    for candidate in [production.to_owned(), format!("origin/{production}")] {
        let spec = format!("{candidate}^{{commit}}");
        if let Ok(output) = run_git(ctx, path, ["rev-parse", "--verify", "--quiet", &spec]).await
            && output.status.success()
        {
            production_ref = Some(candidate);
            break;
        }
    }
    let Some(production_ref) = production_ref else {
        tracing::debug!(
            slug = row.target.slug(),
            production,
            "production branch unresolved; landing reads as not yet promoted"
        );
        return false;
    };
    let Some(commits) = landing_commits(ctx, row, github, copy_of_merged_head).await else {
        return false;
    };
    for commit in commits {
        if let Ok(output) = run_git(
            ctx,
            path,
            ["merge-base", "--is-ancestor", &commit, &production_ref],
        )
        .await
            && output.status.success()
        {
            return true;
        }
    }
    false
}

/// The commits that prove where the row's work landed: HEAD, and the merge
/// commit of the PR merged at HEAD, or of the merged PR the landing was
/// proven through while HEAD is another commit (`copy_of_merged_head`: a
/// copy of the head it merged from, the same patches, or the row's own
/// history). Without it a squash merge, or a branch that moved after it
/// merged, never reads as deployed: HEAD is not what was deployed. `None`
/// when HEAD cannot be read.
async fn landing_commits(
    ctx: &AppContext,
    row: &WorktreeRecord,
    github: &GithubData,
    copy_of_merged_head: bool,
) -> Option<Vec<String>> {
    let path = Path::new(&row.target.path);
    let head = run_git(ctx, path, ["rev-parse", "--verify", "HEAD"])
        .await
        .ok()
        .filter(|output| output.status.success())?
        .stdout_text()
        .trim()
        .to_owned();
    let merge = github.prs.get(&row.target.branch).and_then(|pr| {
        wt_core::merged_pr_oid(
            pr.head_ref_oid.as_deref(),
            &head,
            copy_of_merged_head,
            &pr.state,
            pr.merge_commit_oid.as_deref(),
        )
        .map(str::to_owned)
    });
    Some(std::iter::once(head).chain(merge).collect())
}

/// The stages of the row's undischarged checks. The production and deploy
/// probes cost several Git calls per row, so they run only where their
/// answer decides something: those stages.
fn owed_check_stages(stored: &serde_json::Value) -> WatchWants {
    let mut wants = WatchWants::default();
    for (stage, _) in wt_core::parse_work_status(&stored["work"])
        .map(|work| work.open_checks())
        .unwrap_or_default()
    {
        match stage {
            wt_core::VerifyStage::Staging => wants.staging = true,
            wt_core::VerifyStage::Production => wants.production = true,
        }
    }
    wants
}

/// The worktrees that owe a post-merge check, by slug, with the stages
/// owed: their landing is worth reading even where no rule asks for it,
/// because wt itself wakes a session whose check came due.
pub fn check_wants(state: &serde_json::Value) -> BTreeMap<String, WatchWants> {
    state["slugs"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(slug, stored)| {
            let wants = owed_check_stages(stored);
            (wants != WatchWants::default()).then(|| (slug.clone(), wants))
        })
        .collect()
}

/// The base tip a landing is proven against, per object store, for one batch
/// of rows. By default it is the tip origin advertises now, which is what a
/// removal or any other write is decided from.
#[derive(Default)]
pub struct PublishedBases {
    tips: tokio::sync::Mutex<BTreeMap<PathBuf, Option<String>>>,
    last_fetched: bool,
}

impl PublishedBases {
    /// For a command that only prints the landing: the base as origin was
    /// last fetched, with no round trip to it. It differs from the advertised
    /// tip only while a fetch is due, where a landing reads as not yet, or
    /// after the base was rewound.
    pub fn last_fetched() -> Self {
        Self {
            tips: Default::default(),
            last_fetched: true,
        }
    }

    /// The tip a proof in this batch read, if one did.
    async fn known(&self, repository: &Path) -> Option<String> {
        self.tips.lock().await.get(repository).cloned().flatten()
    }
}

#[derive(Default)]
struct Landing {
    pr_landed: bool,
    local_merged: bool,
    /// The pull request merged from an earlier head and the branch was
    /// rebased since: every commit it has beyond the advertised base is one
    /// whose patch that base already holds.
    patch_merged: bool,
    /// The pull request merged from an earlier head and HEAD holds nothing
    /// beyond that head and the base: it was rebased, or had the base merged
    /// in, after the push. Its work went where the merge commit went.
    copy_of_merged_head: bool,
    /// HEAD has no commits beyond the recorded fork base, as Git read it.
    no_own_work: bool,
}

impl Landing {
    fn landed(&self) -> bool {
        self.pr_landed || self.local_merged || self.patch_merged || self.copy_of_merged_head
    }

    /// Whether the proof names the base tip origin advertised, which the
    /// removal then carries as its witness.
    fn on_published_base(&self) -> bool {
        self.local_merged || self.patch_merged
    }

    /// The landing was proven through the branch's merged pull request
    /// while HEAD is not the head it merged from: the work went where that
    /// pull request's merge commit went, which HEAD alone cannot show.
    fn through_merged_pr(&self) -> bool {
        self.copy_of_merged_head || self.patch_merged
    }
}

/// The single landing proof shared by explicit cleanup and automation facts.
async fn landing_evidence(
    ctx: &AppContext,
    row: &WorktreeRecord,
    stored: &serde_json::Value,
    github: &GithubData,
    published_bases: &PublishedBases,
    warning: &mut Option<String>,
) -> Result<Landing> {
    let path = Path::new(&row.target.path);
    // A stopped rebase or merge has a transient HEAD; it proves nothing.
    // Without a checkout there is no HEAD to prove anything with.
    if wt_vcs::operation_in_progress(row.git_dir.as_deref()).await
        || wt_lifecycle::checkout_missing(row).await
    {
        return Ok(Landing::default());
    }
    let head = run_git(ctx, path, ["rev-parse", "--verify", "HEAD"])
        .await?
        .checked("git")?
        .stdout_text()
        .trim()
        .to_owned();
    let mut no_own_work = false;
    let own_work = if let Some(base_sha) = stored["baseSha"].as_str() {
        // A corrupted fork anchor is unknown, never evidence of landing. An
        // empty branch must not inherit its parent's landing.
        let own = run_git(
            ctx,
            path,
            ["rev-list", "--count", &format!("{base_sha}..HEAD")],
        )
        .await?;
        let count = own
            .status
            .success()
            .then(|| own.stdout_text().trim().parse::<u64>().ok())
            .flatten();
        no_own_work = count == Some(0);
        count.is_some_and(|n| n > 0)
    } else {
        // A worktree adopted from an existing branch before adoption
        // recorded an anchor has none. The proofs below are then all there
        // is, and each is one an empty branch cannot give: a pull request
        // merged at this HEAD, or a HEAD the base holds off its own line.
        true
    };
    let merged_pr = github
        .prs
        .get(&row.target.branch)
        .filter(|pr| pr.state == "MERGED");
    let pr_landed =
        own_work && merged_pr.is_some_and(|pr| pr.head_ref_oid.as_deref() == Some(head.as_str()));
    let local_merged = own_work
        && !pr_landed
        && published_base_contains(
            ctx,
            path,
            &head,
            &row.target.branch,
            published_bases,
            warning,
        )
        .await?;
    let copy_of_merged_head = match merged_pr.and_then(|pr| pr.head_ref_oid.as_deref()) {
        Some(merged_head) if own_work && !pr_landed && !local_merged => {
            copy_of_published_head(ctx, path, merged_head, &head, base_branch(ctx, stored)).await
        }
        _ => false,
    };
    let patch_merged = own_work
        && !pr_landed
        && !local_merged
        && !copy_of_merged_head
        && merged_pr.is_some()
        && published_base_holds_patches(ctx, path, &head, published_bases, warning).await?;
    Ok(Landing {
        pr_landed,
        local_merged,
        patch_merged,
        copy_of_merged_head,
        no_own_work,
    })
}

/// The base the row forked from, as recorded, else the configured one.
fn base_branch<'a>(ctx: &'a AppContext, stored: &'a serde_json::Value) -> &'a str {
    stored["baseBranch"]
        .as_str()
        .filter(|base| !base.is_empty())
        .unwrap_or(&ctx.config.branch.base)
}

/// Whether `head` holds nothing beyond the head a pull request merged from
/// and the base as origin was last fetched (see
/// [`wt_vcs::published_head_holds_everything`]). It asks origin nothing: the
/// merge is GitHub's word, and the base only discounts commits the branch
/// picked up from it, which origin had when they were fetched.
async fn copy_of_published_head(
    ctx: &AppContext,
    path: &Path,
    merged_head: &str,
    head: &str,
    base: &str,
) -> bool {
    let base = format!(
        "refs/remotes/origin/{}",
        base.strip_prefix("origin/").unwrap_or(base)
    );
    let held = wt_vcs::published_head_holds_everything(merged_head, head, &base, |args| async {
        let output = run_git(ctx, path, args).await.ok()?;
        (!output.stdout_truncated).then(|| wt_vcs::GitRead {
            code: output.status.code(),
            stdout: output.stdout_text(),
        })
    })
    .await;
    matches!(held, wt_vcs::BeyondBase::Nothing(_))
}

/// How many rows are planned at once. A plan is two captures of the checkout
/// and a dozen short Git reads, all through the process runner, which bounds
/// the subprocesses themselves; a wider fan-out only queues there.
const PLAN_ROWS: usize = 4;

/// `github` is either this process's fresh fetch or confirmed leaf data; the
/// public entry points never accept displayed or restored data.
async fn plan_with_evidence(
    ctx: &AppContext,
    rows: Vec<WorktreeRecord>,
    state: &serde_json::Value,
    github: &GithubData,
    mut warning: Option<String>,
) -> Result<RemovalPlans> {
    let lifecycle = service(ctx)?;
    let published_bases = PublishedBases::default();
    let (lifecycle, published_bases) = (&lifecycle, &published_bases);
    // Rows are read side by side and reported in the order given. They share
    // the batch's one published base, read by whichever row asks first.
    let mut planned = std::pin::pin!(
        stream::iter(rows.into_iter().filter(|row| !row.is_main))
            .map(|row| async move {
                let mut warning = None;
                let plan = plan_row(
                    ctx,
                    lifecycle,
                    row,
                    state,
                    github,
                    published_bases,
                    &mut warning,
                )
                .await;
                (plan, warning)
            })
            .buffered(PLAN_ROWS)
    );
    let mut plans = Vec::new();
    while let Some((plan, row_warning)) = planned.next().await {
        warning = join_warnings(warning, row_warning);
        plans.push(plan?);
    }
    Ok(RemovalPlans {
        rows: plans,
        warning,
    })
}

fn join_warnings(earlier: Option<String>, later: Option<String>) -> Option<String> {
    match (earlier, later) {
        (Some(earlier), Some(later)) => Some(format!("{earlier}; {later}")),
        (earlier, later) => earlier.or(later),
    }
}

/// One row's removal plan: its landing proof, the hazards and revision the
/// removal will be checked against, and the record it leaves behind.
async fn plan_row(
    ctx: &AppContext,
    lifecycle: &LifecycleService,
    row: WorktreeRecord,
    state: &serde_json::Value,
    github: &GithubData,
    published_bases: &PublishedBases,
    warning: &mut Option<String>,
) -> Result<RemovalPlan> {
    let stored = &state["slugs"][row.target.slug()];
    let landing = landing_evidence(ctx, &row, stored, github, published_bases, warning).await?;
    let landed = landing.landed();
    let pr_landed = landing.pr_landed;
    let mut extra = serde_json::Map::new();
    let pr = github.prs.get(&row.target.branch);
    let ended = !landed
        && wt_core::ended_with_nothing_to_land(
            wt_core::parse_work_status(&stored["work"]).as_ref(),
            landing
                .no_own_work
                .then(|| pr.is_some_and(|pr| pr.state == "OPEN")),
        );
    if let Some(title) = stored["manualTitle"]
        .as_str()
        .filter(|title| !title.trim().is_empty())
        .or_else(|| {
            pr.map(|pr| pr.title.as_str())
                .filter(|title| !title.trim().is_empty())
        })
    {
        extra.insert("title".into(), serde_json::json!(title));
    }
    if let Some(issue_id) =
        wt_app_core::issue_identity::resolve(row.target.slug(), stored["issueId"].as_str())
    {
        extra.insert("issueId".into(), serde_json::json!(issue_id));
    }
    if let Some(github_issue) = stored.get("githubIssue") {
        extra.insert("githubIssue".into(), github_issue.clone());
    }
    // The removal record is where the worktree's other branches
    // stay findable once its reflog is gone.
    if let Some(others) = stored
        .get(wt_core::OTHER_BRANCHES)
        .filter(|others| others.as_object().is_some_and(|others| !others.is_empty()))
    {
        extra.insert(wt_core::OTHER_BRANCHES.into(), others.clone());
    }
    if landed {
        extra.insert("gitState".into(), serde_json::json!("merged"));
    }
    // The provider's mirror forgets a settled pull request once its
    // worktree is gone, so the record keeps how many checks were closed.
    let closed = wt_core::provided::row_provided(
        &wt_store::stored_provided(state),
        row.target.slug(),
        stored["createdAt"].as_str(),
    )
    .prs
    .iter()
    .flat_map(|entry| &entry.checks)
    .filter(|check| check.state.closed())
    .count();
    if closed > 0 {
        extra.insert(wt_core::CHECKS_CLOSED.into(), serde_json::json!(closed));
    }
    // A branch may have advanced after an older PR merged. Persist the
    // current revision's verdict so historical PR metadata cannot turn
    // those unlanded commits into a claim that all work landed.
    extra.insert(
        "landedOnAtRemoval".into(),
        serde_json::json!(if landed { "base" } else { "unlanded" }),
    );
    if let Some(pr) = pr {
        extra.insert("prNumber".into(), serde_json::json!(pr.number));
        extra.insert("prUrl".into(), serde_json::json!(pr.url));
        extra.insert("prState".into(), serde_json::json!(pr.state));
        // The merge commit is where the work went when the pull request
        // merged at this HEAD or at a head this one is a copy of. Matching
        // patches prove less: commits added after the merge may have reached
        // the base another way, later than the merge commit, and a watch or
        // an owed check following it would come due before they shipped.
        if (pr_landed || landing.copy_of_merged_head)
            && pr.state == "MERGED"
            && let Some(merge_oid) = &pr.merge_commit_oid
        {
            extra.insert("prMergeCommitOid".into(), serde_json::json!(merge_oid));
        }
    }
    let mut removed_snapshot = wt_store::RemovedWorktree {
        slug: row.target.slug().to_owned(),
        branch: row.target.branch.clone(),
        removed_at: String::new(),
        work: None,
        automations_paused: None,
        extra,
    };
    let base_tip = if landing.on_published_base() {
        published_bases.known(proof_repository(ctx)).await
    } else {
        None
    };
    let mut revision = lifecycle
        .removal_revision_on(&row.target, landed, base_tip.as_deref(), &ctx.cancellation)
        .await?;
    revision.published_base =
        base_tip.map(|tip| Box::new((format!("refs/heads/{}", ctx.config.branch.base), tip)));
    // Landed by Git alone, the base contains HEAD itself: that is the commit
    // a watch on the removed worktree follows to a stage. A landing proven
    // only by matching patches names no commit: none of the branch's own
    // is in the base, and the merge commit need not hold all of them.
    if landing.local_merged && !revision.head.is_empty() {
        removed_snapshot.extra.insert(
            wt_store::LANDING_COMMIT_OID.into(),
            serde_json::json!(revision.head),
        );
    }
    let hazards = revision.hazards.clone();
    let branch_note = lifecycle
        .kept_branch(&row, false, &ctx.cancellation)
        .await
        .unwrap_or_else(|error| {
            Some(format!(
                "kept branch {}: could not check whether removal may delete it: {error}",
                row.target.branch
            ))
        });
    Ok(RemovalPlan {
        row,
        landed,
        ended,
        hazards,
        branch_note,
        revision,
        removed_snapshot,
    })
}

/// A cached ancestry match only nominates a candidate. Confirm that the origin
/// still advertises a containing base tip before it can waive the unpushed-work
/// guard. Query once per object store in a batch, without changing any checkout,
/// fetching every branch, or running keep-fresh/install hooks.
async fn published_base_contains(
    ctx: &AppContext,
    path: &Path,
    head: &str,
    branch: &str,
    published: &PublishedBases,
    warning: &mut Option<String>,
) -> Result<bool> {
    let reference = format!("refs/remotes/origin/{}", ctx.config.branch.base);
    let cached = run_git(ctx, path, ["merge-base", "--is-ancestor", head, &reference]).await?;
    if !cached.status.success() {
        return Ok(false);
    }
    let Some(tip) = published_tip(ctx, published, warning).await? else {
        return Ok(false);
    };
    // A newly advertised object may not have been fetched yet. Missing objects
    // are unknown, not a reason to trust the older local base.
    if !run_git(ctx, path, ["merge-base", "--is-ancestor", head, &tip])
        .await?
        .status
        .success()
    {
        return Ok(false);
    }
    // Contained is not landed when HEAD is only a snapshot of the base: a
    // lagging fork anchor would otherwise count base commits as own work.
    let line = run_git(ctx, path, wt_vcs::mainline_args(&tip, head)).await?;
    if !line.status.success() || line.stdout_truncated {
        return Ok(true);
    }
    let reflog = run_git(ctx, path, wt_vcs::branch_reflog_args(branch)).await?;
    let reflog = if reflog.status.success() {
        reflog.stdout_text().to_string()
    } else {
        String::new()
    };
    Ok(wt_vcs::contained_head_landed(
        &line.stdout_text(),
        &reflog,
        head,
    ))
}

/// Whether the base tip origin advertises holds, by patch, every commit
/// `head` has beyond it, and there is at least one. A tip not fetched yet
/// or a failed read is unknown, which is not landed.
async fn published_base_holds_patches(
    ctx: &AppContext,
    path: &Path,
    head: &str,
    published: &PublishedBases,
    warning: &mut Option<String>,
) -> Result<bool> {
    let Some(tip) = published_tip(ctx, published, warning).await? else {
        return Ok(false);
    };
    let held = wt_vcs::base_holds_everything(&tip, head, None, |args| async {
        let output = run_git(ctx, path, args).await.ok()?;
        (!output.stdout_truncated).then(|| wt_vcs::GitRead {
            code: output.status.code(),
            stdout: output.stdout_text(),
        })
    })
    .await;
    Ok(matches!(held, wt_vcs::BeyondBase::Nothing(commits) if commits > 0))
}

/// The object store whose origin a landing proof is read from and rechecked
/// against: linked worktrees share the main clone's.
fn proof_repository(ctx: &AppContext) -> &Path {
    ctx.config.paths.main_clone.as_path()
}

/// The base tip of this batch (see [`PublishedBases`]), read once per object
/// store. `None` when it could not be read.
async fn published_tip(
    ctx: &AppContext,
    published: &PublishedBases,
    warning: &mut Option<String>,
) -> Result<Option<String>> {
    let repository = proof_repository(ctx);
    // Held across the read, so rows asking at once share one answer.
    let mut tips = published.tips.lock().await;
    if !tips.contains_key(repository) {
        let is_oid = |oid: &str| {
            matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
        };
        let tip = if published.last_fetched {
            let fetched = format!("refs/remotes/origin/{}^{{commit}}", ctx.config.branch.base);
            let result = run_git(
                ctx,
                repository,
                ["rev-parse", "--verify", "--quiet", &fetched],
            )
            .await?;
            Some(result.stdout_text().trim().to_owned())
                .filter(|oid| result.status.success() && is_oid(oid))
        } else {
            let remote_ref = format!("refs/heads/{}", ctx.config.branch.base);
            let result = run_git(
                ctx,
                repository,
                ["ls-remote", "--exit-code", "--refs", "origin", &remote_ref],
            )
            .await?;
            if result.status.success() {
                result.stdout_text().lines().find_map(|line| {
                    let (oid, name) = line.split_once('\t')?;
                    (name == remote_ref && is_oid(oid)).then(|| oid.to_owned())
                })
            } else {
                None
            }
        };
        if tip.is_none() {
            let detail = format!(
                "Current origin/{} landing proof unavailable; cached refs are not sufficient",
                ctx.config.branch.base
            );
            *warning = Some(match warning.take() {
                Some(previous) => format!("{previous}; {detail}"),
                None => detail,
            });
        }
        tips.insert(repository.to_path_buf(), tip);
    }
    Ok(tips.get(repository).cloned().flatten())
}

/// Re-plan the exact confirmed set. Never expand a user's confirmation because
/// another row became eligible while the dialog was open.
pub async fn cleanup_confirmed(
    ctx: &AppContext,
    confirmed: &[wt_board::RemovalRevision],
) -> Result<String> {
    start_cleanup_with_evidence(
        ctx,
        confirmed,
        Evidence::Fresh,
        None,
        wt_core::RemovedVia::BoardCleanup,
    )
    .await?
    .finish()
    .await
}

/// Check the exact board-selected rows after confirmation. Only confirmed
/// GitHub evidence can prove a PR landing; local hazards are checked again.
pub async fn cleanup_targets_cached(
    ctx: &AppContext,
    targets: &[wt_board::CleanupTarget],
    github: Option<&Confirmed<GithubData>>,
) -> Result<String> {
    start_cleanup_targets_cached(ctx, targets, github)
        .await?
        .finish()
        .await
}

/// The first half of [`cleanup_targets_cached`]: plan every selected row
/// and start the removal of each one that passes. It returns once every
/// selected row is decided, before any removal is waited for:
///
/// - started ([`CleanupStarts::started`]): its worker holds the worktree's
///   lifecycle lock until the removal ends, or has already finished (the
///   contract of `_destroy::start_prepared_remove`). No other lifecycle
///   operation can reach that worktree first, so whoever kept other work
///   off the host for these rows may stop.
/// - kept: refused or failed before a worker took it. Nothing is running.
/// - unresolved ([`CleanupStarts::unresolved`]): a worker acknowledged the
///   job and did not report holding the worktree in time. It may still be
///   running without the lock, so these rows are not safe to stop
///   excluding.
///
/// [`CleanupStarts::finish`] then waits for the started removals and gives
/// the reply `cleanup_targets_cached` gives. Dropping the value instead
/// abandons only the wait: the workers are durable and finish on their own.
pub async fn start_cleanup_targets_cached(
    ctx: &AppContext,
    targets: &[wt_board::CleanupTarget],
    github: Option<&Confirmed<GithubData>>,
) -> Result<CleanupStarts> {
    start_cleanup_with_evidence(
        ctx,
        &[],
        Evidence::Cached(github),
        Some(targets),
        wt_core::RemovedVia::BoardCleanup,
    )
    .await
}

/// [`start_cleanup_targets_cached`] for the engine's own cleanup
/// (`[lifecycle] clean_landed_after`): the same plan and the same checks
/// under each worktree's lock, with GitHub read afresh, since nobody
/// confirmed what a board showed.
pub async fn start_auto_cleanup(
    ctx: &AppContext,
    targets: &[wt_board::CleanupTarget],
) -> Result<CleanupStarts> {
    start_cleanup_with_evidence(
        ctx,
        &[],
        Evidence::Fresh,
        Some(targets),
        wt_core::RemovedVia::AutoCleanup,
    )
    .await
}

/// One removal a cleanup started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartedRemoval {
    /// The worktree's ledger key, as the selection named it.
    pub key: String,
    pub slug: String,
    /// The durable job, for `_destroy::wait_for_completion`.
    pub job_id: String,
    index: usize,
}

/// A cleanup whose every selected row is decided: see
/// [`start_cleanup_targets_cached`].
pub struct CleanupStarts {
    ctx: AppContext,
    outcome: StartOutcome,
}

/// What the start half decided, apart from how completions are waited for.
struct StartOutcome {
    /// Why each selection was kept, in the order it was confirmed.
    kept: Vec<Option<String>>,
    started: Vec<StartedRemoval>,
    /// Slugs whose start could not tell whether its worker runs.
    unresolved: Vec<String>,
    /// Selections kept only because their agent was not idle.
    agent_busy: BTreeSet<usize>,
}

impl CleanupStarts {
    /// The removals now running under their own worktree locks.
    pub fn started(&self) -> &[StartedRemoval] {
        &self.outcome.started
    }

    /// The slugs whose worker may be running without having taken its
    /// worktree's lock. Empty in the ordinary case.
    pub fn unresolved(&self) -> &[String] {
        &self.outcome.unresolved
    }

    /// Wait for every started removal and report the whole cleanup, as
    /// [`cleanup_targets_cached`] does. Like that call it waits on the
    /// durable jobs and ignores UI cancellation, so an accepted cleanup is
    /// drained at shutdown the same way.
    pub async fn finish(self) -> Result<String> {
        let ctx = &self.ctx;
        finish_cleanup(self.outcome, |job| async move {
            crate::commands::_destroy::wait_for_completion(ctx, &job).await
        })
        .await
    }
}

enum Evidence<'a> {
    Fresh,
    Cached(Option<&'a Confirmed<GithubData>>),
}

async fn start_cleanup_with_evidence(
    ctx: &AppContext,
    confirmed: &[wt_board::RemovalRevision],
    evidence: Evidence<'_>,
    targets: Option<&[wt_board::CleanupTarget]>,
    via: wt_core::RemovedVia,
) -> Result<CleanupStarts> {
    // Board selections carry identity only. Current hazards and landing proof
    // must pass before the worker receives its locked removal revision.
    let selections = if let Some(targets) = targets {
        targets
            .iter()
            .map(CleanupSelection::Target)
            .collect::<Vec<_>>()
    } else {
        confirmed.iter().map(CleanupSelection::Revision).collect()
    };
    let live = ctx.repository.inventory(&ctx.cancellation).await?;
    let (rows, kept) = select_rows(live, &selections);
    let selected: Vec<WorktreeRecord> = rows.iter().map(|(_, row)| row.clone()).collect();
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    // Confirmed data that is still loading is no GitHub read at all.
    let read_github = !matches!(evidence, Evidence::Cached(None));
    let (fresh, empty);
    let github = match evidence {
        Evidence::Cached(github) => {
            empty = GithubData::default();
            github.map_or(&empty, |github| &**github)
        }
        Evidence::Fresh => {
            fresh = fresh_github(ctx, &selected).await?.0;
            &fresh
        }
    };
    crate::other_branches::observe(
        ctx,
        &selected,
        &state,
        read_github.then_some(github),
        crate::other_branches::Ask::Github,
    )
    .await;
    let lifecycle = service(ctx)?;
    let published_bases = PublishedBases::default();
    let prepared = crate::commands::_destroy::prepare_removals(ctx)
        .await
        .map_err(|error| format!("{error:#}"));
    let (lifecycle, published_bases, prepared, state) =
        (&lifecycle, &published_bases, &prepared, &state);
    let outcome = start_cleanup(
        &selections,
        rows,
        kept,
        |row| async move {
            let mut warning = None;
            plan_row(
                ctx,
                lifecycle,
                row,
                state,
                github,
                published_bases,
                &mut warning,
            )
            .await
        },
        |plan| async move {
            if let Err(error) = prepared {
                bail!("{error}");
            }
            crate::commands::_destroy::start_prepared_remove(
                ctx,
                &plan.row,
                crate::commands::_destroy::DestroyOptions {
                    force: false,
                    delete_branch: true,
                    // Work that ended with nothing to land is removed
                    // without a landed removal's waivers, as its plan was.
                    landed: plan.landed,
                    ended: plan.ended,
                    expected_revision: Some(plan.revision),
                    removed_snapshot: Some(plan.removed_snapshot),
                    require_idle_agents: true,
                    by: Some(wt_core::RemovedBy::board(via)),
                },
            )
            .await
        },
    )
    .await;
    Ok(CleanupStarts {
        ctx: ctx.clone(),
        outcome,
    })
}

/// The live rows a confirmed cleanup may touch: for each selection, the
/// worktree that still is what was confirmed (key, path, branch and HEAD).
/// A selection without one is kept with the reason, and no other live row
/// is returned at all, so nothing downstream can plan or remove it.
fn select_rows(
    live: Vec<WorktreeRecord>,
    selections: &[CleanupSelection<'_>],
) -> (Vec<(usize, WorktreeRecord)>, Vec<Option<String>>) {
    let mut by_key: BTreeMap<_, _> = live
        .into_iter()
        .filter(|row| !row.is_main)
        .map(|row| (wt_core::worktree_target_key(&row.target), row))
        .collect();
    // Why each selection was kept, in the order it was confirmed.
    let mut kept: Vec<Option<String>> = vec![None; selections.len()];
    let mut rows = Vec::new();
    for (index, expected) in selections.iter().enumerate() {
        match by_key.remove(expected.key()) {
            Some(row) if expected.matches_row(&row) => rows.push((index, row)),
            _ => {
                kept[index] = Some(format!(
                    "{}: no longer present or identity changed",
                    expected.key()
                ))
            }
        }
    }
    (rows, kept)
}

/// Plan each selected row on its own and start its removal as soon as its
/// plan passes, while later rows are still being read: a failed or refused
/// row keeps only itself, and a removal never waits on another row's
/// checkout. Returns when every row is started or kept. `start` returns
/// the job that [`finish_cleanup`] then follows to its end.
async fn start_cleanup<P, PF, S, SF>(
    selections: &[CleanupSelection<'_>],
    rows: Vec<(usize, WorktreeRecord)>,
    kept: Vec<Option<String>>,
    plan: P,
    start: S,
) -> StartOutcome
where
    P: Fn(WorktreeRecord) -> PF,
    PF: Future<Output = Result<RemovalPlan>>,
    S: Fn(RemovalPlan) -> SF,
    SF: Future<Output = Result<String>>,
{
    let (plan, start) = (&plan, &start);
    let mut starting = std::pin::pin!(
        stream::iter(rows)
            // Items are owned: a borrowed one makes the stream's closure
            // too specific for a caller that must be `Send`.
            .map(|(index, row)| async move {
                let expected = &selections[index];
                let slug = row.target.slug().to_owned();
                // The error keeps its type: a start that cannot say whether
                // its worker is running must not read as a row that was kept.
                let started = match plan(row).await {
                    Err(error) => Err(error),
                    Ok(plan) if !expected.matches_revision(&plan.revision) => {
                        Err(anyhow::anyhow!("checkout changed after confirmation"))
                    }
                    Ok(plan) if !plan.hazards.is_empty() => {
                        Err(anyhow::anyhow!("{}", plan.hazards.join(", ")))
                    }
                    Ok(plan) if !plan.landed && !plan.ended => {
                        Err(anyhow::anyhow!("landing no longer proven"))
                    }
                    Ok(plan) => start(plan).await,
                };
                (index, slug, started)
            })
            .buffer_unordered(PLAN_ROWS)
    );
    let mut outcome = StartOutcome {
        kept,
        started: Vec::new(),
        unresolved: Vec::new(),
        agent_busy: BTreeSet::new(),
    };
    while let Some((index, slug, started)) = starting.next().await {
        match started {
            Ok(job_id) => outcome.started.push(StartedRemoval {
                key: selections[index].key().to_owned(),
                slug,
                job_id,
                index,
            }),
            Err(error) => {
                if error
                    .downcast_ref::<crate::commands::_destroy::RemovalUncertain>()
                    .is_some()
                {
                    outcome.unresolved.push(slug.clone());
                }
                if error
                    .downcast_ref::<crate::commands::_destroy::AgentNotIdle>()
                    .is_some()
                {
                    outcome.agent_busy.insert(index);
                }
                outcome.kept[index] = Some(format!("{slug}: {error:#}"));
            }
        }
    }
    outcome
}

/// Follow every started removal to its end and word the cleanup's reply.
/// The removals run in their own workers, so they are waited for together.
async fn finish_cleanup<W, WF>(outcome: StartOutcome, wait: W) -> Result<String>
where
    W: Fn(String) -> WF,
    WF: Future<Output = Result<()>>,
{
    let StartOutcome {
        mut kept,
        started,
        unresolved,
        mut agent_busy,
    } = outcome;
    let wait = &wait;
    let mut finishing: FuturesUnordered<_> = started
        .into_iter()
        .map(|removal| async move {
            let finished = wait(removal.job_id).await;
            (removal.index, removal.slug, finished)
        })
        .collect();
    let mut removed = 0;
    let mut uncertain = !unresolved.is_empty();
    while let Some((index, slug, finished)) = finishing.next().await {
        match finished {
            Ok(()) => removed += 1,
            Err(error) => {
                uncertain |= error
                    .downcast_ref::<crate::commands::_destroy::RemovalUncertain>()
                    .is_some();
                if error
                    .downcast_ref::<crate::commands::_destroy::AgentNotIdle>()
                    .is_some()
                {
                    agent_busy.insert(index);
                }
                kept[index] = Some(format!("{slug}: {error:#}"));
            }
        }
    }
    let only_agents_busy = kept
        .iter()
        .enumerate()
        .all(|(index, kept)| kept.is_none() || agent_busy.contains(&index));
    let kept: Vec<String> = kept.into_iter().flatten().collect();
    if !kept.is_empty() {
        if uncertain {
            return Err(crate::commands::_destroy::RemovalUncertain(format!(
                "Removed {}; unresolved: {}",
                worktrees(removed),
                kept.join("; ")
            ))
            .into());
        }
        let message = format!("Removed {}; kept {}", worktrees(removed), kept.join("; "));
        // Callers that retry later need to know nothing else went wrong.
        if only_agents_busy {
            return Err(crate::commands::_destroy::AgentNotIdle(message).into());
        }
        bail!("{message}");
    }
    Ok(format!("Removed {}", worktrees(removed)))
}

fn worktrees(count: usize) -> String {
    format!("{count} worktree{}", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
async fn run_cleanup<P, PF, S, SF, W, WF>(
    selections: &[CleanupSelection<'_>],
    rows: Vec<(usize, WorktreeRecord)>,
    kept: Vec<Option<String>>,
    plan: P,
    start: S,
    wait: W,
) -> Result<String>
where
    P: Fn(WorktreeRecord) -> PF,
    PF: Future<Output = Result<RemovalPlan>>,
    S: Fn(RemovalPlan) -> SF,
    SF: Future<Output = Result<String>>,
    W: Fn(String) -> WF,
    WF: Future<Output = Result<()>>,
{
    finish_cleanup(
        start_cleanup(selections, rows, kept, plan, start).await,
        wait,
    )
    .await
}

enum CleanupSelection<'a> {
    Revision(&'a wt_board::RemovalRevision),
    Target(&'a wt_board::CleanupTarget),
}

impl CleanupSelection<'_> {
    fn key(&self) -> &str {
        match self {
            Self::Revision(revision) => &revision.key,
            Self::Target(target) => &target.key,
        }
    }

    /// Whether a live row is still the worktree this selection named.
    fn matches_row(&self, row: &WorktreeRecord) -> bool {
        match self {
            Self::Revision(item) => {
                item.key == wt_core::worktree_target_key(&row.target)
                    && item.path == row.target.path
                    && item.branch == row.target.branch
                    && item.head == row.head_sha.as_deref().unwrap_or_default()
            }
            Self::Target(target) => target_matches(row, target),
        }
    }

    fn matches_revision(&self, revision: &wt_lifecycle::RemovalRevision) -> bool {
        match self {
            Self::Revision(expected) => same_revision(revision, expected),
            Self::Target(target) => {
                target.key == revision.key
                    && target.path == revision.path
                    && target.branch == revision.branch
                    && target.head == revision.head
                    && !target.head.is_empty()
            }
        }
    }
}

fn target_matches(row: &WorktreeRecord, target: &wt_board::CleanupTarget) -> bool {
    target.key == wt_core::worktree_target_key(&row.target)
        && target.path == row.target.path
        && target.branch == row.target.branch
        && Some(target.head.as_str()) == row.head_sha.as_deref()
        && !target.head.is_empty()
}

fn same_revision(
    plan: &wt_lifecycle::RemovalRevision,
    expected: &wt_board::RemovalRevision,
) -> bool {
    plan.key == expected.key
        && plan.path == expected.path
        && plan.branch == expected.branch
        && plan.head == expected.head
        && plan.digest == expected.digest
        && plan.hazards == expected.hazards
        && plan.published_base == expected.published_base
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker is started with its command, in the main clone, with the
    /// repository selectors of the process that started it.
    #[cfg(unix)]
    #[test]
    fn a_worker_is_started_with_its_command_and_the_callers_configuration() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dir_path = std::fs::canonicalize(dir.path()).unwrap();
        let (script, seen) = (dir_path.join("wt"), dir_path.join("seen"));
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s|%s|%s|%s|%s' \"$1\" \"$PWD\" \"$HOME\" \"$WT_REPO_CONFIG\" \"$WT_REPO\" > seen.tmp && mv seen.tmp seen\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = dir_path.join("repo.toml");
        spawn_worker(
            &script,
            QUARANTINE_WORKER_COMMAND,
            &dir_path,
            &dir_path,
            &[
                ("WT_REPO_CONFIG", config.to_string_lossy().into_owned()),
                ("WT_REPO", "app".to_owned()),
            ],
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !seen.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let home = dir_path.display();
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap(),
            format!(
                "_delete-removed-checkouts|{home}|{home}|{}|app",
                config.display()
            )
        );
    }
    use wt_app_core::test_support::CommandFixture;

    #[test]
    fn board_confirmation_rejects_head_changes_during_planning() {
        let target = wt_board::CleanupTarget {
            key: "one".into(),
            path: "/worktrees/one".into(),
            branch: "feature/one".into(),
            head: "old-head".into(),
        };
        let mut revision = wt_lifecycle::RemovalRevision {
            key: target.key.clone(),
            path: target.path.clone(),
            branch: target.branch.clone(),
            head: target.head.clone(),
            digest: "current-digest".into(),
            hazards: vec![],
            published_base: None,
        };
        let selected = CleanupSelection::Target(&target);
        assert!(selected.matches_revision(&revision));
        revision.head = "new-head".into();
        assert!(!selected.matches_revision(&revision));
    }

    use wt_app_core::test_support::git_in as git;

    /// Worktree "one" with `origin` added and its HEAD pushed as the base.
    /// Returns the origin path and that base commit.
    async fn with_origin(fixture: &CommandFixture) -> (PathBuf, String) {
        let ctx = &fixture.ctx;
        let origin = fixture.add_empty_origin().await;
        git(ctx, &ctx.cwd, &["push", "origin", "HEAD:refs/heads/main"]).await;
        let base = git(ctx, &ctx.cwd, &["rev-parse", "HEAD"]).await;
        (origin, base)
    }

    /// The dev marker a server leaves for a slug, as if one had run.
    fn seed_dev_marker(ctx: &AppContext, slug: &str, marker: &str) {
        let path = ctx
            .config
            .paths
            .cache_root
            .join(format!("dev/{slug}.state"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, marker).unwrap();
    }

    async fn row_one(ctx: &AppContext) -> WorktreeRecord {
        ctx.repository
            .inventory(&ctx.cancellation)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.target.slug() == "one")
            .unwrap()
    }

    /// Commits "feature work" on worktree "one" and pushes its branch, then
    /// moves the base on and merges that pushed head into it with a merge
    /// commit. Returns the pushed head and the base commit before the merge.
    async fn merged_with_a_merge_commit(fixture: &CommandFixture, base: &str) -> (String, String) {
        let ctx = &fixture.ctx;
        let path = &ctx.cwd;
        let branch = row_one(ctx).await.target.branch;
        std::fs::write(path.join("work.txt"), "merged work\n").unwrap();
        git(ctx, path, &["add", "work.txt"]).await;
        git(ctx, path, &["commit", "-m", "feature work"]).await;
        let pushed = git(ctx, path, &["rev-parse", "HEAD"]).await;
        git(
            ctx,
            path,
            &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        )
        .await;
        git(ctx, path, &["checkout", "-q", "--detach", base]).await;
        std::fs::write(path.join("other.txt"), "base moved\n").unwrap();
        git(ctx, path, &["add", "other.txt"]).await;
        git(ctx, path, &["commit", "-m", "base moves"]).await;
        let moved = git(ctx, path, &["rev-parse", "HEAD"]).await;
        git(ctx, path, &["merge", "--no-ff", "-m", "merge", &pushed]).await;
        git(ctx, path, &["push", "origin", "HEAD:refs/heads/main"]).await;
        git(ctx, path, &["fetch", "-q", "origin"]).await;
        git(ctx, path, &["checkout", "-q", &branch]).await;
        (pushed, moved)
    }

    fn merged_pr(branch: &str, head: &str) -> GithubData {
        let mut data = GithubData::default();
        data.prs.insert(
            branch.to_owned(),
            serde_json::from_value(serde_json::json!({
                "number": 42, "url": "https://example.invalid/pull/42",
                "headRefName": branch, "headRefOid": head,
                "baseRefName": "main", "mergeCommitOid": "f".repeat(40),
                "title": "Feature", "isDraft": false, "state": "MERGED",
                "checks": "pass", "failedChecks": [], "review": "none",
                "reviewRequests": 0, "requestedReviewers": [],
                "comments": [], "unresolvedThreads": 0, "unresolvedThreadsTotal": 0
            }))
            .unwrap(),
        );
        data.covered_branches.insert(branch.to_owned());
        data
    }

    /// A task that needed no code: asserted verified with no commits beyond
    /// its recorded base, it is removed by cleanup without a landing, under
    /// the hazards an unlanded removal has. Commits of its own, another
    /// status or uncommitted files keep it.
    #[tokio::test]
    async fn work_that_ended_with_nothing_to_land_is_cleaned_without_a_landing() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let path = &ctx.cwd;
        let (_origin, base) = with_origin(&fixture).await;
        let anchor = base.clone();
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                Ok(())
            })
            .await
            .unwrap();
        let assert_status = |state: wt_core::WorkState| async move {
            ctx.database
                .call(move |store| {
                    let status = wt_core::WorkStatusRecord::new(state, "2026-10-12T00:00:00Z");
                    let stored = serde_json::from_value(serde_json::to_value(status)?)?;
                    store.set_slug_work_status("one", Some(&stored))?;
                    Ok(())
                })
                .await
                .unwrap();
        };
        let plan = || async {
            let state = ctx
                .database
                .call(|store| Ok(store.read_wt_state()?))
                .await
                .unwrap();
            plan_with_evidence(
                ctx,
                vec![row_one(ctx).await],
                &state,
                &GithubData::default(),
                None,
            )
            .await
            .unwrap()
            .rows
            .remove(0)
        };
        assert_status(wt_core::WorkState::Ready).await;
        assert!(!plan().await.ended);
        assert_status(wt_core::WorkState::Verified).await;
        // A commit of its own is work that has not landed.
        std::fs::write(
            path.join("work.txt"),
            "own work
",
        )
        .unwrap();
        git(ctx, path, &["add", "work.txt"]).await;
        git(ctx, path, &["commit", "-m", "own work"]).await;
        assert!(!plan().await.ended);
        git(ctx, path, &["reset", "-q", "--hard", &base]).await;

        let ended = plan().await;
        assert!(ended.ended && !ended.landed);
        assert!(ended.hazards.is_empty(), "{:?}", ended.hazards);
        let row = row_one(ctx).await;
        let target = wt_board::CleanupTarget {
            key: wt_core::worktree_target_key(&row.target),
            path: row.target.path.clone(),
            branch: row.target.branch.clone(),
            head: base.clone(),
        };
        let github = Confirmed::for_test(GithubData::default());
        std::fs::write(
            path.join("notes.txt"),
            "untracked
",
        )
        .unwrap();
        let refused = cleanup_targets_cached(ctx, std::slice::from_ref(&target), Some(&github))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("uncommitted"), "{refused}");
        std::fs::remove_file(path.join("notes.txt")).unwrap();
        // The plan passes and its removal starts; a unit test has no worker
        // binary to run it, so the removal itself is run in the foreground.
        let started = cleanup_targets_cached(ctx, &[target], Some(&github))
            .await
            .unwrap_err();
        assert!(
            started.to_string().contains("background worker"),
            "{started}"
        );
        // The job keeps it drawn in Landed while it runs, and waives nothing.
        let jobs = crate::commands::_destroy::job_dir(ctx);
        let job = std::fs::read_dir(&jobs)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        let job: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(job).unwrap()).unwrap();
        assert_eq!(job["options"]["ended"], true, "{job}");
        assert_eq!(job["options"]["landed"], false, "{job}");
        let plan = plan().await;
        assert!(plan.ended);
        service(ctx)
            .unwrap()
            .remove_with_revision(
                &plan.row.target,
                wt_lifecycle::RemoveOptions {
                    force: false,
                    delete_branch: true,
                    landed: plan.landed,
                    removed_snapshot: Some(plan.removed_snapshot),
                    require_idle_agents: true,
                    by: None,
                },
                &plan.revision,
                &ctx.cancellation,
            )
            .await
            .unwrap();
        assert!(!path.exists());
        fixture.close().await.unwrap();
    }

    /// The pull request merged from the pushed head; the branch was then
    /// rebased onto the newer base and never pushed. HEAD is a new commit
    /// that no base contains, yet the base holds its patch.
    #[tokio::test]
    async fn a_branch_rebased_after_its_pull_request_merged_is_landed_and_removable() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let path = &ctx.cwd;
        let (_origin, base) = with_origin(&fixture).await;
        let anchor = base.clone();
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                Ok(())
            })
            .await
            .unwrap();
        let (pushed, moved) = merged_with_a_merge_commit(&fixture, &base).await;
        git(ctx, path, &["rebase", "-q", &moved]).await;
        let head = git(ctx, path, &["rev-parse", "HEAD"]).await;
        assert_ne!(head, pushed);
        let tip = git(ctx, path, &["rev-parse", "origin/main"]).await;
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let row = row_one(ctx).await;
        // GitHub names a merged head this store does not have (pushed from
        // another clone), so only what the base holds can prove the landing.
        let github = merged_pr(&row.target.branch, &"e".repeat(40));
        let plan = || async {
            plan_with_evidence(ctx, vec![row_one(ctx).await], &state, &github, None)
                .await
                .unwrap()
                .rows
                .remove(0)
        };

        let landed = plan().await;
        assert!(landed.landed);
        assert!(landed.hazards.is_empty(), "{:?}", landed.hazards);
        assert_eq!(landed.revision.published_base.as_ref().unwrap().1, tip);
        // The base holds the patches, not this rebased HEAD, and the merge
        // commit is not shown to carry all of them: the record names no
        // commit for a stage watch or an owed check to follow early.
        let record = &landed.removed_snapshot.extra;
        assert_eq!(record["gitState"], "merged");
        assert!(!record.contains_key("prMergeCommitOid"));
        assert!(!record.contains_key(wt_store::LANDING_COMMIT_OID));
        assert!(
            row_landings(
                ctx,
                std::slice::from_ref(&row),
                &state,
                Some(&github),
                &PublishedBases::default(),
            )
            .await["one"]
                .base
        );
        // The merge is the proof that the work is this branch's: without
        // it, matching patches alone land nothing.
        let unproven = plan_with_evidence(ctx, vec![row], &state, &GithubData::default(), None)
            .await
            .unwrap();
        assert!(!unproven.rows[0].landed);

        // One commit the base does not hold is work that has not landed.
        std::fs::write(path.join("work.txt"), "after the merge\n").unwrap();
        git(ctx, path, &["commit", "-am", "local only"]).await;
        let advanced = plan().await;
        assert!(!advanced.landed);
        assert!(!advanced.hazards.is_empty());
        git(ctx, path, &["reset", "-q", "--hard", "HEAD~1"]).await;
        assert!(plan().await.landed);

        // A base that reverted the work no longer holds it, though the
        // reverted patch still matches the branch's commit.
        let branch = row_one(ctx).await.target.branch;
        git(ctx, path, &["checkout", "-q", "--detach", "origin/main"]).await;
        git(ctx, path, &["revert", "--no-edit", &pushed]).await;
        git(ctx, path, &["push", "origin", "HEAD:refs/heads/main"]).await;
        git(ctx, path, &["fetch", "-q", "origin"]).await;
        git(ctx, path, &["checkout", "-q", &branch]).await;
        let reverted = plan().await;
        assert!(!reverted.landed);
        assert!(!reverted.hazards.is_empty());
        fixture.close().await.unwrap();
    }

    /// The same rebase, with the merged head at hand: HEAD is a copy of it,
    /// which stays true after the base changes the same file and after it
    /// reverts the work, as it does for a checkout still at the merged head.
    /// Before, merging HEAD into the base had to change nothing, so a later
    /// edit on the base left the row unlanded with "unpushed commits".
    #[tokio::test]
    async fn a_copy_of_the_merged_head_is_landed_whatever_the_base_did_next() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let path = &ctx.cwd;
        let (_origin, base) = with_origin(&fixture).await;
        let anchor = base.clone();
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                Ok(())
            })
            .await
            .unwrap();
        let (pushed, moved) = merged_with_a_merge_commit(&fixture, &base).await;
        git(ctx, path, &["rebase", "-q", &moved]).await;
        let branch = row_one(ctx).await.target.branch;
        // The base edits the file the work added.
        git(ctx, path, &["checkout", "-q", "--detach", "origin/main"]).await;
        std::fs::write(path.join("work.txt"), "edited on the base\n").unwrap();
        git(ctx, path, &["commit", "-am", "base edits the work"]).await;
        git(ctx, path, &["push", "origin", "HEAD:refs/heads/main"]).await;
        git(ctx, path, &["fetch", "-q", "origin"]).await;
        git(ctx, path, &["checkout", "-q", &branch]).await;
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let github = merged_pr(&branch, &pushed);
        let plan = || async {
            plan_with_evidence(ctx, vec![row_one(ctx).await], &state, &github, None)
                .await
                .unwrap()
                .rows
                .remove(0)
        };

        let landed = plan().await;
        assert!(landed.landed);
        assert!(landed.hazards.is_empty(), "{:?}", landed.hazards);
        // The proof is the merge and the pushed branch, not a base tip.
        assert!(landed.revision.published_base.is_none());
        // A watch on the removed worktree follows the merge commit, which
        // used to be recorded only for a pull request merged at this HEAD.
        assert_eq!(
            landed.removed_snapshot.extra["prMergeCommitOid"],
            "f".repeat(40)
        );
        assert!(
            !landed
                .removed_snapshot
                .extra
                .contains_key(wt_core::CHECKS_CLOSED)
        );
        // The record keeps how many of a provider's checks were closed:
        // the mirror forgets a settled pull request with its worktree.
        let mut tracked = state.clone();
        let check = |id: &str, state: &str| serde_json::json!({"id": id, "what": "x", "by": "agent", "holds": false, "state": state});
        tracked["provided"] = serde_json::json!({"source": "relay", "prs": [{
            "pr": 7, "slug": "one", "incarnation": tracked["slugs"]["one"]["createdAt"],
            "tracked": true, "stage": "staging",
            "checks": [check("a", "done"), check("b", "waived"), check("c", "open")],
        }]});
        let kept = plan_with_evidence(ctx, vec![row_one(ctx).await], &tracked, &github, None)
            .await
            .unwrap()
            .rows
            .remove(0);
        assert_eq!(kept.removed_snapshot.extra[wt_core::CHECKS_CLOSED], 2);

        // A follow-up nobody pushed is not a copy of anything.
        std::fs::write(path.join("later.txt"), "later\n").unwrap();
        git(ctx, path, &["add", "later.txt"]).await;
        git(ctx, path, &["commit", "-m", "local only"]).await;
        let advanced = plan().await;
        assert!(!advanced.landed);
        assert!(
            advanced
                .hazards
                .iter()
                .any(|hazard| hazard.contains("unpushed"))
        );
        git(ctx, path, &["reset", "-q", "--hard", "HEAD~1"]).await;

        git(ctx, path, &["checkout", "-q", "--detach", "origin/main"]).await;
        git(ctx, path, &["revert", "--no-edit", "HEAD"]).await;
        git(ctx, path, &["push", "origin", "HEAD:refs/heads/main"]).await;
        git(ctx, path, &["fetch", "-q", "origin"]).await;
        git(ctx, path, &["checkout", "-q", &branch]).await;
        assert!(plan().await.landed);
        fixture.close().await.unwrap();
    }

    /// A command that only prints a landing proves Git ancestry against the
    /// base as last fetched, so it makes no round trip to origin. A write
    /// still asks origin for its tip. Every row of the batch is read.
    #[tokio::test]
    async fn a_printed_landing_is_read_without_asking_origin() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let (origin, base) = with_origin(&fixture).await;
        let anchor = base.clone();
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                Ok(())
            })
            .await
            .unwrap();
        merged_with_a_merge_commit(&fixture, &base).await;
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let rows = ctx.repository.inventory(&ctx.cancellation).await.unwrap();
        let landings = |bases: PublishedBases| {
            let (rows, state) = (&rows, &state);
            async move { row_landings(ctx, rows, state, None, &bases).await }
        };
        let asked = landings(PublishedBases::default()).await;
        assert!(asked["one"].base);
        assert!(asked.contains_key("two") && !asked.contains_key("main"));

        std::fs::rename(&origin, origin.with_extension("gone")).unwrap();
        let printed = landings(PublishedBases::last_fetched()).await;
        assert!(printed["one"].base);
        assert_eq!(printed.len(), asked.len());
        assert!(!landings(PublishedBases::default()).await["one"].base);
        fixture.close().await.unwrap();
    }

    /// A squash merge leaves no ancestry, and a later GitHub read may not
    /// return the merged pull request. The row's own history then proves
    /// the landing, at the HEAD it recorded and nowhere else, and never
    /// against a pull request GitHub returns unmerged.
    #[tokio::test]
    async fn history_proves_a_merged_landing_github_no_longer_returns() {
        use wt_core::{LandedOn, PrChange, WorktreeEventKind};
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let path = &ctx.cwd;
        with_origin(&fixture).await;
        std::fs::write(path.join("work.txt"), "squashed work\n").unwrap();
        git(ctx, path, &["add", "work.txt"]).await;
        git(ctx, path, &["commit", "-m", "feature work"]).await;
        let head = git(ctx, path, &["rev-parse", "HEAD"]).await;
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let row = row_one(ctx).await;
        let landed = |github: Option<GithubData>| {
            let row = row.clone();
            let state = state.clone();
            async move {
                row_landings(
                    ctx,
                    std::slice::from_ref(&row),
                    &state,
                    github.as_ref(),
                    &PublishedBases::default(),
                )
                .await["one"]
                    .base
            }
        };
        assert!(!landed(None).await);
        let record = |event: WorktreeEventKind| async move {
            ctx.database
                .call(move |store| Ok(store.append_worktree_event("one", 1, &event)?))
                .await
                .unwrap();
        };
        record(WorktreeEventKind::Pr {
            number: 42,
            change: PrChange::Merged,
        })
        .await;
        // A landing recorded without its HEAD says nothing of this one.
        record(WorktreeEventKind::Landed {
            on: LandedOn::Base,
            head: None,
            landed_at_ms: None,
        })
        .await;
        assert!(!landed(None).await);
        record(WorktreeEventKind::Landed {
            on: LandedOn::Base,
            head: Some(head.clone()),
            landed_at_ms: None,
        })
        .await;
        assert!(landed(None).await);
        // A read that covers the branch and returns no pull request is
        // silent, not a contradiction.
        let mut silent = GithubData::default();
        silent.covered_branches.insert(row.target.branch.clone());
        assert!(landed(Some(silent)).await);
        // GitHub's own answer that the pull request is open wins.
        let mut open = merged_pr(&row.target.branch, &head);
        open.prs.get_mut(&row.target.branch).unwrap().state = "OPEN".into();
        assert!(!landed(Some(open)).await);
        // Removal never takes this proof.
        let plan = plan_with_evidence(ctx, vec![row.clone()], &state, &GithubData::default(), None)
            .await
            .unwrap();
        assert!(!plan.rows[0].landed);
        // Work past the recorded HEAD has not landed.
        std::fs::write(path.join("work.txt"), "after the merge\n").unwrap();
        git(ctx, path, &["commit", "-am", "local only"]).await;
        assert!(!landed(None).await);
        fixture.close().await.unwrap();
    }

    /// A worktree adopted from an existing branch before adoption recorded
    /// an anchor has no fork-base record. Its merged HEAD still lands, and
    /// a branch with nothing of its own still does not.
    #[tokio::test]
    async fn a_worktree_without_a_fork_anchor_lands_by_what_the_base_holds() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let (_origin, base) = with_origin(&fixture).await;
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(state["slugs"]["one"]["baseSha"].is_null());
        let landed = || async {
            plan_with_facts(ctx, vec![row_one(ctx).await], &state, None, None)
                .await
                .unwrap()
                .rows[0]
                .landed
        };
        // HEAD is the base tip itself: a snapshot, not work that landed.
        assert!(!landed().await);
        let unlanded = plan_with_facts(ctx, vec![row_one(ctx).await], &state, None, None)
            .await
            .unwrap();
        assert!(
            !unlanded.rows[0]
                .removed_snapshot
                .extra
                .contains_key(wt_store::LANDING_COMMIT_OID)
        );
        let (pushed, _) = merged_with_a_merge_commit(&fixture, &base).await;
        assert!(landed().await);
        // No pull request names a merge commit here. The base contains the
        // head itself, so that is the commit the removal record keeps for a
        // watch that follows the removed worktree to a stage.
        let plan = plan_with_facts(ctx, vec![row_one(ctx).await], &state, None, None)
            .await
            .unwrap();
        let record = &plan.rows[0].removed_snapshot.extra;
        assert_eq!(record["gitState"], "merged");
        assert_eq!(record[wt_store::LANDING_COMMIT_OID], pushed);
        assert!(!record.contains_key("prMergeCommitOid"));
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn removal_landing_requires_the_current_published_base() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let path = &ctx.cwd;
        let origin = fixture.add_empty_origin().await;
        let base = git(ctx, path, &["rev-parse", "HEAD"]).await;
        let anchor = base.clone();
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                Ok(())
            })
            .await
            .unwrap();
        std::fs::write(path.join("work.txt"), "unpublished branch work\n").unwrap();
        git(ctx, path, &["add", "work.txt"]).await;
        git(ctx, path, &["commit", "-m", "feature work"]).await;
        let head = git(ctx, path, &["rev-parse", "HEAD"]).await;
        git(ctx, path, &["push", "origin", "HEAD:refs/heads/main"]).await;
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let row = ctx
            .repository
            .inventory(&ctx.cancellation)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.target.slug() == "one")
            .unwrap();
        let plan = plan_with_facts(ctx, vec![row.clone()], &state, None, None)
            .await
            .unwrap();
        // Only a local-ancestry landing carries a published-base witness.
        assert!(plan.rows[0].revision.published_base.is_some());
        assert!(plan.rows[0].hazards.is_empty());
        assert!(wt_store::is_merged_removal(&plan.rows[0].removed_snapshot));
        // Detached workers deserialize this revision after the planning process
        // exits. Do not reduce the published-base witness to a `landed` bool.
        let delayed: wt_lifecycle::RemovalRevision =
            serde_json::from_slice(&serde_json::to_vec(&plan.rows[0].revision).unwrap()).unwrap();
        assert_eq!(delayed.published_base.as_ref().unwrap().1, head);

        // A linked checkout can override origin independently. Its alternate
        // remote retaining the commit must not validate the main clone's proof.
        let alternate = fixture._root.path().join("alternate-origin.git");
        git(
            ctx,
            path,
            &[
                "clone",
                "--bare",
                origin.to_str().unwrap(),
                alternate.to_str().unwrap(),
            ],
        )
        .await;
        git(ctx, path, &["config", "extensions.worktreeConfig", "true"]).await;
        git(
            ctx,
            path,
            &[
                "config",
                "--worktree",
                &format!("url.{}.insteadOf", alternate.display()),
                origin.to_str().unwrap(),
            ],
        )
        .await;

        // Simulate a remote force-push without updating this checkout's cached
        // origin/main. The old cache still contains HEAD, but origin does not.
        git(ctx, &origin, &["update-ref", "refs/heads/main", &base]).await;
        assert_eq!(git(ctx, path, &["rev-parse", "origin/main"]).await, head);
        assert_eq!(
            git(ctx, path, &["ls-remote", "origin", "refs/heads/main"]).await,
            format!("{head}\trefs/heads/main")
        );
        assert_eq!(
            git(
                ctx,
                &ctx.config.paths.main_clone,
                &["ls-remote", "origin", "refs/heads/main"]
            )
            .await,
            format!("{base}\trefs/heads/main")
        );
        let refused = service(ctx)
            .unwrap()
            .remove_with_revision(
                &row.target,
                wt_lifecycle::RemoveOptions {
                    landed: true,
                    delete_branch: true,
                    ..Default::default()
                },
                &delayed,
                &ctx.cancellation,
            )
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("published base changed"),
            "{refused}"
        );
        assert!(path.exists());
        assert_eq!(
            git(ctx, path, &["rev-parse", "refs/heads/feature/one"]).await,
            head
        );
        let plan = plan_with_facts(ctx, vec![row.clone()], &state, None, None)
            .await
            .unwrap();
        assert!(!plan.rows[0].landed);
        assert!(
            plan.rows[0]
                .hazards
                .iter()
                .any(|hazard| hazard.contains("unpushed"))
        );
        let mut github = GithubData::default();
        github.prs.insert(
            row.target.branch.clone(),
            serde_json::from_value(serde_json::json!({
                "number": 42, "url": "https://example.invalid/pull/42",
                "headRefName": row.target.branch, "headRefOid": base,
                "baseRefName": "main", "mergeCommitOid": base,
                "title": "Previous work", "isDraft": false, "state": "MERGED",
                "checks": "pass", "failedChecks": [], "review": "none",
                "reviewRequests": 0, "requestedReviewers": [],
                "comments": [], "unresolvedThreads": 0, "unresolvedThreadsTotal": 0
            }))
            .unwrap(),
        );
        let reused = plan_cached(
            ctx,
            vec![row.clone()],
            Some(&Confirmed::for_test(github.clone())),
        )
        .await
        .unwrap();
        assert!(!reused.rows[0].landed);
        let history = &reused.rows[0].removed_snapshot;
        assert_eq!(history.extra["landedOnAtRemoval"], "unlanded");
        assert_eq!(history.extra["prState"], "MERGED");
        assert!(!history.extra.contains_key("prMergeCommitOid"));
        assert!(!wt_store::is_merged_removal(history));

        // Cached merge evidence for this exact HEAD is enough. An unavailable
        // origin must not trigger another network read for the merged PR.
        github.prs.get_mut(&row.target.branch).unwrap().head_ref_oid = Some(head.clone());
        git(
            ctx,
            path,
            &["remote", "set-url", "origin", "/missing-wt-origin"],
        )
        .await;
        let cached = plan_cached(
            ctx,
            vec![row.clone()],
            Some(&Confirmed::for_test(github.clone())),
        )
        .await
        .unwrap();
        assert!(cached.rows[0].landed);
        assert!(cached.rows[0].revision.published_base.is_none());
        assert!(cached.warning.is_none());
        assert!(cached.rows[0].hazards.is_empty());
        // The same merged PR, while GitHub is still loading or only restored
        // from the cache, is no evidence at all: nothing lands through it.
        let loading = plan_cached(ctx, vec![row.clone()], None).await.unwrap();
        assert!(!loading.rows[0].landed);
        assert!(!loading.rows[0].hazards.is_empty());
        assert!(
            !loading.rows[0]
                .removed_snapshot
                .extra
                .contains_key("prNumber")
        );
        assert!(!wt_store::is_merged_removal(
            &loading.rows[0].removed_snapshot
        ));
        let target = wt_board::CleanupTarget {
            key: wt_core::worktree_target_key(&row.target),
            path: row.target.path.clone(),
            branch: row.target.branch.clone(),
            head: head.clone(),
        };
        std::fs::write(path.join("work.txt"), "new uncommitted work\n").unwrap();
        let dirty = plan_cached(
            ctx,
            vec![row.clone()],
            Some(&Confirmed::for_test(github.clone())),
        )
        .await
        .unwrap();
        assert!(dirty.rows[0].landed);
        assert!(!dirty.rows[0].hazards.is_empty());
        let refused = cleanup_targets_cached(
            ctx,
            std::slice::from_ref(&target),
            Some(&Confirmed::for_test(github.clone())),
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("uncommitted"), "{refused}");
        assert!(path.exists());
        std::fs::write(path.join("work.txt"), "unpublished branch work\n").unwrap();
        ctx.database
            .call(|store| {
                let mut status = wt_core::WorkStatusRecord::new(
                    wt_core::WorkState::Ready,
                    "2026-10-12T00:00:00Z",
                );
                status.verify_after_merge = Some("Check the deployed result".into());
                let stored = serde_json::from_value(serde_json::to_value(status)?)?;
                store.set_slug_work_status("one", Some(&stored))?;
                Ok(())
            })
            .await
            .unwrap();
        let refused = cleanup_targets_cached(
            ctx,
            std::slice::from_ref(&target),
            Some(&Confirmed::for_test(github.clone())),
        )
        .await
        .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("still owes: check: Check the deployed result"),
            "{refused}"
        );
        ctx.database
            .call(|store| {
                store.set_slug_work_status("one", None)?;
                Ok(())
            })
            .await
            .unwrap();
        for changed in [
            wt_board::CleanupTarget {
                head: base.clone(),
                ..target.clone()
            },
            wt_board::CleanupTarget {
                path: "/different-checkout".into(),
                ..target.clone()
            },
            wt_board::CleanupTarget {
                branch: "different-branch".into(),
                ..target.clone()
            },
        ] {
            let refused =
                cleanup_targets_cached(ctx, &[changed], Some(&Confirmed::for_test(github.clone())))
                    .await
                    .unwrap_err();
            assert!(
                refused.to_string().contains("identity changed"),
                "{refused}"
            );
            assert!(path.exists());
        }
        git(
            ctx,
            path,
            &["remote", "set-url", "origin", origin.to_str().unwrap()],
        )
        .await;

        // Neither a deleted remote base nor a matching local main is a proof.
        git(ctx, &origin, &["update-ref", "-d", "refs/heads/main"]).await;
        let plan = plan_with_facts(ctx, vec![row.clone()], &state, None, None)
            .await
            .unwrap();
        assert!(!plan.rows[0].landed);
        assert!(plan.warning.is_some());
        let refused = cleanup_targets_cached(ctx, &[target], None)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("unpushed"), "{refused}");
        assert!(path.exists());
        git(ctx, path, &["update-ref", "-d", "refs/remotes/origin/main"]).await;
        git(ctx, path, &["update-ref", "refs/heads/main", &head]).await;
        let plan = plan_with_facts(ctx, vec![row], &state, None, None)
            .await
            .unwrap();
        assert!(!plan.rows[0].landed);
        fixture.close().await.unwrap();
    }

    /// The facts pass reruns on every board change for every landed checkout
    /// awaiting cleanup, so it must not read file contents: an unreadable
    /// untracked file is a hazard there, never a failed read.
    #[cfg(unix)]
    #[tokio::test]
    async fn automation_facts_judge_landed_checkouts_without_reading_contents() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let path = &ctx.cwd;
        fixture.add_empty_origin().await;
        let base = git(ctx, path, &["rev-parse", "HEAD"]).await;
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&base))))?;
                Ok(())
            })
            .await
            .unwrap();
        std::fs::write(path.join("work.txt"), "landed work\n").unwrap();
        git(ctx, path, &["add", "work.txt"]).await;
        git(ctx, path, &["commit", "-m", "feature work"]).await;
        git(ctx, path, &["push", "origin", "HEAD:refs/heads/main"]).await;
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let row = ctx
            .repository
            .inventory(&ctx.cancellation)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.target.slug() == "one")
            .unwrap();
        let facts = || async {
            let evidence = plan_automation_facts(ctx, vec![row.clone()], &state, None)
                .await
                .unwrap();
            assert!(evidence.row_errors.is_empty(), "{:?}", evidence.row_errors);
            evidence.rows["one"].clean_candidate
        };
        assert!(facts().await);
        assert!(facts().await);

        let secret = path.join("secret.bin");
        std::fs::write(&secret, "untracked").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(!facts().await);
        std::fs::remove_file(&secret).unwrap();
        assert!(facts().await);

        std::fs::write(path.join("work.txt"), "edited\n").unwrap();
        assert!(!facts().await);
        git(ctx, path, &["add", "work.txt"]).await;
        assert!(!facts().await);
        // A commit beyond the published base is no longer landed at all.
        git(ctx, path, &["commit", "-m", "local only"]).await;
        assert!(!facts().await);
        git(ctx, path, &["reset", "--hard", "HEAD~1"]).await;
        assert!(facts().await);
        fixture.close().await.unwrap();
    }

    /// Deploy proof is read only for the stage of the check a landed row
    /// owes, and only where that stage has a probe.
    #[tokio::test]
    async fn automation_facts_wait_for_a_probed_stage_to_run_the_landing() {
        let mut fixture = CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .environments
            .staging = Some(wt_config::EnvironmentConfig {
            deployed: vec!["unused".into()],
            ..Default::default()
        });
        let ctx = &fixture.ctx;
        let path = &ctx.cwd;
        fixture.add_empty_origin().await;
        let base = git(ctx, path, &["rev-parse", "HEAD"]).await;
        let anchor = base.clone();
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                Ok(())
            })
            .await
            .unwrap();
        std::fs::write(path.join("work.txt"), "landed work\n").unwrap();
        git(ctx, path, &["add", "work.txt"]).await;
        git(ctx, path, &["commit", "-m", "feature work"]).await;
        git(ctx, path, &["push", "origin", "HEAD:refs/heads/main"]).await;
        let head = git(ctx, path, &["rev-parse", "HEAD"]).await;
        let row = ctx
            .repository
            .inventory(&ctx.cancellation)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.target.slug() == "one")
            .unwrap();
        let stored = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let owe = |stage: Option<wt_core::VerifyStage>| {
            let mut work =
                wt_core::WorkStatusRecord::new(wt_core::WorkState::Ready, "2026-01-01T00:00:00Z");
            work.verify_after_merge = stage.map(|_| "check it".to_owned());
            work.verify_in = stage;
            let mut state = stored.clone();
            state["slugs"]["one"]["work"] = serde_json::to_value(work).unwrap();
            state
        };
        let deploys = |state: serde_json::Value| {
            let row = row.clone();
            async move {
                let evidence = plan_automation_facts(ctx, vec![row], &state, None)
                    .await
                    .unwrap();
                assert!(evidence.row_errors.is_empty(), "{:?}", evidence.row_errors);
                assert_eq!(evidence.rows["one"].local_merged, Some(true));
                evidence.rows["one"].deploys
            }
        };
        let staging = |deployed| wt_core::StageDeploys {
            staging: Some(deployed),
            production: None,
        };
        let main = &ctx.config.paths.main_clone;
        let record = |oid: String| async move {
            wt_vcs::record_deployed(
                &ctx.processes,
                main,
                wt_core::VerifyStage::Staging,
                &oid,
                &ctx.cancellation,
            )
            .await
            .unwrap();
        };
        // Nothing owed, so nothing is looked up: a probed stage then reads
        // not deployed, never as a stage without a probe.
        let state = owe(None);
        assert_eq!(deploys(state).await, staging(false));
        // Owed in staging, and the probe has reported nothing yet.
        let state = owe(Some(wt_core::VerifyStage::Staging));
        assert_eq!(deploys(state.clone()).await, staging(false));
        record(base).await;
        assert_eq!(deploys(state.clone()).await, staging(false));
        record(head).await;
        assert_eq!(deploys(state).await, staging(true));
        // A production check on a stage with no probe keeps the Git landing.
        let state = owe(Some(wt_core::VerifyStage::Production));
        assert_eq!(deploys(state).await.production, None);
        fixture.close().await.unwrap();
    }

    /// A checkout that cannot be read used to fail the whole cleanup before
    /// any row was judged. Each row now stands or falls alone.
    #[tokio::test]
    async fn a_row_that_cannot_be_planned_keeps_only_itself() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let targets: Vec<wt_board::CleanupTarget> = ctx
            .repository
            .inventory(&ctx.cancellation)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| !row.is_main)
            .map(|row| wt_board::CleanupTarget {
                key: wt_core::worktree_target_key(&row.target),
                path: row.target.path.clone(),
                branch: row.target.branch.clone(),
                head: row.head_sha.clone().unwrap(),
            })
            .collect();
        assert_eq!(targets.len(), 2);
        let broken = Path::new(&targets[1].path);
        std::fs::write(broken.join(".git"), "gitdir: /nonexistent/gitdir\n").unwrap();

        let refused = cleanup_targets_cached(ctx, &targets, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.starts_with("Removed 0 worktrees; kept "),
            "{refused}"
        );
        // The readable row was judged on its own evidence, in the order asked.
        let (first, second) = refused.split_once("; two: ").expect(&refused);
        assert!(
            first.contains("one: landing no longer proven") && !first.contains("git exited"),
            "{refused}"
        );
        assert!(second.contains("git exited with status 128"), "{refused}");
        assert!(!second.contains("no longer present"), "{refused}");
        assert!(Path::new(&targets[0].path).exists() && broken.exists());
        fixture.close().await.unwrap();
    }

    fn fake_row(template: &WorktreeRecord, slug: &str) -> WorktreeRecord {
        let mut row = template.clone();
        row.target = wt_core::local_worktree_target(
            slug,
            format!("feature/{slug}"),
            format!("/fixture/{slug}"),
        );
        row.head_sha = Some(format!("head-{slug}"));
        row
    }

    fn fake_plan(row: WorktreeRecord) -> RemovalPlan {
        RemovalPlan {
            landed: true,
            ended: false,
            hazards: Vec::new(),
            branch_note: None,
            revision: wt_lifecycle::RemovalRevision {
                key: wt_core::worktree_target_key(&row.target),
                path: row.target.path.clone(),
                branch: row.target.branch.clone(),
                head: row.head_sha.clone().unwrap(),
                digest: "digest".into(),
                hazards: Vec::new(),
                published_base: None,
            },
            removed_snapshot: wt_store::RemovedWorktree {
                slug: row.target.slug().to_owned(),
                branch: row.target.branch.clone(),
                removed_at: String::new(),
                work: None,
                automations_paused: None,
                extra: Default::default(),
            },
            row,
        }
    }

    /// The cleanup pipeline with its Git and its workers replaced: row `b`
    /// cannot finish planning until the removal of `a` has started, `c`
    /// fails to plan, `d` moved since it was confirmed, and `e` was never
    /// confirmed at all.
    #[tokio::test]
    async fn a_cleanup_starts_each_removal_as_its_plan_passes_and_touches_only_what_was_confirmed()
    {
        let fixture = CommandFixture::new().await.unwrap();
        let template = row_one(&fixture.ctx).await;
        let live: Vec<WorktreeRecord> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|slug| fake_row(&template, slug))
            .collect();
        let target = |row: &WorktreeRecord| wt_board::CleanupTarget {
            key: wt_core::worktree_target_key(&row.target),
            path: row.target.path.clone(),
            branch: row.target.branch.clone(),
            head: row.head_sha.clone().unwrap(),
        };
        let mut confirmed: Vec<wt_board::CleanupTarget> = live[..4].iter().map(target).collect();
        confirmed[3].head = "an-older-head".into();
        confirmed.push(wt_board::CleanupTarget {
            key: "gone".into(),
            path: "/fixture/gone".into(),
            branch: "feature/gone".into(),
            head: "head-gone".into(),
        });
        let selections: Vec<_> = confirmed.iter().map(CleanupSelection::Target).collect();
        let (rows, kept) = select_rows(live, &selections);
        assert_eq!(
            rows.iter()
                .map(|(_, row)| row.target.slug())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );

        let a_started = tokio::sync::Notify::new();
        let planned = std::sync::Mutex::new(Vec::new());
        let started = std::sync::Mutex::new(Vec::new());
        let (a_started, planned, started) = (&a_started, &planned, &started);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_cleanup(
                &selections,
                rows,
                kept,
                |row| async move {
                    let slug = row.target.slug().to_owned();
                    planned.lock().unwrap().push(slug.clone());
                    match slug.as_str() {
                        // Still being planned until a removal is under way.
                        "b" => a_started.notified().await,
                        "c" => anyhow::bail!("cannot read the checkout"),
                        _ => {}
                    }
                    Ok(fake_plan(row))
                },
                |plan| async move {
                    let slug = plan.row.target.slug().to_owned();
                    started.lock().unwrap().push(slug.clone());
                    if slug == "a" {
                        a_started.notify_one();
                    }
                    Ok(format!("job-{slug}"))
                },
                |job| async move {
                    assert!(job == "job-a" || job == "job-b", "{job}");
                    Ok(())
                },
            ),
        )
        .await
        .expect("a removal starts without waiting for the other rows' plans")
        .unwrap_err()
        .to_string();

        assert_eq!(*started.lock().unwrap(), ["a", "b"]);
        let mut planned = planned.lock().unwrap().clone();
        planned.sort();
        assert_eq!(planned, ["a", "b", "c"]);
        assert_eq!(
            outcome,
            "Removed 2 worktrees; kept c: cannot read the checkout; \
             d: no longer present or identity changed; \
             gone: no longer present or identity changed"
        );
        fixture.close().await.unwrap();
    }

    /// The dev server's `stop_command` can stop succeeding for an old
    /// checkout. That keeps the worktree from every removal that does not
    /// force, with the reason, and from none that does.
    #[tokio::test]
    async fn a_failing_dev_stop_command_refuses_removal_unless_it_is_forced() {
        let mut fixture = CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config).dev_server =
            Some(wt_config::DevServerConfig {
                command: "true".into(),
                stop_command: Some(
                    "echo tearing down; echo 'the database volume is gone' >&2; exit 1".into(),
                ),
                ..Default::default()
            });
        let ctx = &fixture.ctx;
        let row = row_one(ctx).await;
        seed_dev_marker(ctx, "one", "stopped");
        let lifecycle = service(ctx).unwrap();
        let path = Path::new(&row.target.path);
        let refusal = |error: wt_lifecycle::LifecycleError| {
            let text = error.to_string();
            assert!(text.contains("stop_command failed"), "{text}");
            assert!(text.contains("the database volume is gone"), "{text}");
            assert!(text.contains("nothing was removed"), "{text}");
            assert!(text.contains("wt rm one --force"), "{text}");
        };

        // Cleanup of a landed row never forces.
        let cleaned = lifecycle
            .cleanup(
                &[wt_lifecycle::CleanupCandidate {
                    target: row.target.clone(),
                    landed: true,
                }],
                &ctx.cancellation,
            )
            .await;
        refusal(cleaned.into_iter().next().unwrap().unwrap_err());
        assert!(path.exists());

        refusal(
            lifecycle
                .remove(
                    &row.target,
                    wt_lifecycle::RemoveOptions::default(),
                    &ctx.cancellation,
                )
                .await
                .unwrap_err(),
        );
        assert!(path.exists());

        let forced = lifecycle
            .remove(
                &row.target,
                wt_lifecycle::RemoveOptions {
                    force: true,
                    ..Default::default()
                },
                &ctx.cancellation,
            )
            .await
            .unwrap();
        assert!(forced.removed && !path.exists());
        assert!(
            forced.warnings.iter().any(|warning| {
                warning.contains("stop_command failed")
                    && warning.contains("the database volume is gone")
                    && warning.contains("may be left")
            }),
            "{:?}",
            forced.warnings
        );
        fixture.close().await.unwrap();
    }

    /// A worktree whose dev server never ran has nothing for the stop hook
    /// to release, so a hook that cannot work for an old checkout does not
    /// hold it.
    #[tokio::test]
    async fn a_worktree_whose_dev_server_never_ran_is_removed_without_its_stop_command() {
        let mut fixture = CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config).dev_server =
            Some(wt_config::DevServerConfig {
                command: "true".into(),
                stop_command: Some("touch ../stop-hook-ran; exit 1".into()),
                ..Default::default()
            });
        let ctx = &fixture.ctx;
        let row = row_one(ctx).await;
        let path = Path::new(&row.target.path);
        let ran = path.parent().unwrap().join("stop-hook-ran");
        let removed = service(ctx)
            .unwrap()
            .remove(
                &row.target,
                wt_lifecycle::RemoveOptions::default(),
                &ctx.cancellation,
            )
            .await
            .unwrap();
        assert!(removed.removed && !path.exists());
        assert!(
            !ran.exists(),
            "the stop hook ran for a server that never did"
        );
        fixture.close().await.unwrap();
    }

    /// Cleanup's agent check runs where the agents are, under the
    /// removal's lock, before any session is stopped: a delivery holding
    /// the worktree's checkout gate keeps it. Once nothing is at work
    /// the same cleanup removes it.
    #[tokio::test]
    async fn cleanup_is_refused_while_a_message_is_delivered_to_its_agent() {
        let mut fixture = CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-cleanup-idle-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let ctx = &fixture.ctx;
        let row = row_one(ctx).await;
        let path = Path::new(&row.target.path);
        let cleanup = || wt_lifecycle::RemoveOptions {
            require_idle_agents: true,
            ..Default::default()
        };
        let sending = wt_harness::locks::CheckoutGate::enter(
            &ctx.config.paths.cache_root.join("locks"),
            "one",
        )
        .unwrap()
        .unwrap();
        let refused = service(ctx)
            .unwrap()
            .remove(&row.target, cleanup(), &ctx.cancellation)
            .await
            .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("one: a delivery or action start is in progress"),
            "{refused}"
        );
        assert!(path.exists());
        drop(sending);
        let removed = service(ctx)
            .unwrap()
            .remove(&row.target, cleanup(), &ctx.cancellation)
            .await
            .unwrap();
        assert!(removed.removed && !path.exists());
        fixture.close().await.unwrap();
    }

    /// The stop hook runs at removal until one has succeeded since the
    /// server last ran: a server stopped without it (or whose hook failed)
    /// may have left containers up, and one released by `wt dev stop` has
    /// not.
    #[tokio::test]
    async fn removal_runs_the_stop_command_until_one_has_released_the_server() {
        let mut fixture = CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config).dev_server =
            Some(wt_config::DevServerConfig {
                command: "true".into(),
                stop_command: Some(
                    "echo ran >> ../stop-hook-runs; test ! -e ../stop-hook-fails".into(),
                ),
                ..Default::default()
            });
        let ctx = &fixture.ctx;
        let row = row_one(ctx).await;
        let path = Path::new(&row.target.path);
        let parent = path.parent().unwrap();
        let runs = || {
            std::fs::read_to_string(parent.join("stop-hook-runs"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        let marker = ctx.config.paths.cache_root.join("dev/one.state");
        seed_dev_marker(ctx, "one", "stopped");
        std::fs::write(parent.join("stop-hook-fails"), "").unwrap();
        let lifecycle = service(ctx).unwrap();

        let refused = lifecycle
            .remove(
                &row.target,
                wt_lifecycle::RemoveOptions::default(),
                &ctx.cancellation,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("wt rm one --force"), "{refused}");
        assert_eq!(runs(), 1);
        assert!(path.exists());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "stopped");

        std::fs::remove_file(parent.join("stop-hook-fails")).unwrap();
        wt_app_core::dev::service(ctx)
            .unwrap()
            .stop(&wt_dev::DevWorktree::from(&row), &ctx.cancellation)
            .await
            .unwrap();
        assert_eq!(runs(), 2);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "released");

        std::fs::write(parent.join("stop-hook-fails"), "").unwrap();
        let removed = lifecycle
            .remove(
                &row.target,
                wt_lifecycle::RemoveOptions::default(),
                &ctx.cancellation,
            )
            .await
            .unwrap();
        assert!(removed.removed && !path.exists());
        assert_eq!(
            runs(),
            2,
            "the stop hook ran again after it had released the server"
        );
        fixture.close().await.unwrap();
    }

    /// A stop with no hook configured released nothing, so a hook the
    /// project adds later still runs when that worktree is removed.
    #[tokio::test]
    async fn a_stop_without_a_hook_leaves_a_later_hook_to_run_at_removal() {
        let mut fixture = CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config).dev_server =
            Some(wt_config::DevServerConfig {
                command: "true".into(),
                ..Default::default()
            });
        let row = row_one(&fixture.ctx).await;
        seed_dev_marker(&fixture.ctx, "one", "running");
        wt_app_core::dev::service(&fixture.ctx)
            .unwrap()
            .stop(&wt_dev::DevWorktree::from(&row), &fixture.ctx.cancellation)
            .await
            .unwrap();
        let marker = fixture.ctx.config.paths.cache_root.join("dev/one.state");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "stopped");

        std::sync::Arc::make_mut(&mut fixture.ctx.config).dev_server =
            Some(wt_config::DevServerConfig {
                command: "true".into(),
                stop_command: Some("touch ../stop-hook-ran".into()),
                ..Default::default()
            });
        let ctx = &fixture.ctx;
        let path = Path::new(&row.target.path);
        let removed = service(ctx)
            .unwrap()
            .remove(
                &row.target,
                wt_lifecycle::RemoveOptions::default(),
                &ctx.cancellation,
            )
            .await
            .unwrap();
        assert!(removed.removed && !path.exists());
        assert!(path.parent().unwrap().join("stop-hook-ran").exists());
        fixture.close().await.unwrap();
    }

    /// A start that timed out waiting for its worker to take the worktree
    /// does not know whether that worker will still remove the row. The
    /// cleanup must say so, not report the row as kept.
    /// Rows kept only because their agent was busy are a cleanup to retry,
    /// typed so automations do not read them as a failure; any other kept
    /// row makes it a plain failure again.
    #[tokio::test]
    async fn a_cleanup_kept_only_for_busy_agents_says_so() {
        let fixture = CommandFixture::new().await.unwrap();
        let template = row_one(&fixture.ctx).await;
        let live: Vec<WorktreeRecord> = ["a", "b", "c"]
            .iter()
            .map(|slug| fake_row(&template, slug))
            .collect();
        let confirmed: Vec<wt_board::CleanupTarget> = live
            .iter()
            .map(|row| wt_board::CleanupTarget {
                key: wt_core::worktree_target_key(&row.target),
                path: row.target.path.clone(),
                branch: row.target.branch.clone(),
                head: row.head_sha.clone().unwrap(),
            })
            .collect();
        let busy = |slug: &str| {
            anyhow::Error::from(crate::commands::_destroy::AgentNotIdle(format!(
                "{slug}: its agent is not idle (working)"
            )))
        };
        let cleanup = |failing: &'static str| {
            let selections: Vec<_> = confirmed[..2]
                .iter()
                .map(CleanupSelection::Target)
                .collect();
            let live = live.clone();
            async move {
                let (rows, kept) = select_rows(live, &selections);
                run_cleanup(
                    &selections,
                    rows,
                    kept,
                    |row| async move { Ok(fake_plan(row)) },
                    |plan| async move {
                        let slug = plan.row.target.slug().to_owned();
                        // Refused while its start waited on the worker.
                        if slug == "a" {
                            return Err(busy("a"));
                        }
                        Ok(format!("job-{slug}"))
                    },
                    |job| async move {
                        match failing {
                            "busy" => Err(busy(&job)),
                            _ => anyhow::bail!("{job}: 1 unpushed commit"),
                        }
                    },
                )
                .await
                .unwrap_err()
            }
        };
        let error = cleanup("busy").await;
        assert!(
            error
                .downcast_ref::<crate::commands::_destroy::AgentNotIdle>()
                .is_some(),
            "{error:#}"
        );
        let error = cleanup("other").await;
        assert!(
            error
                .downcast_ref::<crate::commands::_destroy::AgentNotIdle>()
                .is_none(),
            "{error:#}"
        );
        assert!(error.to_string().contains("1 unpushed commit"), "{error:#}");
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_start_that_cannot_tell_makes_the_whole_cleanup_uncertain() {
        let fixture = CommandFixture::new().await.unwrap();
        let template = row_one(&fixture.ctx).await;
        let live: Vec<WorktreeRecord> = ["a", "b"]
            .iter()
            .map(|slug| fake_row(&template, slug))
            .collect();
        let confirmed: Vec<wt_board::CleanupTarget> = live
            .iter()
            .map(|row| wt_board::CleanupTarget {
                key: wt_core::worktree_target_key(&row.target),
                path: row.target.path.clone(),
                branch: row.target.branch.clone(),
                head: row.head_sha.clone().unwrap(),
            })
            .collect();
        let selections: Vec<_> = confirmed.iter().map(CleanupSelection::Target).collect();
        let (rows, kept) = select_rows(live, &selections);
        let error = run_cleanup(
            &selections,
            rows,
            kept,
            |row| async move { Ok(fake_plan(row)) },
            |plan| async move {
                if plan.row.target.slug() == "b" {
                    return Err(crate::commands::_destroy::RemovalUncertain(
                        "removal job did not report holding the worktree".into(),
                    )
                    .into());
                }
                Ok("job-a".to_owned())
            },
            |_| async { Ok(()) },
        )
        .await
        .unwrap_err();
        let uncertain = error
            .downcast_ref::<crate::commands::_destroy::RemovalUncertain>()
            .expect("the cleanup reports that it cannot tell");
        assert_eq!(
            uncertain.0,
            "Removed 1 worktree; unresolved: b: removal job did not report holding the worktree"
        );
        fixture.close().await.unwrap();
    }

    /// With the checkout gone the stop hook has nowhere to run. It is
    /// skipped like the destroy command, so the row is not kept for a hook
    /// that cannot start.
    #[tokio::test]
    async fn a_missing_checkout_is_removed_without_running_the_dev_stop_command() {
        let mut fixture = CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config).dev_server =
            Some(wt_config::DevServerConfig {
                command: "true".into(),
                stop_command: Some("touch ../stop-hook-ran; exit 1".into()),
                ..Default::default()
            });
        let ctx = &fixture.ctx;
        let path = ctx.cwd.clone();
        std::fs::remove_dir_all(&path).unwrap();
        let row = ctx
            .repository
            .inventory(&ctx.cancellation)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.target.slug() == "one")
            .unwrap();
        assert!(wt_lifecycle::checkout_missing(&row).await);
        let removed = service(ctx)
            .unwrap()
            .remove(
                &row.target,
                wt_lifecycle::RemoveOptions {
                    force: true,
                    ..Default::default()
                },
                &ctx.cancellation,
            )
            .await
            .unwrap();
        assert!(removed.removed);
        assert!(
            removed
                .warnings
                .iter()
                .any(|warning| warning.contains("skipped the dev server's stop_command")),
            "{:?}",
            removed.warnings
        );
        // Nothing listens from a directory that does not exist: no warning
        // about failing to look there.
        assert!(
            !removed
                .warnings
                .iter()
                .any(|warning| warning.contains("reap listeners")),
            "{:?}",
            removed.warnings
        );
        assert!(!path.parent().unwrap().join("stop-hook-ran").exists());
        assert!(
            !ctx.repository
                .inventory(&ctx.cancellation)
                .await
                .unwrap()
                .iter()
                .any(|row| row.target.slug() == "one")
        );
        fixture.close().await.unwrap();
    }

    /// What the controller waits for: every row decided, and nothing waited
    /// for yet. A removal still in teardown does not hold the start half.
    #[tokio::test]
    async fn a_cleanup_reports_its_starts_before_it_waits_for_any_removal() {
        let fixture = CommandFixture::new().await.unwrap();
        let template = row_one(&fixture.ctx).await;
        let live: Vec<WorktreeRecord> = ["a", "b", "c"]
            .iter()
            .map(|slug| fake_row(&template, slug))
            .collect();
        let confirmed: Vec<wt_board::CleanupTarget> = live
            .iter()
            .map(|row| wt_board::CleanupTarget {
                key: wt_core::worktree_target_key(&row.target),
                path: row.target.path.clone(),
                branch: row.target.branch.clone(),
                head: row.head_sha.clone().unwrap(),
            })
            .collect();
        let selections: Vec<_> = confirmed.iter().map(CleanupSelection::Target).collect();
        let (rows, kept) = select_rows(live, &selections);
        let outcome = start_cleanup(
            &selections,
            rows,
            kept,
            |row| async move {
                if row.target.slug() == "b" {
                    anyhow::bail!("uncommitted changes");
                }
                Ok(fake_plan(row))
            },
            |plan| async move {
                if plan.row.target.slug() == "c" {
                    return Err(crate::commands::_destroy::RemovalUncertain(
                        "removal job did not report holding the worktree".into(),
                    )
                    .into());
                }
                Ok(format!("job-{}", plan.row.target.slug()))
            },
        )
        .await;
        assert_eq!(
            outcome
                .started
                .iter()
                .map(|removal| (
                    removal.key.as_str(),
                    removal.slug.as_str(),
                    removal.job_id.as_str()
                ))
                .collect::<Vec<_>>(),
            [("a", "a", "job-a")]
        );
        assert_eq!(outcome.unresolved, ["c"]);
        assert!(outcome.kept[1].as_deref().unwrap().contains("uncommitted"));

        // The teardown of "a" is still running when the starts are known.
        let waited = std::sync::atomic::AtomicUsize::new(0);
        let error = finish_cleanup(outcome, |job| {
            waited.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                assert_eq!(job, "job-a");
                Ok(())
            }
        })
        .await
        .unwrap_err();
        assert_eq!(waited.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            error
                .downcast_ref::<crate::commands::_destroy::RemovalUncertain>()
                .unwrap()
                .0,
            "Removed 1 worktree; unresolved: b: uncommitted changes; \
             c: removal job did not report holding the worktree"
        );
        fixture.close().await.unwrap();
    }
}
