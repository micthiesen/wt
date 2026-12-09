use std::{
    fs::OpenOptions,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use clap::Args;
use serde_json::{Value, json};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use wt_core::worktree_target_key;
use wt_lifecycle::{QuarantinedCheckout, RemovalRevision, RemoveOptions};
use wt_platform::process::CommandSpec;
use wt_vcs::WorktreeRecord;

use crate::commands::resolve::run_git;
use wt_app_core::context::AppContext;

/// Version 2 made `options.requireIdleAgents` mandatory: a version 1 job
/// has none, and running it would remove a cleanup row without checking
/// its agent.
const VERSION: u64 = 2;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a worker waits for its worktree's lifecycle lock before it fails
/// the job with nothing changed. Whoever started it is still holding other
/// work off the worktree, so this is short.
const WORKER_LOCK_WAIT: Duration = Duration::from_secs(30);
/// How long a start waits, past the worker's acknowledgement, to hear that
/// the worker holds the lock or has finished: the worker's own lock wait and
/// the reads it makes before it.
const HANDOVER_TIMEOUT: Duration = Duration::from_secs(75);
/// Job field a worker sets once it holds the worktree's lifecycle lock.
const LOCK_HELD_AT: &str = "lockHeldAt";
/// Job field set when the removal failed before tearing anything down: its
/// result publishes the row as it was, not a failed removal.
const ABANDONED: &str = "abandoned";
/// Job field naming a refusal its caller may act on: `AGENT_NOT_IDLE`.
const REFUSAL: &str = "refusal";
const AGENT_NOT_IDLE: &str = "agentNotIdle";

#[derive(Debug, Clone, Args)]
pub struct DestroyWorkerArgs {
    #[arg(value_name = "JOB_ID")]
    pub job_id: String,
}

#[derive(Debug, Clone)]
pub struct DestroyOptions {
    pub force: bool,
    pub delete_branch: bool,
    pub landed: bool,
    /// `RemovalPlan::ended`: the work ended with nothing to land. It waives
    /// nothing; it keeps the row drawn in Landed while it is removed, as a
    /// landed one is, after the checkout's Git facts that put it there go.
    pub ended: bool,
    pub expected_revision: Option<RemovalRevision>,
    pub removed_snapshot: Option<wt_store::RemovedWorktree>,
    /// `wt_lifecycle::RemoveOptions::require_idle_agents`, kept with the job.
    pub require_idle_agents: bool,
}

/// Start a durable removal and return its job id.
///
/// Contract: `Ok` means the removal now owns the worktree. Either its worker
/// holds the worktree's lifecycle lock (`<slug>.lock`, the one create,
/// restack and remove share) and keeps it until the removal has succeeded or
/// failed, or the job has already succeeded. From then on no other
/// lifecycle operation on that worktree can run before the removal's
/// revision check, so the caller may stop excluding them. `Err` means no
/// removal is running: the worker failed first (the error is the job's), or
/// it never took the lock. The one exception is [`RemovalUncertain`], when
/// the worker acknowledged the job and then said nothing for
/// `HANDOVER_TIMEOUT`: it may still be running.
pub async fn start_remove(
    ctx: &AppContext,
    record: &WorktreeRecord,
    options: DestroyOptions,
) -> Result<String> {
    prepare_removals(ctx).await?;
    start_remove_inner(ctx, record, options).await
}

/// What every start needs once per batch: the job directory, with the jobs
/// of dead workers reaped. Reaping reads every job record, so a batch that
/// starts its removals one by one does it once, then calls
/// [`start_prepared_remove`] for each.
pub async fn prepare_removals(ctx: &AppContext) -> Result<()> {
    let jobs = job_dir(ctx);
    tokio::fs::create_dir_all(&jobs)
        .await
        .with_context(|| format!("create job directory {}", jobs.display()))?;
    reap_abandoned(ctx, &jobs).await
}

/// [`start_remove`], with its contract, after the caller's own
/// [`prepare_removals`]. Starts are independent of each other: each has its
/// own job record and worker.
pub async fn start_prepared_remove(
    ctx: &AppContext,
    record: &WorktreeRecord,
    options: DestroyOptions,
) -> Result<String> {
    start_remove_inner(ctx, record, options).await
}

pub async fn start_removals(
    ctx: &AppContext,
    requests: &[(WorktreeRecord, DestroyOptions)],
) -> Vec<Result<String>> {
    let setup = prepare_removals(ctx).await;
    if let Err(error) = setup {
        let message = format!("{error:#}");
        return requests
            .iter()
            .map(|_| Err(anyhow::anyhow!(message.clone())))
            .collect();
    }
    let mut results = Vec::with_capacity(requests.len());
    for (record, options) in requests {
        results.push(start_remove_inner(ctx, record, options.clone()).await);
    }
    results
}

/// A removal this process runs itself (`wt rm` in the foreground),
/// recorded as a background worker records its job: the removal entry the
/// board and listings show as removing, and a job record naming this process
/// as its worker, so a crash before [`finish_foreground`] is reconciled as
/// a dead worker's job is (failed, kept for a retry), never left removing.
pub struct ForegroundRemoval {
    job: Value,
    job_path: PathBuf,
}

/// Whether the board draws the row in Landed while this job removes it: its
/// work landed, or ended with nothing to land. Display only; the removal's
/// waivers read `landed` alone.
fn drawn_landed(options: &Value) -> bool {
    options["landed"].as_bool().unwrap_or(false) || options["ended"].as_bool().unwrap_or(false)
}

/// Record a removal this process is about to run. `None` when another
/// removal of the worktree is active, which then owns it.
pub async fn begin_foreground(
    ctx: &AppContext,
    record: &WorktreeRecord,
    landed: bool,
    ended: bool,
) -> Result<Option<ForegroundRemoval>> {
    prepare_removals(ctx).await?;
    let job_id = new_id();
    let job_path = job_dir(ctx).join(format!("{job_id}.json"));
    let key = worktree_target_key(&record.target);
    let pid = std::process::id();
    let mut job = json!({
        "version": VERSION,
        "id": job_id,
        "target": {
            "key": key,
            "path": record.target.path,
            "branch": record.target.branch,
            "head": record.head_sha,
        },
        "operation": "remove",
        "foreground": true,
        "options": {"landed": landed, "ended": ended},
        "createdAt": now_string(),
        "workerPid": pid,
        "workerStartIdentity": process_start_identity(pid, &ctx.processes).await,
        "state": "running",
        "error": null,
        "completedAt": null,
    });
    atomic_write(&job_path, &job).await?;
    let (path, branch, id) = (
        record.target.path.clone(),
        record.target.branch.clone(),
        job_id.clone(),
    );
    let landed = drawn_landed(&job["options"]);
    let accepted = ctx
        .database
        .call(move |store| Ok(store.begin_removal_of(&key, &id, &path, &branch, landed)?))
        .await?;
    if !accepted {
        job["state"] = json!("failed");
        job["error"] = json!("another removal is already active for this worktree");
        job["completedAt"] = json!(now_string());
        atomic_write(&job_path, &job).await?;
        return Ok(None);
    }
    Ok(Some(ForegroundRemoval { job, job_path }))
}

/// Publish how a [`begin_foreground`] removal ended: its entry goes on
/// success, or on a refusal that changed nothing ([`changed_nothing`]),
/// with the row as it was; any other failure keeps it with the error, as a
/// worker's does.
pub async fn finish_foreground(
    ctx: &AppContext,
    removal: ForegroundRemoval,
    outcome: Result<(), &wt_lifecycle::LifecycleError>,
) -> Result<()> {
    let ForegroundRemoval { mut job, job_path } = removal;
    let error = outcome.as_ref().err().map(|error| error.to_string());
    job["state"] = json!(if error.is_some() {
        "failed"
    } else {
        "succeeded"
    });
    if outcome.is_err_and(changed_nothing) {
        job[ABANDONED] = json!(true);
    }
    job["error"] = json!(error);
    job["completedAt"] = json!(now_string());
    atomic_write(&job_path, &job).await?;
    publish_removal_result(ctx, &job).await
}

/// A removal record whose checkout Git no longer lists: what is left of a
/// removal that failed (or whose process died) after it took the checkout
/// out of Git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftRemoval {
    pub key: String,
    pub job_id: String,
    pub path: String,
    pub branch: String,
    /// The recorded error; `None` while the record says it is running.
    pub error: Option<String>,
}

/// The removal records of `state` that no checkout in `inventory` answers
/// for, by key or by path. A listing shows them as rows from the record.
pub fn left_removals(state: &Value, inventory: &[WorktreeRecord]) -> Vec<LeftRemoval> {
    let Some(removals) = state["removals"].as_object() else {
        return Vec::new();
    };
    removals
        .iter()
        .filter_map(|(key, removal)| {
            let left = LeftRemoval {
                key: key.clone(),
                job_id: removal["jobId"].as_str()?.to_owned(),
                path: removal["path"].as_str()?.to_owned(),
                branch: removal["branch"].as_str()?.to_owned(),
                error: removal["error"].as_str().map(str::to_owned),
            };
            let listed = inventory.iter().any(|row| {
                !row.is_main
                    && (worktree_target_key(&row.target) == left.key
                        || row.target.path == left.path)
            });
            (!listed).then_some(left)
        })
        .collect()
}

impl LeftRemoval {
    /// The target this record names, for [`removal_display`].
    pub fn target(&self) -> wt_core::WorktreeTarget {
        wt_core::local_worktree_target(self.key.clone(), self.branch.clone(), self.path.clone())
    }
}

/// What finishing a [`LeftRemoval`] did, or why it could not.
#[derive(Debug, PartialEq, Eq)]
pub enum Finished {
    /// The record is gone. `emptied`: an empty leftover directory was
    /// deleted; `branch`: the branch, still in Git, that wt did not delete.
    Cleared {
        emptied: bool,
        branch: Option<String>,
    },
    /// Nothing was cleared; the text says what is left and why.
    Kept(String),
}

/// Finish what a removal left once its checkout is out of Git, under wt's
/// own removal rules: a leftover directory goes only when it is empty (a
/// non-empty one may hold files nobody has checked), the branch is never
/// deleted here (its unpushed check needs the checkout), and the record is
/// cleared only if it is still the one `expected` names. A removal whose
/// process may still run is left to it. The CLI's `wt rm` and the TUI's
/// dismissal both end a left removal through here.
pub async fn finish_left_removal(ctx: &AppContext, expected: &LeftRemoval) -> Result<Finished> {
    let inventory = ctx.repository.inventory(&ctx.cancellation).await?;
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let Some(current) = left_removals(&state, &inventory)
        .into_iter()
        .find(|left| left.key == expected.key)
    else {
        return Ok(Finished::Kept(
            "its checkout is in Git inventory again, or the removal record is gone; run the removal again".into(),
        ));
    };
    if current.job_id != expected.job_id
        || current.path != expected.path
        || current.branch != expected.branch
    {
        return Ok(Finished::Kept(
            "the removal record changed since it was read; look again".into(),
        ));
    }
    if current.error.is_none() {
        if removal_display(ctx, &state, &current.target()).await == Some("removing") {
            return Ok(Finished::Kept(format!(
                "a removal of {} is still running (job {})",
                current.key, current.job_id
            )));
        }
        // Its process is gone: record it failed, as a reconcile would.
        reconcile_removal(ctx, &current.key, &state["removals"][&current.key]).await?;
    }
    let path = PathBuf::from(&current.path);
    let emptied = match tokio::fs::symlink_metadata(&path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
        Ok(metadata) if metadata.is_dir() => {
            let entries = std::fs::read_dir(&path)
                .with_context(|| format!("read {}", path.display()))?
                .count();
            if entries > 0 {
                return Ok(Finished::Kept(format!(
                    "{} still holds {entries} entr{} and is no longer a Git checkout; wt deletes only an empty leftover, so check it, delete it, and run the removal again",
                    path.display(),
                    if entries == 1 { "y" } else { "ies" }
                )));
            }
            tokio::fs::remove_dir(&path)
                .await
                .with_context(|| format!("delete the empty leftover {}", path.display()))?;
            true
        }
        Ok(_) => {
            return Ok(Finished::Kept(format!(
                "{} is left and is not a directory; check it, delete it, and run the removal again",
                path.display()
            )));
        }
    };
    let (key, job_id, record_path, record_branch) = (
        current.key.clone(),
        current.job_id.clone(),
        current.path.clone(),
        current.branch.clone(),
    );
    let checkout = path.clone();
    let cleared = ctx
        .database
        .call(move |store| {
            Ok(store.clear_failed_removal(&key, &job_id, &record_path, &record_branch, || {
                matches!(std::fs::symlink_metadata(&checkout), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            })?)
        })
        .await?;
    match cleared {
        wt_store::ClearFailedRemoval::Cleared => {}
        wt_store::ClearFailedRemoval::Changed => {
            return Ok(Finished::Kept(
                "the removal record changed while it was finished; look again".into(),
            ));
        }
        wt_store::ClearFailedRemoval::CheckoutPresent => {
            return Ok(Finished::Kept(format!(
                "{} exists again; run the removal again",
                path.display()
            )));
        }
    }
    let local = format!("refs/heads/{}", current.branch);
    let branch = (!current.branch.is_empty()
        && run_git(
            ctx,
            &ctx.config.paths.main_clone,
            ["rev-parse", "--verify", "--quiet", local.as_str()],
        )
        .await
        .is_ok_and(|output| output.status.success()))
    .then(|| current.branch.clone());
    Ok(Finished::Cleared { emptied, branch })
}

/// How a listing shows this checkout's removal record, reading only:
/// `removing` while its attempt runs, `failed` once it recorded an error
/// or its process is proven gone (a killed `wt rm`, before anything has
/// reconciled it), `None` without a record for this checkout. A job record
/// that cannot be read proves nothing, so the attempt still reads removing.
pub async fn removal_display(
    ctx: &AppContext,
    state: &Value,
    target: &wt_core::WorktreeTarget,
) -> Option<&'static str> {
    let removal = &state["removals"][worktree_target_key(target)];
    if removal["path"].as_str() != Some(target.path.as_str())
        || removal["branch"].as_str() != Some(target.branch.as_str())
    {
        return None;
    }
    if !removal["error"].is_null() {
        return Some("failed");
    }
    let job = match removal["jobId"].as_str() {
        Some(job_id) if validate_job_id(job_id).is_ok() => {
            read_job(&job_dir(ctx).join(format!("{job_id}.json")))
                .await
                .ok()
        }
        _ => None,
    };
    let worker = job.as_ref().and_then(|job| {
        let pid = u32::try_from(job["workerPid"].as_u64()?).ok()?;
        Some((
            pid,
            job["workerStartIdentity"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        ))
    });
    if let Some((pid, expected)) = worker {
        let gone = pid_is_gone(pid)
            || identities_conflict(
                &expected,
                &process_start_identity(pid, &ctx.processes).await,
            );
        if gone {
            return Some("failed");
        }
    }
    Some("removing")
}

async fn start_remove_inner(
    ctx: &AppContext,
    record: &WorktreeRecord,
    options: DestroyOptions,
) -> Result<String> {
    let jobs = job_dir(ctx);
    let head = record
        .head_sha
        .as_ref()
        .context("cannot schedule removal without an inventory HEAD")?;
    let service = crate::lifecycle_ops::service(ctx)?;
    let revision = match options.expected_revision.clone() {
        Some(revision) => revision,
        None => {
            service
                .removal_revision(&record.target, options.landed, &ctx.cancellation)
                .await?
        }
    };
    if revision.key != worktree_target_key(&record.target)
        || revision.path != record.target.path
        || revision.branch != record.target.branch
        || revision.head != *head
    {
        bail!("removal snapshot does not match the scheduled worktree");
    }
    let job_id = new_id();
    let log_path = jobs.join(format!("{job_id}.log"));
    let job_path = jobs.join(format!("{job_id}.json"));
    let record_json = json!({
        "version": VERSION,
        "id": job_id,
        "target": {
            "key": worktree_target_key(&record.target),
            "path": record.target.path,
            "branch": record.target.branch,
            "head": head,
            "revision": revision,
        },
        "operation": "remove",
        "options": {
            "force": options.force,
            "deleteBranch": options.delete_branch,
            "landed": options.landed,
            "ended": options.ended,
            "removedSnapshot": options.removed_snapshot,
            "requireIdleAgents": options.require_idle_agents,
        },
        "createdAt": now_string(),
        "workerPid": null,
        "workerStartIdentity": null,
        "state": "starting",
        "error": null,
        "logPath": log_path,
        "completedAt": null,
    });
    atomic_write(&job_path, &record_json).await?;

    let executable = std::env::current_exe().context("resolve current wt executable")?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("open job log {}", log_path.display()))?;
    let stderr = log.try_clone().context("clone job log handle")?;
    let mut command = Command::new(executable);
    command
        .arg("_destroy")
        .arg(&job_id)
        .current_dir(&ctx.config.paths.main_clone)
        .env("HOME", &ctx.home)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));
    if let Some(path) = &ctx.config.repository_config {
        command.env("WT_REPO_CONFIG", path);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .context("start background wt destroy worker")?;
    let pid = child.id();

    let started = tokio::time::Instant::now();
    // From here a worker exists. An error that says nothing about what it
    // did must not read as a worktree that was kept.
    let uncertain = |what: &str, error: &dyn std::fmt::Display| {
        RemovalUncertain(format!(
            "removal job {job_id} was started, but {what}: {error}; it may still be running; inspect {} before retrying",
            job_path.display()
        ))
    };
    loop {
        let current = match read_job(&job_path).await {
            Ok(current) => current,
            Err(error) => {
                let error = uncertain("its record could not be read", &format!("{error:#}"));
                std::thread::spawn(move || child.wait());
                return Err(error.into());
            }
        };
        let seen = handover(&current, pid);
        match &seen {
            Handover::Locked | Handover::Succeeded => {
                // The job outlives this request; still reap its OS child when
                // it finishes, including a crash before writing terminal state.
                std::thread::spawn(move || child.wait());
                return Ok(job_id);
            }
            Handover::Failed => {
                std::thread::spawn(move || child.wait());
                return Err(job_error(&current, Some(&log_path)));
            }
            Handover::Starting | Handover::Acknowledged => {}
        }
        let exited = match child.try_wait() {
            Ok(status) => status.is_some(),
            Err(error) => {
                let error = uncertain("its process could not be checked", &error);
                std::thread::spawn(move || child.wait());
                return Err(error.into());
            }
        };
        if exited {
            // The worker may have recorded a terminal state between the read
            // above and its exit; that record, not the exit, decides.
            let last = read_job(&job_path).await.map_err(|error| {
                uncertain(
                    "its record could not be read after it exited",
                    &format!("{error:#}"),
                )
            })?;
            match handover(&last, pid) {
                Handover::Succeeded => return Ok(job_id),
                Handover::Failed => return Err(job_error(&last, Some(&log_path))),
                _ => bail!(
                    "background worker exited before it took the worktree; see {}",
                    log_path.display()
                ),
            }
        }
        match seen {
            Handover::Starting if started.elapsed() >= STARTUP_TIMEOUT => {
                // It has not written its process id, which is the first
                // thing a worker does: no removal record yet.
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "background worker did not acknowledge startup; see {}",
                    log_path.display()
                );
            }
            Handover::Acknowledged if started.elapsed() >= HANDOVER_TIMEOUT => {
                // It may be anywhere, so it is not killed: a removal cut
                // short past its commit point is worse than a late one.
                std::thread::spawn(move || child.wait());
                return Err(RemovalUncertain(format!(
                    "removal job {job_id} did not report holding the worktree; it may still be running; inspect {} before retrying",
                    job_path.display()
                ))
                .into());
            }
            _ => {}
        }
        sleep(Duration::from_millis(30)).await;
    }
}

/// Where a just-started job stands, as its starter reads the record.
#[derive(Debug, PartialEq, Eq)]
enum Handover {
    /// The worker has not written to the record yet.
    Starting,
    /// The worker has claimed the job, and has not yet locked the worktree.
    /// It may already have recorded the removal.
    Acknowledged,
    /// The worker holds the worktree's lifecycle lock.
    Locked,
    Succeeded,
    /// Its error is read from the record by `job_error`.
    Failed,
}

fn handover(job: &Value, worker: u32) -> Handover {
    match job["state"].as_str() {
        Some("succeeded") => Handover::Succeeded,
        Some("failed") => Handover::Failed,
        Some("running") if job["workerPid"].as_u64() == Some(u64::from(worker)) => {
            if job[LOCK_HELD_AT].is_string() {
                Handover::Locked
            } else {
                Handover::Acknowledged
            }
        }
        // Its id is written before the removal is recorded, and `running`
        // only after: from here it is not killed.
        Some("starting") if job["workerPid"].as_u64() == Some(u64::from(worker)) => {
            Handover::Acknowledged
        }
        _ => Handover::Starting,
    }
}

/// A started removal whose terminal outcome cannot be established safely.
#[derive(Debug)]
pub struct RemovalUncertain(pub String);

impl std::fmt::Display for RemovalUncertain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for RemovalUncertain {}

/// A removal refused because the worktree's agent was not idle under the
/// lock. Nothing was removed, and a later attempt may succeed.
#[derive(Debug)]
pub struct AgentNotIdle(pub String);

impl std::fmt::Display for AgentNotIdle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for AgentNotIdle {}

/// The error a failed job reports to whoever waits on it, keeping the
/// refusals a caller acts on typed.
fn job_error(job: &Value, log_path: Option<&Path>) -> anyhow::Error {
    let error = job["error"].as_str().unwrap_or("removal failed");
    let text = match log_path {
        Some(log_path) => format!("{error}; see {}", log_path.display()),
        None => error.to_owned(),
    };
    if job[REFUSAL] == AGENT_NOT_IDLE {
        AgentNotIdle(text).into()
    } else {
        anyhow::anyhow!(text)
    }
}

/// Fail a job written by another wt build before anything is recorded, so
/// a mismatched worker never guesses at options it cannot read.
fn refuse_other_version(job: &mut Value) -> Option<String> {
    if job["version"].as_u64() == Some(VERSION) {
        return None;
    }
    let error = format!(
        "removal job format {} is from another wt build (this one reads {VERSION}); nothing was removed; run the removal again",
        job["version"]
    );
    job[ABANDONED] = json!(true);
    job["state"] = json!("failed");
    job["error"] = json!(error);
    job["completedAt"] = json!(now_string());
    Some(error)
}

/// A TUI write finishes when its durable job does, not at startup. This wait
/// belongs to the host's accepted-command drain and deliberately ignores UI
/// cancellation. CLI background mode continues to return the startup ack.
pub async fn wait_for_completion(ctx: &AppContext, job_id: &str) -> Result<()> {
    match wait_for_completion_or_shutdown(ctx, job_id, None).await? {
        RemovalWait::Completed => Ok(()),
        RemovalWait::ContinuesInBackground => unreachable!("without shutdown, wait cannot detach"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalWait {
    Completed,
    /// The durable worker was proven alive after its UI owner shut down.
    /// The caller must report ambiguity, never successful completion.
    ContinuesInBackground,
}

pub async fn wait_for_completion_or_shutdown(
    ctx: &AppContext,
    job_id: &str,
    shutdown: Option<&CancellationToken>,
) -> Result<RemovalWait> {
    validate_job_id(job_id)?;
    let path = job_dir(ctx).join(format!("{job_id}.json"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(29 * 60);
    let mut check_process_at = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let job = read_job(&path).await.map_err(|error| {
            RemovalUncertain(format!(
                "cannot read accepted removal job {job_id}: {error:#}; inspect {} before retrying",
                path.display()
            ))
        })?;
        match job["state"].as_str() {
            Some("succeeded") => return Ok(RemovalWait::Completed),
            Some("failed") => return Err(job_error(&job, None)),
            Some("starting" | "running") => {
                if shutdown.is_some_and(CancellationToken::is_cancelled)
                    && job["state"].as_str() == Some("running")
                {
                    if worker_is_proven_alive(&job, &ctx.processes).await {
                        tracing::info!(
                            job_id,
                            "detaching terminal wait; durable removal worker continues in background"
                        );
                        return Ok(RemovalWait::ContinuesInBackground);
                    }
                    return Err(RemovalUncertain(format!(
                        "removal job {job_id} is running but its worker identity cannot be verified; inspect {} before retrying",
                        path.display()
                    )).into());
                }
            }
            _ => {
                return Err(RemovalUncertain(format!(
                    "invalid removal job state; inspect {}",
                    path.display()
                ))
                .into());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(RemovalUncertain(format!("removal job {job_id} has not reported completion; it may still be running; inspect {} before retrying", path.display())).into());
        }
        if tokio::time::Instant::now() >= check_process_at {
            check_process_at = tokio::time::Instant::now() + Duration::from_secs(2);
            if let (Some(pid), Some(expected)) = (
                job["workerPid"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok()),
                job["workerStartIdentity"]
                    .as_str()
                    .filter(|identity| !identity.is_empty()),
            ) {
                let actual = process_start_identity(pid, &ctx.processes).await;
                if pid_is_gone(pid) || identities_conflict(expected, &actual) {
                    // An unrelated reused PID cannot own this job. Do not
                    // rewrite removal state here: the durable record does
                    // not prove where a crashed worker stopped.
                    let final_job = read_job(&path).await.map_err(|error| {
                        RemovalUncertain(format!(
                            "cannot reconcile removal job {job_id}: {error:#}"
                        ))
                    })?;
                    if final_job["state"] == "running" || final_job["state"] == "starting" {
                        return Err(RemovalUncertain(format!("removal worker {pid} exited without a terminal result; inspect {} before retrying", path.display())).into());
                    }
                    continue;
                }
            }
        }
        if let Some(shutdown) = shutdown.filter(|shutdown| !shutdown.is_cancelled()) {
            tokio::select! {
                _ = sleep(Duration::from_millis(100)) => {},
                _ = shutdown.cancelled() => {},
            }
        } else {
            sleep(Duration::from_millis(100)).await;
        }
    }
}

async fn worker_is_proven_alive(job: &Value, runner: &wt_platform::process::ProcessRunner) -> bool {
    let Some(pid) = job["workerPid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
    else {
        return false;
    };
    let Some(expected) = job["workerStartIdentity"]
        .as_str()
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let actual = process_start_identity(pid, runner).await;
    !actual.is_empty() && actual == expected
}

pub async fn run_worker(ctx: &AppContext, args: &DestroyWorkerArgs) -> Result<i32> {
    validate_job_id(&args.job_id)?;
    let job_path = job_dir(ctx).join(format!("{}.json", args.job_id));
    let mut job = read_job(&job_path).await?;
    if job["id"] != args.job_id {
        bail!("job record identity mismatch");
    }
    if let Some(error) = refuse_other_version(&mut job) {
        // Its starter is waiting on the record: say why there, not only here.
        atomic_write(&job_path, &job).await?;
        bail!("{error}");
    }
    if job["state"] != "starting" {
        bail!("destroy job is not awaiting a worker");
    }
    job["workerPid"] = json!(std::process::id());
    job["workerStartIdentity"] =
        json!(process_start_identity(std::process::id(), &ctx.processes).await);
    atomic_write(&job_path, &job).await?;
    let key = job["target"]["key"]
        .as_str()
        .context("job missing worktree key")?
        .to_owned();
    let job_id = args.job_id.clone();
    let path = job["target"]["path"]
        .as_str()
        .context("job missing path")?
        .to_owned();
    let branch = job["target"]["branch"]
        .as_str()
        .context("job missing branch")?
        .to_owned();
    let landed = drawn_landed(&job["options"]);
    let accepted = ctx
        .database
        .call(move |store| Ok(store.begin_removal_of(&key, &job_id, &path, &branch, landed)?))
        .await?;
    if !accepted {
        job["state"] = json!("failed");
        job["error"] = json!("another removal is already active for this worktree");
        job["completedAt"] = json!(now_string());
        atomic_write(&job_path, &job).await?;
        bail!("another removal is already active for this worktree");
    }
    job["state"] = json!("running");
    atomic_write(&job_path, &job).await?;

    let result = execute_job(ctx, &job, &job_path).await;
    // The lock marker was written to the record beside this copy of it.
    if let Ok(current) = read_job(&job_path).await {
        job[LOCK_HELD_AT] = current[LOCK_HELD_AT].clone();
    }
    match result {
        Ok(quarantined) => {
            job["state"] = json!("succeeded");
            job["error"] = Value::Null;
            job["completedAt"] = json!(now_string());
            atomic_write(&job_path, &job).await?;
            publish_removal_result(ctx, &job).await?;
            tracing::info!("background removal completed");
            let source = job["target"]["key"].as_str().unwrap_or("wt").to_owned();
            // Retired with the worktree, so the line still names it.
            let number = {
                let slug = source.clone();
                ctx.database
                    .call(move |store| {
                        Ok(wt_store::last_worktree_number(
                            &store.read_wt_state()?,
                            &slug,
                        ))
                    })
                    .await
                    .ok()
                    .flatten()
            };
            wt_app_core::feeds::record(&source, number, wt_core::feed::FeedEvent::Removed);
            delete_after_success(ctx, &job, quarantined).await;
            Ok(0)
        }
        Err(error) => {
            // Keep an accepted removal out of Inbox even if cleanup fails.
            // The durable job and attention event retain the failure for retry.
            // A refusal before any teardown is no failed removal: the row
            // goes back to how it was.
            if error
                .downcast_ref::<wt_lifecycle::LifecycleError>()
                .is_some_and(changed_nothing)
            {
                job[ABANDONED] = json!(true);
            }
            if matches!(
                error.downcast_ref::<wt_lifecycle::LifecycleError>(),
                Some(wt_lifecycle::LifecycleError::AgentNotIdle(_))
            ) {
                job[REFUSAL] = json!(AGENT_NOT_IDLE);
            }
            job["state"] = json!("failed");
            job["error"] = json!(format!("{error:#}"));
            job["completedAt"] = json!(now_string());
            atomic_write(&job_path, &job).await?;
            publish_removal_result(ctx, &job).await?;
            if let Some(text) = failure_attention(&job, &format!("{error:#}")) {
                tracing::error!(
                    target: "wt_attention",
                    event_channel = "attention",
                    event_source = job["target"]["key"].as_str().unwrap_or("wt"),
                    event_text = %text,
                    "background removal failed"
                );
            }
            Err(error)
        }
    }
}

async fn publish_removal_result(ctx: &AppContext, job: &Value) -> Result<()> {
    let (Some(key), Some(job_id)) = (job["target"]["key"].as_str(), job["id"].as_str()) else {
        return Ok(());
    };
    let key = key.to_owned();
    let job_id = job_id.to_owned();
    let error = match job["state"].as_str() {
        Some("succeeded") => None,
        Some("failed") => Some(job["error"].as_str().unwrap_or("removal failed").to_owned()),
        _ => return Ok(()),
    };
    let abandoned = job[ABANDONED] == true;
    ctx.database
        .call(move |store| {
            if abandoned {
                store.abandon_removal(&key, &job_id)?;
            } else {
                store.finish_removal(&key, &job_id, error.as_deref())?;
            }
            Ok(())
        })
        .await
}

/// What the attention feed hears of a job that failed, from its worker. A
/// refusal is said as one. Before the worker held the worktree's lock its
/// starter was still waiting on the job and reports the refusal itself, so
/// the worker says nothing then, or the feed would carry it twice.
fn failure_attention(job: &Value, error: &str) -> Option<String> {
    if job[ABANDONED] != true {
        return Some(format!("Removal failed: {error}"));
    }
    job[LOCK_HELD_AT]
        .is_string()
        .then(|| format!("Removal refused, nothing was changed: {error}"))
}

/// Whether a removal that failed with `error` tore nothing down: the
/// lifecycle refused it (a failing stop hook, unpushed work found under the
/// lock, a stale revision) or found the checkout changing.
fn changed_nothing(error: &wt_lifecycle::LifecycleError) -> bool {
    matches!(
        error,
        wt_lifecycle::LifecycleError::Refused(_)
            | wt_lifecycle::LifecycleError::CheckoutChanging(_)
            | wt_lifecycle::LifecycleError::AgentNotIdle(_)
    )
}

/// Repair interrupted result publication from the durable job. This runs in
/// the metadata source, never on the terminal input path. Unknown workers
/// remain active; only a proven exit permits retry.
pub async fn reconcile_removals(ctx: &AppContext, state: &Value) -> Result<()> {
    let Some(removals) = state["removals"].as_object() else {
        return Ok(());
    };
    // One unreadable or racing entry must not stop the others, nor the
    // metadata snapshot that runs this reconciliation.
    for (key, removal) in removals {
        if let Err(error) = reconcile_removal(ctx, key, removal).await {
            tracing::warn!(%key, error = %format!("{error:#}"), "cannot reconcile accepted removal; retaining its state");
        }
    }
    Ok(())
}

async fn reconcile_removal(ctx: &AppContext, key: &str, removal: &Value) -> Result<()> {
    if !removal["error"].is_null() {
        return Ok(());
    }
    let Some(job_id) = removal["jobId"].as_str() else {
        return Ok(());
    };
    validate_job_id(job_id)?;
    let path = job_dir(ctx).join(format!("{job_id}.json"));
    let mut job = match read_job(&path).await {
        Ok(job) => job,
        Err(error) => {
            tracing::warn!(%job_id, %error, "cannot reconcile accepted removal; retaining its state");
            return Ok(());
        }
    };
    if job["id"].as_str() != Some(job_id) || job["target"]["key"].as_str() != Some(key) {
        tracing::warn!(%job_id, "removal journal identity mismatch; retaining its state");
        return Ok(());
    }
    if matches!(job["state"].as_str(), Some("succeeded" | "failed")) {
        return publish_removal_result(ctx, &job).await;
    }
    let Some(pid) = job["workerPid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
    else {
        return Ok(());
    };
    let expected = job["workerStartIdentity"].as_str().unwrap_or_default();
    let actual = process_start_identity(pid, &ctx.processes).await;
    let exited = pid_is_gone(pid) || identities_conflict(expected, &actual);
    if !exited {
        return Ok(());
    }
    job = read_job(&path).await?;
    if matches!(job["state"].as_str(), Some("starting" | "running")) {
        job["state"] = json!("failed");
        job["error"] = json!(
            "worker process disappeared before recording completion; inspect the checkout before retrying"
        );
        job["completedAt"] = json!(now_string());
        atomic_write(&path, &job).await?;
    }
    publish_removal_result(ctx, &job).await
}

/// Delete the removed checkout's files only now that the job has recorded
/// and published success: nothing waits on this, and a worker that dies
/// here leaves a quarantine for the next worker's sweep.
async fn delete_after_success(
    ctx: &AppContext,
    job: &Value,
    quarantined: Option<QuarantinedCheckout>,
) {
    let service = match crate::lifecycle_ops::service(ctx) {
        Ok(service) => service,
        Err(error) => {
            eprintln!("warning: cannot delete removed checkout files: {error:#}");
            return;
        }
    };
    if let Some(checkout) = quarantined
        && let Some(warning) = service
            .delete_quarantined(checkout, &ctx.cancellation)
            .await
    {
        eprintln!("warning: {warning}");
        tracing::warn!(
            target: "wt_attention",
            event_channel = "attention",
            event_source = job["target"]["key"].as_str().unwrap_or("wt"),
            event_text = %format!("Removal warning: {warning}"),
            "background removal left a warning"
        );
    }
    for warning in service.sweep_abandoned_quarantines(&ctx.cancellation).await {
        eprintln!("warning: {warning}");
        tracing::warn!(target: "wt::removal", %warning, "abandoned removal quarantine remains");
    }
}

async fn execute_job(
    ctx: &AppContext,
    job: &Value,
    job_path: &Path,
) -> Result<Option<QuarantinedCheckout>> {
    let target = &job["target"];
    let key = target["key"].as_str().context("job missing target key")?;
    let path = target["path"].as_str().context("job missing target path")?;
    let branch = target["branch"]
        .as_str()
        .context("job missing target branch")?;
    let expected_head = target["head"].as_str().context("job missing target head")?;
    let revision: RemovalRevision = serde_json::from_value(target["revision"].clone())
        .context("job missing valid removal revision")?;
    let rows = ctx.repository.inventory(&ctx.cancellation).await?;
    let row = rows
        .into_iter()
        .find(|row| {
            !row.is_main
                && worktree_target_key(&row.target) == key
                && row.target.path == path
                && row.target.branch == branch
        })
        .context("scheduled worktree is no longer the same local target")?;
    let actual_head = run_git(ctx, Path::new(path), ["rev-parse", "HEAD"])
        .await?
        .stdout_text();
    if actual_head.trim() != expected_head {
        bail!("scheduled worktree HEAD changed before background removal");
    }
    if job["operation"] != "remove" {
        bail!("unsupported destroy job operation");
    }
    let options = &job["options"];
    let dev_port = crate::host_cleanup::stored_dev_port(ctx, row.target.slug()).await;
    let service = crate::lifecycle_ops::service(ctx)?;
    // The starter keeps other work off this worktree until it reads this
    // marker, so it is written the moment the lock is held. A record that
    // cannot be written leaves the starter waiting out its bound.
    let locked = {
        let job_path = job_path.to_path_buf();
        Box::new(move || {
            Box::pin(async move {
                let marked = async {
                    let mut current = read_job(&job_path).await?;
                    current[LOCK_HELD_AT] = json!(now_string());
                    atomic_write(&job_path, &current).await
                }
                .await;
                if let Err(error) = marked {
                    eprintln!("warning: could not record the worktree lock: {error:#}");
                }
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        })
    };
    let (removed, quarantined) = service
        .remove_with_revision_handover(
            &row.target,
            RemoveOptions {
                force: options["force"].as_bool().unwrap_or(false),
                delete_branch: options["deleteBranch"].as_bool().unwrap_or(true),
                landed: options["landed"].as_bool().unwrap_or(false),
                removed_snapshot: options["removedSnapshot"]
                    .as_null()
                    .is_none()
                    .then(|| serde_json::from_value(options["removedSnapshot"].clone()))
                    .transpose()
                    .context("background job has invalid removed-history snapshot")?,
                require_idle_agents: options["requireIdleAgents"]
                    .as_bool()
                    .context("removal job does not say whether its agent must be idle")?,
            },
            &revision,
            wt_lifecycle::RemovalHandover {
                lock_wait: WORKER_LOCK_WAIT,
                locked,
            },
            &ctx.cancellation,
        )
        .await?;
    if let Some(kept) = &removed.kept_branch {
        println!("{kept}");
        tracing::info!(
            target: "wt_attention",
            event_channel = "attention",
            event_source = key,
            event_text = %format!("Removal {kept}"),
            "background removal kept the branch"
        );
    }
    // Past the commit point, leftovers (such as an undeletable quarantine)
    // are warnings: the removal succeeded and has nothing to retry.
    for warning in removed.warnings {
        eprintln!("warning: {warning}");
        tracing::warn!(
            target: "wt_attention",
            event_channel = "attention",
            event_source = key,
            event_text = %format!("Removal warning: {warning}"),
            "background removal left a warning"
        );
    }
    if !removed.removed {
        bail!("background removal did not remove the worktree; see job log");
    }
    if removed.removed {
        for warning in crate::host_cleanup::after_remove(ctx, row.target.slug(), dev_port).await {
            eprintln!("warning: {warning}");
        }
    }
    Ok(quarantined)
}

pub(crate) fn job_dir(ctx: &AppContext) -> PathBuf {
    ctx.config.paths.lock_dir.join("destroy-jobs")
}

fn new_id() -> String {
    // Two removals accepted in one clock tick (a pasted "d y j d y") got the
    // same id from the pid and the time alone: the second job file replaced
    // the first, and the first worker was refused.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{:x}-{:x}", std::process::id(), nanos, serial)
}

fn now_string() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn validate_job_id(value: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        bail!("invalid destroy job id");
    }
    Ok(())
}

async fn read_job(path: &Path) -> Result<Value> {
    let text = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("read destroy job {}", path.display()))?;
    serde_json::from_str(&text).context("parse destroy job record")
}

async fn atomic_write(path: &Path, value: &Value) -> Result<()> {
    let tmp = path.with_extension(format!("json.{}.tmp", new_id()));
    let encoded = serde_json::to_vec_pretty(value)?;
    tokio::fs::write(&tmp, encoded)
        .await
        .with_context(|| format!("write destroy job {}", tmp.display()))?;
    tokio::fs::rename(&tmp, path)
        .await
        .with_context(|| format!("publish destroy job {}", path.display()))?;
    Ok(())
}

async fn reap_abandoned(ctx: &AppContext, directory: &Path) -> Result<()> {
    let mut entries = tokio::fs::read_dir(directory).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry
            .path()
            .extension()
            .is_none_or(|extension| extension != "json")
        {
            continue;
        }
        let Ok(mut job) = read_job(&entry.path()).await else {
            continue;
        };
        // A worker writes its id before it records the removal, so a job
        // still `starting` under a dead worker may hold the row as well.
        if !matches!(job["state"].as_str(), Some("starting" | "running")) {
            continue;
        }
        let Some(pid) = job["workerPid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
        else {
            continue;
        };
        let expected = job["workerStartIdentity"].as_str().unwrap_or_default();
        let actual = process_start_identity(pid, &ctx.processes).await;
        // An empty identity is either an exited worker or a failed probe; only
        // a confirmed missing PID or a reused one abandons the job.
        let abandoned = if actual.is_empty() {
            pid_is_gone(pid)
        } else {
            identities_conflict(expected, &actual)
        };
        if !abandoned {
            continue;
        }
        // A worker that finished between the first read and the probe has
        // already recorded its own outcome.
        let Ok(current) = read_job(&entry.path()).await else {
            continue;
        };
        if current["state"] != job["state"] || current["workerPid"] != job["workerPid"] {
            continue;
        }
        job["state"] = json!("failed");
        job["error"] = json!("worker process disappeared before recording completion");
        job["completedAt"] = json!(now_string());
        atomic_write(&entry.path(), &job).await?;
        publish_removal_result(ctx, &job).await?;
        tracing::error!(
            target: "wt_attention",
            event_channel = "attention",
            event_source = job["target"]["key"].as_str().unwrap_or("wt"),
            event_text = "Removal failed: worker process disappeared before recording completion; checkout remains in Removing",
            "background removal worker disappeared"
        );
    }
    Ok(())
}

/// True only when the OS confirms no process has this PID.
fn pid_is_gone(pid: u32) -> bool {
    #[cfg(unix)]
    {
        i32::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .is_some_and(|pid| {
                // SAFETY: signal zero only probes the checked positive PID.
                (unsafe { libc::kill(pid, 0) }) == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            })
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

async fn process_start_identity(pid: u32, runner: &wt_platform::process::ProcessRunner) -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(rest) = stat.rsplit_once(") ").map(|(_, rest)| rest)
            && let Some(start) = rest.split_whitespace().nth(19)
        {
            return format!("linux:{start}");
        }
    }
    // `lstart` is formatted in the caller's locale and time zone; pin both so
    // every wt process, whatever its environment, prints the same identity.
    let mut spec = CommandSpec::new("ps").args(["-o", "lstart=", "-p", &pid.to_string()]);
    spec.env = vec![
        ("LC_ALL".into(), Some("C".into())),
        ("TZ".into(), Some("UTC".into())),
    ];
    spec.timeout = Duration::from_secs(2);
    runner
        .run(spec, &CancellationToken::new())
        .await
        .ok()
        .filter(|output| output.status.success())
        .map(|output| format!("{PS_IDENTITY}:{}", output.stdout_text().trim()))
        .unwrap_or_default()
}

/// Scheme of [`process_start_identity`] on macOS. Builds before it wrote
/// `ps:` in their own locale, which is not comparable.
const PS_IDENTITY: &str = "ps-c-utc";

/// Proof that a PID now belongs to another process: two known identities
/// of the same scheme that differ. A record from another scheme proves
/// nothing, so a worker that predates an update is never declared gone.
fn identities_conflict(expected: &str, actual: &str) -> bool {
    let scheme = |identity: &str| {
        identity
            .split_once(':')
            .map(|(scheme, _)| scheme.to_owned())
    };
    !expected.is_empty()
        && !actual.is_empty()
        && scheme(expected) == scheme(actual)
        && expected != actual
}

#[cfg(test)]
mod tests {
    #[test]
    fn job_ids_made_in_one_clock_tick_differ() {
        let ids: std::collections::BTreeSet<String> = (0..2000).map(|_| super::new_id()).collect();
        assert_eq!(ids.len(), 2000);
        assert!(ids.iter().all(|id| super::validate_job_id(id).is_ok()));
    }

    use super::*;
    use wt_app_core::test_support::CommandFixture;

    #[test]
    fn only_same_scheme_identities_can_prove_a_reused_pid() {
        let now = "ps-c-utc:Mon Oct 26 17:50:50 2026";
        assert!(!identities_conflict(now, now));
        assert!(identities_conflict(
            now,
            "ps-c-utc:Mon Oct 26 17:50:51 2026"
        ));
        // A record from an older build, in whatever locale it ran, and an
        // unreadable probe prove nothing.
        assert!(!identities_conflict("ps:Mon 26 Oct 10:50:50 2026", now));
        assert!(!identities_conflict("", now));
        assert!(!identities_conflict(now, ""));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn start_identity_ignores_the_callers_locale_and_zone() {
        let runner = wt_platform::process::ProcessRunner::default();
        let pid = std::process::id();
        let identity = process_start_identity(pid, &runner).await;
        assert!(identity.starts_with("ps-c-utc:"), "{identity}");
        // The pinned environment wins over anything the caller inherited.
        let mut spec = CommandSpec::new("ps").args(["-o", "lstart=", "-p", &pid.to_string()]);
        spec.env = vec![
            ("LC_ALL".into(), Some("en_CA.UTF-8".into())),
            ("TZ".into(), Some("America/Vancouver".into())),
        ];
        let local = runner.run(spec, &CancellationToken::new()).await.unwrap();
        let local = local.stdout_text();
        assert_ne!(format!("ps-c-utc:{}", local.trim()), identity);
        assert_eq!(process_start_identity(pid, &runner).await, identity);
    }

    /// A foreground `wt rm` shows as removing while it runs, as a worker's
    /// job does; it ends with its entry gone, or failed and kept; and one
    /// whose process died is reconciled as failed, never left removing.
    #[tokio::test]
    async fn a_foreground_removal_is_recorded_like_a_workers() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();
        let state = || async {
            ctx.database
                .call(|store| Ok(store.read_wt_state()?))
                .await
                .unwrap()
        };
        let shown = begin_foreground(ctx, &row, false, false)
            .await
            .unwrap()
            .unwrap();
        assert!(wt_core::removal_in_progress(&state().await, &row.target));
        // While it runs, it owns the worktree.
        assert!(
            begin_foreground(ctx, &row, false, false)
                .await
                .unwrap()
                .is_none()
        );
        finish_foreground(ctx, shown, Ok(())).await.unwrap();
        assert!(state().await["removals"]["one"].is_null());

        let shown = begin_foreground(ctx, &row, false, false)
            .await
            .unwrap()
            .unwrap();
        let failure = wt_lifecycle::LifecycleError::Invalid("hook failed".into());
        finish_foreground(ctx, shown, Err(&failure)).await.unwrap();
        let failed = state().await;
        assert!(
            failed["removals"]["one"]["error"]
                .as_str()
                .unwrap()
                .contains("hook failed")
        );
        assert!(!wt_core::removal_in_progress(&failed, &row.target));

        // A retry whose process then dies without finishing.
        let shown = begin_foreground(ctx, &row, false, false)
            .await
            .unwrap()
            .unwrap();
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        let dead = gone.id();
        gone.wait().unwrap();
        let mut job = read_job(&shown.job_path).await.unwrap();
        job["workerPid"] = json!(dead);
        atomic_write(&shown.job_path, &job).await.unwrap();
        reconcile_removals(ctx, &state().await).await.unwrap();
        let reconciled = state().await;
        assert!(reconciled["removals"]["one"]["error"].is_string());
        assert!(!wt_core::removal_in_progress(&reconciled, &row.target));
        fixture.close().await.unwrap();
    }

    /// What a person sees of a row: its section, place, status and whether a
    /// removal of it is recorded.
    async fn row_as_seen(ctx: &AppContext) -> (Value, Value, Value, bool) {
        ctx.database
            .call(|store| {
                let state = store.read_wt_state()?;
                let entry = &state["slugs"]["one"];
                Ok((
                    entry["section"].clone(),
                    entry["order"].clone(),
                    entry["work"].clone(),
                    state["removals"]["one"].is_object(),
                ))
            })
            .await
            .unwrap()
    }

    async fn filed(ctx: &AppContext) {
        ctx.database
            .call(|store| {
                store.place_slug("one", Some("Review"), false)?;
                store.set_slug_work_status(
                    "one",
                    Some(&serde_json::from_value(
                        json!({"state": "ready", "at": "2026-11-28T00:00:00Z"}),
                    )?),
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    /// A removal that failed after Git let go of its checkout (the repro: a
    /// read-only worktree root, so the emptied directory could not go) is
    /// still listed from its record, and `wt rm <slug>` finishes it: an
    /// empty leftover goes and the record is cleared; one with files in it
    /// is kept and said.
    #[tokio::test]
    async fn wt_rm_finishes_a_removal_that_failed_after_git_let_go() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let left_dir = ctx.config.paths.worktree_root.join("gone");
        let path = left_dir.to_string_lossy().into_owned();
        let record = path.clone();
        ctx.database
            .call(move |store| {
                store.begin_removal("gone", "1-a", &record, "base-branch")?;
                store.finish_removal("gone", "1-a", Some("Permission denied"))?;
                Ok(())
            })
            .await
            .unwrap();
        std::fs::create_dir(&left_dir).unwrap();
        std::fs::write(left_dir.join("left.txt"), "unchecked").unwrap();
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let inventory = ctx.repository.inventory(&ctx.cancellation).await.unwrap();
        let left = left_removals(&state, &inventory);
        assert_eq!(
            left,
            [LeftRemoval {
                key: "gone".into(),
                job_id: "1-a".into(),
                path: path.clone(),
                branch: "base-branch".into(),
                error: Some("Permission denied".into()),
            }]
        );
        assert_eq!(
            removal_display(ctx, &state, &left[0].target()).await,
            Some("failed")
        );
        let rm = |slug: &str| {
            let args = super::super::remove::RemoveArgs {
                slug: Some(slug.into()),
                yes: true,
                ..Default::default()
            };
            async move { super::super::remove::run(ctx, &args).await }
        };
        // Files nobody has checked keep the record.
        assert_eq!(rm("gone").await.unwrap(), 1);
        assert!(left_dir.join("left.txt").exists());
        std::fs::remove_file(left_dir.join("left.txt")).unwrap();
        assert!(matches!(
            finish_left_removal(ctx, &left[0]).await.unwrap(),
            Finished::Cleared { emptied: true, branch: Some(ref branch) } if branch == "base-branch"
        ));
        assert!(!left_dir.exists());
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(state["removals"]["gone"].is_null());
        // Nothing is left to finish, so the name is unknown again.
        assert_eq!(rm("gone").await.unwrap(), 1);
        fixture.close().await.unwrap();
    }

    #[test]
    fn a_refusal_reaches_the_attention_feed_once_and_as_a_refusal() {
        let refused = json!({ABANDONED: true});
        // Its starter was still waiting and reports it.
        assert_eq!(failure_attention(&refused, "stop failed"), None);
        let after_lock = json!({ABANDONED: true, LOCK_HELD_AT: "now"});
        assert_eq!(
            failure_attention(&after_lock, "stop failed").as_deref(),
            Some("Removal refused, nothing was changed: stop failed")
        );
        assert_eq!(
            failure_attention(&json!({}), "permission denied").as_deref(),
            Some("Removal failed: permission denied")
        );
    }

    /// A listing shows a removal as running only while its process may be:
    /// one whose `wt rm` was killed reads as failed before anything has
    /// reconciled it, and nothing is written by reading it.
    #[tokio::test]
    async fn a_listing_shows_a_dead_owners_removal_as_failed() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();
        let state = || async {
            ctx.database
                .call(|store| Ok(store.read_wt_state()?))
                .await
                .unwrap()
        };
        assert_eq!(
            removal_display(ctx, &state().await, &row.target).await,
            None
        );
        let shown = begin_foreground(ctx, &row, false, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            removal_display(ctx, &state().await, &row.target).await,
            Some("removing")
        );
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        let dead = gone.id();
        gone.wait().unwrap();
        let mut job = read_job(&shown.job_path).await.unwrap();
        job["workerPid"] = json!(dead);
        atomic_write(&shown.job_path, &job).await.unwrap();
        let before = state().await;
        assert_eq!(
            removal_display(ctx, &before, &row.target).await,
            Some("failed")
        );
        assert_eq!(state().await, before, "a listing writes nothing");
        fixture.close().await.unwrap();
    }

    /// A removal the lifecycle refuses before tearing anything down (here,
    /// unpushed work found under its lock) is no failed removal: started from
    /// the CLI or as a TUI's background job, the row is left as it was.
    #[tokio::test]
    async fn a_refused_removal_leaves_the_row_as_it_was() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        filed(ctx).await;
        let before = row_as_seen(ctx).await;
        assert_eq!(before.0, "Review");
        assert!(!before.3);
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();

        // The CLI's own attempt.
        let shown = begin_foreground(ctx, &row, false, false)
            .await
            .unwrap()
            .unwrap();
        assert!(row_as_seen(ctx).await.3, "recorded while it runs");
        let refused = wt_lifecycle::LifecycleError::Refused("one: 1 unpushed commit".into());
        finish_foreground(ctx, shown, Err(&refused)).await.unwrap();
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(state["removals"]["one"].is_null());
        assert_eq!(row_as_seen(ctx).await, before);

        // A worker's, whose lifecycle refuses under the lock.
        let path = PathBuf::from(&row.target.path);
        std::fs::write(path.join("work.txt"), "unpushed\n").unwrap();
        run_git(ctx, &path, ["add", "work.txt"]).await.unwrap();
        run_git(ctx, &path, ["commit", "-qm", "unpushed"])
            .await
            .unwrap();
        let head = run_git(ctx, &path, ["rev-parse", "HEAD"])
            .await
            .unwrap()
            .stdout_text();
        let revision = crate::lifecycle_ops::service(ctx)
            .unwrap()
            .removal_revision(&row.target, false, &ctx.cancellation)
            .await
            .unwrap();
        let jobs = job_dir(ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let job = json!({
            "version": VERSION, "id": "3-c", "state": "starting",
            "operation": "remove",
            "options": {"force": false, "deleteBranch": true, "landed": false, "requireIdleAgents": false},
            "target": {
                "key": "one", "path": row.target.path, "branch": row.target.branch,
                "head": head.trim(), "revision": revision,
            }
        });
        atomic_write(&jobs.join("3-c.json"), &job).await.unwrap();
        let error = run_worker(
            ctx,
            &DestroyWorkerArgs {
                job_id: "3-c".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("unpushed"), "{error:#}");
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(state["removals"]["one"].is_null(), "{}", state["removals"]);
        assert_eq!(row_as_seen(ctx).await, before);
        assert!(path.exists());
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn accepted_failure_is_published_and_a_lost_success_reply_is_reconciled() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();
        let revision = crate::lifecycle_ops::service(ctx)
            .unwrap()
            .removal_revision(&row.target, false, &ctx.cancellation)
            .await
            .unwrap();
        let jobs = job_dir(ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let path = jobs.join("1-a.json");
        let job = json!({
            "version": VERSION, "id": "1-a", "state": "starting",
            "operation": "remove",
            "target": {
                "key": "one", "path": row.target.path, "branch": row.target.branch,
                "head": "old-head", "revision": revision,
            }
        });
        atomic_write(&path, &job).await.unwrap();
        let error = run_worker(
            ctx,
            &DestroyWorkerArgs {
                job_id: "1-a".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("HEAD changed"));
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(
            state["removals"]["one"]["error"]
                .as_str()
                .unwrap()
                .contains("HEAD changed")
        );
        assert!(Path::new(&row.target.path).exists());

        let target_path = row.target.path.clone();
        let branch = row.target.branch.clone();
        ctx.database
            .call(move |store| {
                assert!(store.begin_removal("one", "2-b", &target_path, &branch)?);
                Ok(())
            })
            .await
            .unwrap();
        let success =
            json!({"id": "2-b", "state": "succeeded", "target": {"key": "one"}, "error": null});
        atomic_write(&jobs.join("2-b.json"), &success)
            .await
            .unwrap();
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        reconcile_removals(ctx, &state).await.unwrap();
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(state["removals"]["one"].is_null());
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn one_invalid_removal_entry_does_not_stop_reconciling_the_others() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();
        let jobs = job_dir(ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let target_path = row.target.path.clone();
        let branch = row.target.branch.clone();
        ctx.database
            .call(move |store| {
                assert!(store.begin_removal("one", "2-b", &target_path, &branch)?);
                Ok(())
            })
            .await
            .unwrap();
        let success =
            json!({"id": "2-b", "state": "succeeded", "target": {"key": "one"}, "error": null});
        atomic_write(&jobs.join("2-b.json"), &success)
            .await
            .unwrap();
        let mut state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        // Sorted before "one", so a fail-fast loop would never reach it.
        state["removals"]["aaa-corrupt"] = json!({"jobId": "../escape", "error": null});
        reconcile_removals(ctx, &state).await.unwrap();
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(state["removals"]["one"].is_null());
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn completion_wait_does_not_treat_startup_as_success() {
        let fixture = CommandFixture::new().await.unwrap();
        let jobs = job_dir(&fixture.ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let path = jobs.join("1-a.json");
        atomic_write(&path, &json!({"state": "running"}))
            .await
            .unwrap();
        let waiter = wait_for_completion(&fixture.ctx, "1-a");
        tokio::pin!(waiter);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiter)
                .await
                .is_err()
        );
        atomic_write(
            &path,
            &json!({"state": "failed", "error": "checkout changed after confirmation"}),
        )
        .await
        .unwrap();
        let error = waiter.await.unwrap_err();
        assert_eq!(error.to_string(), "checkout changed after confirmation");
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn reaping_fails_a_running_job_whose_worker_exited() {
        let fixture = CommandFixture::new().await.unwrap();
        let jobs = job_dir(&fixture.ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let mut exited = std::process::Command::new("true").spawn().unwrap();
        let pid = exited.id();
        exited.wait().unwrap();
        let path = jobs.join("1-a.json");
        let live = jobs.join("2-b.json");
        let running = |pid: u32| {
            json!({
                "id": "1-a",
                "state": "running",
                "workerPid": pid,
                "workerStartIdentity": "ps:an earlier start",
                "target": {"key": "one"},
            })
        };
        atomic_write(&path, &running(pid)).await.unwrap();
        // A live worker whose identity probe works is never reaped.
        let own = process_start_identity(std::process::id(), &fixture.ctx.processes).await;
        let mut alive = running(std::process::id());
        alive["id"] = json!("2-b");
        alive["target"]["key"] = json!("two");
        alive["workerStartIdentity"] = json!(own);
        atomic_write(&live, &alive).await.unwrap();
        fixture
            .ctx
            .database
            .call(|store| {
                store.begin_removal("one", "1-a", "/one", "feature/one")?;
                store.begin_removal("two", "2-b", "/two", "feature/two")?;
                Ok(())
            })
            .await
            .unwrap();

        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        reconcile_removals(&fixture.ctx, &state).await.unwrap();

        let job = read_job(&path).await.unwrap();
        assert_eq!(job["state"], "failed");
        assert_eq!(read_job(&live).await.unwrap()["state"], "running");
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(
            state["removals"]["one"]["error"]
                .as_str()
                .unwrap()
                .contains("disappeared")
        );
        assert!(state["removals"]["two"]["error"].is_null());
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn unreadable_accepted_job_is_uncertain_not_a_failed_removal() {
        let fixture = CommandFixture::new().await.unwrap();
        let error = wait_for_completion(&fixture.ctx, "1-a").await.unwrap_err();
        assert!(error.downcast_ref::<RemovalUncertain>().is_some());
        assert!(error.to_string().contains("before retrying"));
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn completion_wait_reports_durable_success_even_when_ui_is_cancelled() {
        let fixture = CommandFixture::new().await.unwrap();
        let jobs = job_dir(&fixture.ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let path = jobs.join("1-a.json");
        atomic_write(&path, &json!({"state": "running"}))
            .await
            .unwrap();
        fixture.ctx.cancellation.cancel();
        let waiter = wait_for_completion(&fixture.ctx, "1-a");
        tokio::pin!(waiter);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiter)
                .await
                .is_err()
        );
        atomic_write(&path, &json!({"state": "succeeded"}))
            .await
            .unwrap();
        waiter.await.unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_detaches_only_after_proving_the_durable_worker_is_live() {
        let fixture = CommandFixture::new().await.unwrap();
        let jobs = job_dir(&fixture.ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let path = jobs.join("1-a.json");
        let pid = std::process::id();
        let identity = process_start_identity(pid, &fixture.ctx.processes).await;
        assert!(
            !identity.is_empty(),
            "test process identity must be available"
        );
        atomic_write(
            &path,
            &json!({
                "state": "running",
                "workerPid": pid,
                "workerStartIdentity": identity,
            }),
        )
        .await
        .unwrap();
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let outcome = wait_for_completion_or_shutdown(&fixture.ctx, "1-a", Some(&shutdown))
            .await
            .unwrap();
        assert_eq!(outcome, RemovalWait::ContinuesInBackground);

        atomic_write(&path, &json!({"state": "running"}))
            .await
            .unwrap();
        let error = wait_for_completion_or_shutdown(&fixture.ctx, "1-a", Some(&shutdown))
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<RemovalUncertain>().is_some());
        fixture.close().await.unwrap();
    }

    /// A job from a build that did not record whether the agent must be
    /// idle fails loudly, with its starter told nothing was removed.
    #[test]
    fn a_job_from_another_build_fails_before_anything_is_recorded() {
        let mut old = json!({"version": 1, "id": "1-a", "state": "starting", "options": {}});
        let error = refuse_other_version(&mut old).expect("version 1 is refused");
        assert!(error.contains("nothing was removed"), "{error}");
        assert_eq!(old["state"], "failed");
        assert_eq!(old[ABANDONED], true);
        assert_eq!(old["error"], error.as_str());
        assert_eq!(handover(&old, 7), Handover::Failed);

        let mut current = json!({"version": VERSION, "id": "1-a", "state": "starting"});
        assert_eq!(refuse_other_version(&mut current), None);
        assert_eq!(current["state"], "starting");
    }

    #[test]
    fn an_agent_refusal_reaches_the_waiter_typed() {
        let refused = json!({
            "state": "failed",
            "error": "one: its agent is not idle (working)",
            REFUSAL: AGENT_NOT_IDLE,
        });
        let error = job_error(&refused, None);
        assert_eq!(
            error
                .downcast_ref::<AgentNotIdle>()
                .map(|error| error.0.as_str()),
            Some("one: its agent is not idle (working)")
        );
        let other = json!({"state": "failed", "error": "one: 1 unpushed commit"});
        assert!(
            job_error(&other, None)
                .downcast_ref::<AgentNotIdle>()
                .is_none()
        );
    }

    #[test]
    fn a_start_is_handed_over_only_once_the_worker_holds_the_lock_or_is_done() {
        let job = |state: &str, pid: u64, held: bool| {
            json!({
                "state": state,
                "workerPid": pid,
                "error": "revision changed",
                LOCK_HELD_AT: if held { json!("2026-11-27T00:00:00Z") } else { Value::Null },
            })
        };
        assert_eq!(
            handover(&json!({"state": "starting", "workerPid": null}), 7),
            Handover::Starting
        );
        // A worker that has claimed the job may have recorded the removal
        // already, whatever state it has got to writing.
        assert_eq!(
            handover(&job("starting", 7, false), 7),
            Handover::Acknowledged
        );
        // Running is written before the worker takes the lock: not yet.
        assert_eq!(
            handover(&job("running", 7, false), 7),
            Handover::Acknowledged
        );
        assert_eq!(handover(&job("running", 7, true), 7), Handover::Locked);
        // Another process's record of the same name proves nothing.
        assert_eq!(handover(&job("running", 8, true), 7), Handover::Starting);
        assert_eq!(
            handover(&job("succeeded", 7, false), 7),
            Handover::Succeeded
        );
        assert_eq!(handover(&job("failed", 7, false), 7), Handover::Failed);
        // A record written by a build without the marker reads as not locked.
        assert_eq!(
            handover(&json!({"state": "running", "workerPid": 7}), 7),
            Handover::Acknowledged
        );
    }

    /// The window the marker closes: the worker says it runs, and only later
    /// holds the worktree. A restack that took the lock in between would
    /// make the confirmed removal fail its revision check.
    #[tokio::test]
    async fn a_worker_marks_its_job_only_after_it_holds_the_worktree_lock() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();
        let revision = crate::lifecycle_ops::service(ctx)
            .unwrap()
            .removal_revision(&row.target, false, &ctx.cancellation)
            .await
            .unwrap();
        let jobs = job_dir(ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let path = jobs.join("3-c.json");
        atomic_write(
            &path,
            &json!({
                "version": VERSION, "id": "3-c", "state": "starting",
                "operation": "remove",
                "options": {"force": false, "deleteBranch": true, "landed": false, "requireIdleAgents": false},
                "target": {
                    "key": "one", "path": row.target.path, "branch": row.target.branch,
                    "head": row.head_sha, "revision": revision,
                }
            }),
        )
        .await
        .unwrap();
        let busy = wt_platform::lock::FileLock::try_acquire(
            &ctx.config.paths.lock_dir,
            row.target.slug(),
            "restack",
        )
        .await
        .unwrap()
        .unwrap();
        let worker = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                run_worker(
                    &ctx,
                    &DestroyWorkerArgs {
                        job_id: "3-c".into(),
                    },
                )
                .await
            }
        });
        let pid = std::process::id();
        tokio::time::timeout(Duration::from_secs(20), async {
            while handover(&read_job(&path).await.unwrap(), pid) != Handover::Acknowledged {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the worker acknowledges the job");
        sleep(Duration::from_millis(500)).await;
        assert_eq!(
            handover(&read_job(&path).await.unwrap(), pid),
            Handover::Acknowledged,
            "the job reads as handed over while another operation holds the worktree"
        );
        assert!(Path::new(&row.target.path).exists());

        drop(busy);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(60), worker)
                .await
                .expect("the worker finishes once the worktree is free")
                .unwrap()
                .unwrap(),
            0
        );
        let done = read_job(&path).await.unwrap();
        assert_eq!(done["state"], "succeeded");
        assert!(done[LOCK_HELD_AT].is_string(), "{done}");
        assert!(!Path::new(&row.target.path).exists());
        fixture.close().await.unwrap();
    }

    /// A dev `stop_command` that fails is a refusal like any other made
    /// before the checkout is touched: the job fails with the reason (its
    /// starter shows it), and the row is left as it was: no removal record,
    /// the checkout in place.
    #[tokio::test]
    async fn a_failing_dev_stop_command_fails_the_job_and_leaves_the_checkout() {
        let mut fixture = CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config).dev_server =
            Some(wt_config::DevServerConfig {
                command: "true".into(),
                stop_command: Some("echo 'the database volume is gone' >&2; exit 1".into()),
                ..Default::default()
            });
        let ctx = &fixture.ctx;
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();
        // A server ran and stopped without its hook: the hook must run.
        let marker = ctx.config.paths.cache_root.join("dev/one.state");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "stopped").unwrap();
        let revision = crate::lifecycle_ops::service(ctx)
            .unwrap()
            .removal_revision(&row.target, false, &ctx.cancellation)
            .await
            .unwrap();
        let jobs = job_dir(ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let path = jobs.join("4-d.json");
        atomic_write(
            &path,
            &json!({
                "version": VERSION, "id": "4-d", "state": "starting",
                "operation": "remove",
                "options": {"force": false, "deleteBranch": true, "landed": false, "requireIdleAgents": false},
                "target": {
                    "key": "one", "path": row.target.path, "branch": row.target.branch,
                    "head": row.head_sha, "revision": revision,
                }
            }),
        )
        .await
        .unwrap();
        let error = run_worker(
            ctx,
            &DestroyWorkerArgs {
                job_id: "4-d".into(),
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("the database volume is gone"), "{error}");
        assert!(error.contains("wt rm one --force"), "{error}");
        assert!(Path::new(&row.target.path).exists());
        assert_eq!(read_job(&path).await.unwrap()["state"], "failed");
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(state["removals"]["one"].is_null(), "{}", state["removals"]);
        assert!(!row_as_seen(ctx).await.3);
        fixture.close().await.unwrap();
    }

    /// A retry after an attempt that failed (not a refusal, which leaves no
    /// record) keeps where the first attempt drew the row.
    #[tokio::test]
    async fn a_retried_removal_remembers_where_the_row_was_before_the_first_attempt() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();
        let revision = crate::lifecycle_ops::service(ctx)
            .unwrap()
            .removal_revision(&row.target, false, &ctx.cancellation)
            .await
            .unwrap();
        let jobs = job_dir(ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        for (id, landed) in [("5-e", true), ("6-f", false)] {
            atomic_write(
                &jobs.join(format!("{id}.json")),
                &json!({
                    "version": VERSION, "id": id, "state": "starting",
                    "operation": "remove",
                    "options": {"force": false, "deleteBranch": true, "landed": landed, "requireIdleAgents": false},
                    // A head the checkout is no longer on fails the job
                    // after it began, as a failure past a refusal would.
                    "target": {
                        "key": "one", "path": row.target.path, "branch": row.target.branch,
                        "head": "old-head", "revision": revision,
                    }
                }),
            )
            .await
            .unwrap();
            run_worker(ctx, &DestroyWorkerArgs { job_id: id.into() })
                .await
                .unwrap_err();
            let state = ctx
                .database
                .call(|store| Ok(store.read_wt_state()?))
                .await
                .unwrap();
            let record = &state["removals"]["one"];
            assert_eq!(record["jobId"], id);
            // Drawn as landed by the first attempt, it stays drawn there.
            assert_eq!(record["landed"], true, "{record}");
        }
        fixture.close().await.unwrap();
    }

    /// Work that ended with nothing to land is drawn in Landed by what it
    /// owes, and that reading needs the checkout's Git facts, which the
    /// removal deletes before the row goes. Its record keeps it drawn there,
    /// as a landed row's does, while the job keeps `landed` false: no waiver.
    #[tokio::test]
    async fn a_removal_of_work_that_ended_with_nothing_to_land_stays_drawn_in_landed() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();
        let revision = crate::lifecycle_ops::service(ctx)
            .unwrap()
            .removal_revision(&row.target, false, &ctx.cancellation)
            .await
            .unwrap();
        let jobs = job_dir(ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        atomic_write(
            &jobs.join("7-g.json"),
            &json!({
                "version": VERSION, "id": "7-g", "state": "starting",
                "operation": "remove",
                "options": {"force": false, "deleteBranch": true, "landed": false, "ended": true, "requireIdleAgents": false},
                // A head the checkout is no longer on stops the job after it
                // began, so its record can be read mid-removal.
                "target": {
                    "key": "one", "path": row.target.path, "branch": row.target.branch,
                    "head": "old-head", "revision": revision,
                }
            }),
        )
        .await
        .unwrap();
        run_worker(
            ctx,
            &DestroyWorkerArgs {
                job_id: "7-g".into(),
            },
        )
        .await
        .unwrap_err();
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let record = &state["removals"]["one"];
        assert_eq!(record["jobId"], "7-g");
        assert_eq!(record["landed"], true, "{record}");
        fixture.close().await.unwrap();
    }

    /// A worker killed after it claimed its job but before it wrote
    /// `running` may have recorded the removal. The next start must clear
    /// that, or the worktree answers "already being removed" for good.
    #[tokio::test]
    async fn reaping_fails_a_claimed_job_that_never_reached_running() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let jobs = job_dir(ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        let mut exited = std::process::Command::new("true").spawn().unwrap();
        let pid = exited.id();
        exited.wait().unwrap();
        let claimed = jobs.join("8-h.json");
        let unclaimed = jobs.join("9-i.json");
        atomic_write(
            &claimed,
            &json!({
                "id": "8-h", "state": "starting", "workerPid": pid,
                "workerStartIdentity": "ps:an earlier start",
                "target": {"key": "one"},
            }),
        )
        .await
        .unwrap();
        atomic_write(
            &unclaimed,
            &json!({"id": "9-i", "state": "starting", "workerPid": null, "target": {"key": "two"}}),
        )
        .await
        .unwrap();
        ctx.database
            .call(|store| {
                assert!(store.begin_removal("one", "8-h", "/one", "feature/one")?);
                Ok(())
            })
            .await
            .unwrap();

        prepare_removals(ctx).await.unwrap();

        assert_eq!(read_job(&claimed).await.unwrap()["state"], "failed");
        // A job no worker has claimed yet belongs to a start in progress.
        assert_eq!(read_job(&unclaimed).await.unwrap()["state"], "starting");
        let retry = ctx
            .database
            .call(|store| Ok(store.begin_removal("one", "10-j", "/one", "feature/one")?))
            .await
            .unwrap();
        assert!(retry, "the worktree can be removed again");
        fixture.close().await.unwrap();
    }

    /// A worker killed after its removal was recorded and before it deleted
    /// the files it had moved aside leaves a quarantine nobody owns. The
    /// next removal's worker deletes it along with its own.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_later_removal_deletes_the_quarantine_a_killed_worker_left() {
        let fixture = CommandFixture::new().await.unwrap();
        let ctx = &fixture.ctx;
        let row = crate::lifecycle_ops::resolve_key(ctx, "one").await.unwrap();
        // What the dead worker left on disk: the moved checkout, no longer
        // registered with Git and with no process holding it.
        let abandoned = ctx.config.paths.worktree_root.join(format!(
            "{}gone-1a2b3c",
            wt_vcs::GitRepository::REMOVAL_QUARANTINE_PREFIX
        ));
        tokio::fs::create_dir_all(abandoned.join("node_modules/pkg"))
            .await
            .unwrap();
        tokio::fs::write(abandoned.join("node_modules/pkg/index.js"), "left behind")
            .await
            .unwrap();
        // It is not a worktree: nothing lists it and nothing else removes it.
        assert!(
            !ctx.repository
                .inventory(&ctx.cancellation)
                .await
                .unwrap()
                .iter()
                .any(|row| row.target.path.contains("gone-1a2b3c"))
        );

        let revision = crate::lifecycle_ops::service(ctx)
            .unwrap()
            .removal_revision(&row.target, false, &ctx.cancellation)
            .await
            .unwrap();
        let jobs = job_dir(ctx);
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        atomic_write(
            &jobs.join("11-k.json"),
            &json!({
                "version": VERSION, "id": "11-k", "state": "starting",
                "operation": "remove",
                "options": {"force": false, "deleteBranch": true, "landed": false, "requireIdleAgents": false},
                "target": {
                    "key": "one", "path": row.target.path, "branch": row.target.branch,
                    "head": row.head_sha, "revision": revision,
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            run_worker(
                ctx,
                &DestroyWorkerArgs {
                    job_id: "11-k".into()
                }
            )
            .await
            .unwrap(),
            0
        );
        assert!(!Path::new(&row.target.path).exists());
        assert!(
            !abandoned.exists(),
            "the abandoned quarantine outlived the next removal"
        );
        let left: Vec<_> = std::fs::read_dir(&ctx.config.paths.worktree_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| wt_vcs::GitRepository::is_removal_quarantine(name))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        fixture.close().await.unwrap();
    }
}
