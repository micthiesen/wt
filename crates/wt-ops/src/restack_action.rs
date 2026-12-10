//! Durable, host-local entry point for the TUI's restack action.

use anyhow::{Context, Result, bail};
use wt_actions::{ActionRequest, ActionRunKind};
use wt_board::{Board, UiReply};
use wt_config::EffectTag;
use wt_github::{GithubClient, GithubData, GithubOptions};
use wt_platform::lock::FileLock;
use wt_runtime::Confirmed;
use wt_stack::{
    RestackOptions, RestackOutcome, StackConfig, StackEvent, StackService, StateConfig,
};
use wt_store::RepositoryIdentity;

use wt_app_core::{context::AppContext, harness::AppHarness};

pub const ACTION_ID: &str = "wt-restack";

/// The worker's exit code for a replay that stopped on a conflict and was
/// handed to the failing worktree's session.
pub const CONFLICT_EXIT: i32 = 3;

/// Validate the selected local row, then enqueue a durable action worker.
/// The worker owns the stack operation and its conflict handoff, so neither is
/// lost if the TUI process or its SSH connection exits.
pub async fn start(
    context: &AppContext,
    key: &str,
    github: Option<&Confirmed<GithubData>>,
    board: Option<&Board>,
) -> Result<UiReply> {
    let row = validate(context, key, github, board).await?;
    enqueue(context, key, &row, None).await
}

/// Everything a restack of the row `key` must hold before it is queued:
/// a live local worktree on a branch, its stack not already being changed,
/// not being cleaned up, and its work not landed. `R` and `S` both start
/// through here.
async fn validate(
    context: &AppContext,
    key: &str,
    github: Option<&Confirmed<GithubData>>,
    board: Option<&Board>,
) -> Result<wt_vcs::WorktreeRecord> {
    let Some(row_view) = board
        .into_iter()
        .flat_map(|board| &board.rows)
        .find(|row| row.key == key)
    else {
        bail!("selected worktree is no longer visible; refresh and try again")
    };
    if row_view.removal.is_some() || row_view.host.is_some() {
        bail!("restack requires a live local worktree")
    }
    let rows = context.repository.inventory(&context.cancellation).await?;
    let Some(row) = rows
        .iter()
        .find(|row| !row.is_main && wt_core::worktree_target_key(&row.target) == key)
    else {
        bail!("selected worktree disappeared before restack could start")
    };
    if !matches!(row.target.location(), wt_core::WorktreeLocation::Local) {
        bail!("restack is only available for local worktrees")
    }
    if row.target.branch.is_empty() {
        bail!("selected worktree has no branch to restack")
    }

    let service = stack_service(context);
    if service
        .is_busy(&row.target.branch, &context.cancellation)
        .await?
    {
        bail!(
            "{} is already being restacked or changed",
            row.target.branch
        )
    }
    if FileLock::try_acquire(
        &context.config.paths.lock_dir,
        row.target.slug(),
        "check worktree before restack",
    )
    .await?
    .is_none()
    {
        bail!("{} is busy; not starting a restack", row.target.slug())
    }

    let state = context
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    if state["removals"].get(key).is_some() {
        bail!(
            "{} is being cleaned up; not starting a restack",
            row.target.slug()
        )
    }
    let plan =
        crate::lifecycle_ops::plan_with_facts(context, vec![row.clone()], &state, github, None)
            .await?;
    if plan
        .rows
        .first()
        .is_some_and(|plan| plan.landed && plan.hazards.is_empty())
    {
        bail!("branch already landed; clean it (c) instead of rebasing")
    }
    Ok(row.clone())
}

/// Queue the durable worker for a validated row. `idle` is the witness of
/// an idle restack (`S`): the rows its confirmation showed and their heads,
/// which the worker compares with the stack it locks.
async fn enqueue(
    context: &AppContext,
    key: &str,
    row: &wt_vcs::WorktreeRecord,
    idle: Option<&[IdleMember]>,
) -> Result<UiReply> {
    let executable = std::env::current_exe().context("resolve wt executable for restack worker")?;
    let mut config_selectors = std::collections::BTreeMap::new();
    if let Some(path) = &context.config.repository_config {
        config_selectors.insert("WT_REPO_CONFIG".into(), path.to_string_lossy().into_owned());
    }
    let request = ActionRequest {
        action_key: key.to_owned(),
        slug: row.target.slug().to_owned(),
        worktree_ref: Some(wt_core::WorktreeRef::Local {
            slug: row.target.slug().to_owned(),
        }),
        action_id: ACTION_ID.into(),
        action_name: "Restack stack".into(),
        arg_history: None,
        prompt: format!("wt restack {}", row.target.branch),
        kind: ActionRunKind::Harness,
        command: worker_command(&executable, &row.target.branch, idle),
        cwd: context.config.paths.main_clone.clone(),
        affects: vec![EffectTag::Git, EffectTag::Github],
        issue_status: None,
        external: false,
        auto_fire_keys: Vec::new(),
        config_selectors,
    };
    match wt_app_core::actions::service(context)?
        .start(request, &context.cancellation)
        .await
    {
        Ok(_start) => Ok(UiReply {
            message: format!(
                "Started restacking {}; progress and logs are on its row",
                crate::commands::resolve::worktree_label(context, row.target.slug()).await
            ),
            ..UiReply::default()
        }),
        Err(wt_actions::ActionServiceError::StartAmbiguous {
            run_id,
            session,
            reason,
        }) => Ok(UiReply::uncertain(format!(
            "Restack start is uncertain (run {run_id}, session {session}): {reason}. Check the row logs before retrying."
        ))),
        Err(error) => Ok(UiReply {
            message: format!("Could not start restack: {error}"),
            failed: true,
            ..UiReply::default()
        }),
    }
}

/// Record a finished restack in a worktree's history: a replay on the branch
/// it was asked for, or the stop on each branch it stopped at, with what it
/// found there. A refusal and a stack that was already up to date moved
/// nothing and are not events here; the idle worker records its own.
/// Every caller of `StackService::restack` reports here or through it.
pub async fn record_outcome(
    context: &AppContext,
    requested: &str,
    onto: Option<&str>,
    outcome: &RestackOutcome,
) {
    match outcome {
        RestackOutcome::Complete { replayed, .. } if *replayed > 0 => {
            record(context, requested, onto, None).await;
        }
        RestackOutcome::Conflict { branch, .. } => {
            record(context, branch, onto, Some("a conflict".into())).await;
        }
        RestackOutcome::Stuck {
            branch,
            others,
            reason,
            ..
        } => {
            for branch in std::iter::once(branch).chain(others) {
                record(context, branch, onto, Some(reason.found().into())).await;
            }
        }
        _ => {}
    }
}

/// Record one restack event on the local worktree on `branch`: done when
/// `stopped` is `None`, else stopped there for that reason.
async fn record(context: &AppContext, branch: &str, onto: Option<&str>, stopped: Option<String>) {
    let Some((slug, _)) = local_row(context, branch).await else {
        return;
    };
    let event = wt_core::WorktreeEventKind::Restack {
        ok: stopped.is_none(),
        onto: onto.map(str::to_owned),
        stopped,
    };
    wt_app_core::worktree_history::record(context, &slug, event).await;
}

/// One row an idle restack's confirmation showed, at the head it showed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleMember {
    pub slug: String,
    pub head: String,
}

impl IdleMember {
    /// `slug=head`, as the worker's command line carries it.
    fn arg(&self) -> String {
        format!("{}={}", self.slug, self.head)
    }

    pub fn parse(arg: &str) -> Result<Self> {
        match arg.rsplit_once('=') {
            Some((slug, head)) if !slug.is_empty() && !head.is_empty() => Ok(Self {
                slug: slug.to_owned(),
                head: head.to_owned(),
            }),
            _ => bail!("an idle restack member is slug=head, not {arg:?}"),
        }
    }
}

/// Entry used by the hidden durable worker command. This deliberately handles
/// handoff in the worker process rather than the transient TUI controller.
/// It records each stop on the rows it stopped at, and reports how the run
/// ended (`wt_actions::report_outcome`) so the row and the attention feed
/// say what stopped it and what became of it.
pub async fn worker(
    context: &AppContext,
    branch: &str,
    idle_members: Option<Vec<IdleMember>>,
) -> Result<i32> {
    let idle = idle_members.is_some();
    let kept = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let outcome = run(context, branch, idle_members, kept.clone()).await?;
    // Only the recheck of the stack's sessions and actions keeps a stack
    // on purpose; every other refusal is a failure the row must show.
    let kept = kept.load(std::sync::atomic::Ordering::SeqCst);
    match &outcome {
        RestackOutcome::Complete { replayed, total } => {
            record_outcome(context, branch, None, &outcome).await;
            println!("restacked {branch} ({replayed}/{total} worktrees)");
            report(
                &complete_label(*replayed, *total),
                String::new(),
                Vec::new(),
                false,
            );
            Ok(0)
        }
        RestackOutcome::Conflict {
            branch: stopped,
            backup_ref,
            error,
        } => {
            eprintln!("restack conflict: {error}");
            eprintln!("failing branch: {stopped}");
            eprintln!("backup branch: {backup_ref}");
            let found = Found::Conflict {
                detail: error,
                backup_ref,
            };
            let (note, handoffs) = hand_off(context, stopped, "a conflict", &found).await;
            report(
                CONFLICT_LABEL,
                format!("{stopped}: a conflict; {note}"),
                handoffs.into_iter().collect(),
                false,
            );
            Ok(CONFLICT_EXIT)
        }
        // `R` reports these as it always has. An idle restack hands the
        // ones an agent can settle to the agent of each worktree found in
        // that state, which is what the person chose it for.
        RestackOutcome::Stuck {
            branch: stopped,
            others,
            reason,
            error,
            ..
        } if idle && reason.hand_off() => {
            eprintln!("restack stopped: {error}");
            let mut notes = Vec::new();
            let mut handoffs = Vec::new();
            for stopped in std::iter::once(stopped).chain(others) {
                eprintln!("stopped at branch: {stopped}");
                let found = Found::Stuck {
                    reason: *reason,
                    error,
                };
                let (note, handed) = hand_off(context, stopped, reason.found(), &found).await;
                notes.push(format!("{stopped}: {note}"));
                handoffs.extend(handed);
            }
            report(
                reason.label(),
                format!("{}; {}", reason.found(), notes.join("; ")),
                handoffs,
                false,
            );
            Ok(CONFLICT_EXIT)
        }
        RestackOutcome::Stuck {
            branch: stopped,
            others,
            reason,
            error,
            ..
        } => {
            eprintln!("restack refused: {error}");
            for stopped in std::iter::once(stopped).chain(others) {
                record(
                    context,
                    stopped,
                    None,
                    Some(format!("{}; kept, not handed off", reason.found())),
                )
                .await;
            }
            report(reason.label(), error.clone(), Vec::new(), false);
            Ok(1)
        }
        RestackOutcome::Refused { error } => {
            eprintln!("restack refused: {error}");
            if idle && kept {
                record(context, branch, None, Some(format!("kept: {error}"))).await;
                report("kept", error.clone(), Vec::new(), true);
                return Ok(0);
            }
            if idle {
                record(context, branch, None, Some(format!("refused: {error}"))).await;
                report("refused", error.clone(), Vec::new(), false);
            }
            Ok(1)
        }
    }
}

/// What a finished restack did, for the row's `Action:` line: a run that
/// moved nothing would otherwise read only as `succeeded`.
fn complete_label(replayed: usize, total: usize) -> String {
    let worktrees = |count: usize| format!("{count} worktree{}", if count == 1 { "" } else { "s" });
    match (replayed, total) {
        (0, 1) => "nothing to do, 1 worktree already on its base".to_owned(),
        (0, total) => format!("nothing to do, {} already on their base", worktrees(total)),
        (replayed, total) => format!("restacked {replayed} of {}", worktrees(total)),
    }
}

/// Say how the run ended, for its row and the attention feed. `skipped`:
/// it did nothing on purpose (`S` keeping a stack whose agent is at work),
/// recorded as a skipped run rather than a success or a failure.
fn report(label: &str, detail: String, handoffs: Vec<wt_board::RestackHandoff>, skipped: bool) {
    wt_actions::report_outcome(&wt_actions::ActionOutcome {
        label: label.to_owned(),
        detail: Some(detail),
        data: (!handoffs.is_empty())
            .then(|| serde_json::to_value(&handoffs).ok())
            .flatten(),
        skipped,
    });
}

/// Hand a stop at `branch` to that worktree's agent, unless the same stop
/// at the same head is already with it unanswered, and record it on that
/// row. Returns what became of it, and the handoff when one was delivered
/// or is still owed an answer.
async fn hand_off(
    context: &AppContext,
    branch: &str,
    found_text: &str,
    found: &Found<'_>,
) -> (String, Option<wt_board::RestackHandoff>) {
    let row = local_row(context, branch).await;
    let previous = match &row {
        Some((slug, Some(head))) => unanswered_handoff(context, slug, head, found_text).await,
        _ => None,
    };
    let (note, handed) = match previous {
        Some(previous) => {
            eprintln!("{branch}: already handed to its agent; not sent again");
            ("already handed to its agent".to_owned(), Some(previous))
        }
        None => {
            let handoff = handoff(context, branch, found).await;
            eprintln!("{}", handoff_report(&handoff));
            let handed = match (&handoff, &row) {
                (Ok(Handoff::Delivered), Some((slug, Some(head)))) => {
                    Some(wt_board::RestackHandoff {
                        slug: slug.clone(),
                        head: head.clone(),
                        reason: found_text.to_owned(),
                        at_ms: now_ms(),
                    })
                }
                _ => None,
            };
            let note = match &handoff {
                Ok(Handoff::Delivered) => "handed to its agent".to_owned(),
                Ok(Handoff::Unconfirmed) => "may have reached its agent".to_owned(),
                Err(error) => format!("could not hand it to its agent ({error:#})"),
            };
            (note, handed)
        }
    };
    record(context, branch, None, Some(format!("{found_text}; {note}"))).await;
    (note, handed)
}

/// The slug and head of the local worktree on `branch`.
async fn local_row(context: &AppContext, branch: &str) -> Option<(String, Option<String>)> {
    let rows = context
        .repository
        .inventory(&context.cancellation)
        .await
        .ok()?;
    rows.into_iter()
        .find(|row| {
            !row.is_main
                && row.target.branch == branch
                && matches!(row.target.location(), wt_core::WorktreeLocation::Local)
        })
        .map(|row| (row.target.slug().to_owned(), row.head_sha))
}

/// The latest handoff an earlier restack made to `slug` for the same stop
/// at the same head, when no session of that worktree was active since it
/// was delivered. Anything unreadable is no evidence: the note is sent.
async fn unanswered_handoff(
    context: &AppContext,
    slug: &str,
    head: &str,
    reason: &str,
) -> Option<wt_board::RestackHandoff> {
    let runs = wt_app_core::actions::service(context)
        .ok()?
        .list_runs(200)
        .await
        .ok()?;
    let previous = runs
        .iter()
        .filter(|run| {
            run.meta.action_id == ACTION_ID
                && run.meta.status != wt_actions::ActionRunStatus::Running
        })
        .filter_map(|run| run.meta.extra.get("outcomeData"))
        .filter_map(|data| {
            serde_json::from_value::<Vec<wt_board::RestackHandoff>>(data.clone()).ok()
        })
        .flatten()
        .filter(|handoff| handoff.slug == slug && handoff.head == head && handoff.reason == reason)
        .max_by_key(|handoff| handoff.at_ms)?;
    match wt_app_core::harness::last_activity_ms(context, slug).await {
        Ok(active) => active
            .is_none_or(|active| active <= previous.at_ms)
            .then_some(previous),
        Err(_) => None,
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// How a conflict stop reads on its row.
use wt_core::feed::CONFLICT_LABEL;

/// The restack itself. An idle restack (`S`) first
/// waits for one of a few slots, so a whole board queued at once restacks a
/// few stacks at a time, and rechecks its witness under the stack's locks.
/// The slot is released before any handoff.
async fn run(
    context: &AppContext,
    branch: &str,
    idle_members: Option<Vec<IdleMember>>,
    kept: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<RestackOutcome> {
    let service = stack_service(context);
    let mut event = |event| match event {
        StackEvent::Log(message) => println!("{message}"),
        StackEvent::Attention(message) => eprintln!("attention: {message}"),
    };
    let _slot = match &idle_members {
        Some(_) => Some(idle_slot(context).await?),
        None => None,
    };
    let options = RestackOptions {
        guard: idle_members.map(|members| idle_guard_with(context.clone(), members, kept)),
        ..RestackOptions::default()
    };
    Ok(service
        .restack(branch, options, &context.cancellation, &mut event)
        .await?)
}

/// How many idle restacks run at once among every wt sharing this lock
/// directory (one installation on a machine); the rest wait for a slot,
/// shown on their rows as a running restack.
pub const IDLE_RESTACK_SLOTS: std::num::NonZeroUsize =
    std::num::NonZeroUsize::new(2).expect("nonzero");

async fn idle_slot(context: &AppContext) -> Result<wt_platform::lock::MachineSlot> {
    let slots = wt_platform::lock::MachineSlots::open(
        &context.config.paths.lock_dir,
        "idle-restack",
        IDLE_RESTACK_SLOTS,
    )
    .await?;
    if let Some(slot) = slots.try_acquire()? {
        return Ok(slot);
    }
    println!(
        "waiting for a restack slot ({} idle restacks run at a time)",
        IDLE_RESTACK_SLOTS
    );
    Ok(slots.acquire(&context.cancellation).await?)
}

/// The recheck an idle restack makes under its stack's locks: every row
/// its confirmation showed is still in the stack, no agent is at work and
/// no action runs in any locked checkout (a row stacked since, or a landed
/// one the chain still holds, is checked too), and every row shown is still
/// at the head it showed. Each checkout's gate is taken first and held until
/// the restack ends, so no wt delivery or action start reaches a checkout
/// being rewritten, and nothing read after it can change but by hand.
#[cfg(test)]
fn idle_guard(context: AppContext, members: Vec<IdleMember>) -> wt_stack::RestackGuard {
    idle_guard_with(context, members, std::sync::Arc::default())
}

/// [`idle_guard`], setting `kept` when it refuses because an agent is at
/// work or an action runs in a member: the stack is kept on purpose.
fn idle_guard_with(
    context: AppContext,
    members: Vec<IdleMember>,
    kept: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> wt_stack::RestackGuard {
    wt_stack::RestackGuard(std::sync::Arc::new(move |locked: Vec<String>| {
        let context = context.clone();
        let members = members.clone();
        let kept = kept.clone();
        let keep = move || kept.store(true, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if let Some(gone) = members.iter().find(|member| !locked.contains(&member.slug)) {
                return Err(format!(
                    "{} left the stack since it was shown; nothing was restacked",
                    gone.slug
                ));
            }
            let mut holds: wt_stack::GuardHolds = Vec::new();
            for slug in &locked {
                match wt_app_core::harness::hold_idle_agents(&context, slug).await {
                    Ok(Ok(hold)) => {
                        for attached in &hold.attached {
                            println!(
                                "{attached}: a terminal is attached; its agent's turn is over"
                            );
                        }
                        holds.extend(hold.guards);
                    }
                    Ok(Err(why)) => {
                        keep();
                        return Err(format!(
                            "an agent is at work in {slug} ({why}); nothing was restacked"
                        ));
                    }
                    Err(error) => {
                        return Err(format!(
                            "could not tell whether an agent is at work in {slug} ({error:#}); nothing was restacked"
                        ));
                    }
                }
            }
            // The root's action is this restack itself.
            let root = members.first().map(|member| member.slug.as_str());
            let actions = wt_app_core::actions::service(&context).map_err(|error| {
                format!("could not read action runs ({error:#}); nothing was restacked")
            })?;
            for slug in locked.iter().filter(|slug| Some(slug.as_str()) != root) {
                match actions.has_live_run(slug, &context.cancellation).await {
                    Ok(false) => {}
                    Ok(true) => {
                        keep();
                        return Err(format!(
                            "an action is running in {slug}; nothing was restacked"
                        ));
                    }
                    Err(error) => {
                        return Err(format!(
                            "could not tell whether an action runs in {slug} ({error}); nothing was restacked"
                        ));
                    }
                }
            }
            let inventory = context
                .repository
                .inventory(&context.cancellation)
                .await
                .map_err(|error| {
                    format!("could not read the worktrees ({error:#}); nothing was restacked")
                })?;
            for member in &members {
                let head = inventory
                    .iter()
                    .find(|record| !record.is_main && record.target.slug() == member.slug)
                    .and_then(|record| record.head_sha.as_deref());
                if head != Some(member.head.as_str()) {
                    return Err(format!(
                        "{} moved since it was shown; nothing was restacked",
                        member.slug
                    ));
                }
            }
            Ok(holds)
        })
    }))
}

/// Queue one idle restack per stack an `S` confirmation listed, each from
/// its root and through the same validation `R` uses, after checking that
/// every member is still there at the head shown.
pub async fn start_idle(
    context: &AppContext,
    units: Vec<wt_board::RestackUnit>,
    github: Option<&Confirmed<GithubData>>,
    board: Option<&Board>,
) -> Result<UiReply> {
    let inventory = context.repository.inventory(&context.cancellation).await?;
    let mut started = Vec::new();
    let mut skipped = Vec::new();
    let mut uncertain = Vec::new();
    for unit in units {
        let Some(root) = unit.root() else {
            continue;
        };
        // A stop its agent has not answered would only stop again.
        if let Some(board) = board
            && let Some(handoff) = unit.members.iter().find_map(|member| {
                let row = board.rows.iter().find(|row| row.key == member.key)?;
                wt_board::RestackHandoff::unanswered(board, row)
            })
        {
            skipped.push(format!(
                "{}: {} already handed to its agent ({})",
                root.key, handoff.slug, handoff.reason
            ));
            continue;
        }
        let mut changed = None;
        let mut members = Vec::new();
        for member in &unit.members {
            let Some(shown) = member.head.as_deref() else {
                // No head was shown, so nothing could be compared later.
                changed = Some(format!("{}'s head was not read", member.key));
                break;
            };
            match inventory.iter().find(|record| {
                !record.is_main && wt_core::worktree_target_key(&record.target) == member.key
            }) {
                None => changed = Some(format!("{} is gone", member.key)),
                Some(record) if record.head_sha.as_deref() != Some(shown) => {
                    changed = Some(format!("{} moved since it was shown", member.key));
                }
                Some(record) => members.push(IdleMember {
                    slug: record.target.slug().to_owned(),
                    head: shown.to_owned(),
                }),
            }
            if changed.is_some() {
                break;
            }
        }
        if let Some(why) = changed {
            skipped.push(format!("{}: {why}", root.key));
            continue;
        }
        let row = match validate(context, &root.key, github, board).await {
            Ok(row) => row,
            Err(error) => {
                skipped.push(format!("{}: {error:#}", root.key));
                continue;
            }
        };
        let reply = enqueue(context, &root.key, &row, Some(&members)).await?;
        if reply.failed {
            skipped.push(format!("{}: {}", root.key, reply.message));
        } else if reply.outcome == Some(wt_board::ReplyOutcome::Uncertain) {
            uncertain.push(format!("{}: {}", root.key, reply.message));
        } else {
            started.push(root.key.clone());
        }
    }
    Ok(idle_reply(&started, &skipped, &uncertain))
}

/// One notice, every count first: what was queued, what was skipped and
/// why, and what may or may not have started.
fn idle_reply(started: &[String], skipped: &[String], uncertain: &[String]) -> UiReply {
    let mut sentences = Vec::new();
    if !started.is_empty() {
        sentences.push(format!(
            "Restacking {} stack{} ({} at a time; progress and any handoff to an agent are on each row)",
            started.len(),
            if started.len() == 1 { "" } else { "s" },
            IDLE_RESTACK_SLOTS
        ));
    }
    if !skipped.is_empty() {
        sentences.push(format!("Skipped {}: {}", skipped.len(), bounded(skipped)));
    }
    if !uncertain.is_empty() {
        sentences.push(format!(
            "{} may have started: {}",
            uncertain.len(),
            bounded(uncertain)
        ));
    }
    let message = if sentences.is_empty() {
        "No stacks to restack".to_owned()
    } else {
        sentences.join(". ")
    };
    if !uncertain.is_empty() {
        return UiReply::uncertain(message);
    }
    if started.is_empty() {
        return if skipped.is_empty() {
            UiReply::no_change(message)
        } else {
            UiReply::failure(message)
        };
    }
    UiReply {
        notice: !skipped.is_empty(),
        ..UiReply::message(message)
    }
}

/// `a: why; b: why; +3 more`.
fn bounded(items: &[String]) -> String {
    const NAMED: usize = 5;
    let mut text = items
        .iter()
        .take(NAMED)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    if items.len() > NAMED {
        text.push_str(&format!("; +{} more", items.len() - NAMED));
    }
    text
}

/// What the restack engine found where it stopped, for the agent there.
enum Found<'a> {
    Conflict {
        detail: &'a str,
        backup_ref: &'a str,
    },
    Stuck {
        reason: wt_stack::StuckReason,
        error: &'a str,
    },
}

/// Start or message the agent of the worktree on `branch` with the restack
/// skill and what the engine found there.
async fn handoff(context: &AppContext, branch: &str, found: &Found<'_>) -> Result<Handoff> {
    // Finding the failing checkout needs the listing, not a status of every
    // checkout: `inventory_status` here read the whole fleet on every
    // conflict.
    let inventory = context.repository.inventory(&context.cancellation).await?;
    let Some(record) = inventory.iter().find(|record| {
        !record.is_main
            && record.target.branch == branch
            && matches!(record.target.location(), wt_core::WorktreeLocation::Local)
    }) else {
        bail!("the failing local worktree is no longer present")
    };
    let slug = record.target.slug();
    let state = context
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    if state["removals"].get(slug).is_some() || !std::path::Path::new(&record.target.path).is_dir()
    {
        bail!("the failing worktree is gone or being cleaned")
    }
    let lock = FileLock::try_acquire(
        &context.config.paths.lock_dir,
        slug,
        "handoff restack conflict",
    )
    .await?
    .context("the failing worktree is busy")?;
    drop(lock);

    let harness = AppHarness::new(context);
    let routes = harness.routes(context).await?;
    let route = routes
        .iter()
        .find(|route| {
            !route.target.remote
                && route.target.slug == slug
                && route.target.branch.as_deref() == Some(branch)
        })
        .context("the failing worktree has no local harness route")?;
    let selected = route
        .choice
        .selected
        .context("could not inspect the wt tmux session registry")?;
    let text = handoff_text(selected, found);
    let record = wt_app_core::harness::MessageRecord {
        from: Some("wt"),
        text: None,
    };
    let outcome = harness
        .send_recorded(route, &text, None, false, record, context)
        .await
        .context("send /restack conflict handoff")?;
    classify_handoff(outcome)
}

/// What is known about the conflict handoff after its one send attempt.
#[derive(Debug, PartialEq, Eq)]
enum Handoff {
    Delivered,
    /// The message may have reached the session. Enqueue is not idempotent,
    /// so this is reported and never retried.
    Unconfirmed,
}

fn classify_handoff(outcome: wt_harness::HarnessMessageOutcome) -> Result<Handoff> {
    use wt_harness::{ClaudeMessageOutcome, CodexMessageOutcome, HarnessMessageOutcome};
    match outcome {
        HarnessMessageOutcome::Claude(ClaudeMessageOutcome::Sent {
            delivered: Some(true),
            ..
        })
        | HarnessMessageOutcome::Codex(
            CodexMessageOutcome::Queued(_)
            | CodexMessageOutcome::CliQueued { .. }
            | CodexMessageOutcome::Terminal {
                delivered: Some(true),
                ..
            },
        )
        | HarnessMessageOutcome::OpenCode(_)
        | HarnessMessageOutcome::Pi(_) => Ok(Handoff::Delivered),
        HarnessMessageOutcome::Claude(ClaudeMessageOutcome::Sent {
            delivered: None, ..
        })
        | HarnessMessageOutcome::Codex(
            CodexMessageOutcome::Terminal {
                delivered: None, ..
            }
            | CodexMessageOutcome::Ambiguous { .. },
        ) => Ok(Handoff::Unconfirmed),
        HarnessMessageOutcome::Claude(ClaudeMessageOutcome::Sent {
            delivered: Some(false),
            ..
        })
        | HarnessMessageOutcome::Codex(
            CodexMessageOutcome::Terminal {
                delivered: Some(false),
                ..
            }
            | CodexMessageOutcome::NeedsTerminalFallback { .. }
            | CodexMessageOutcome::Failed { .. },
        ) => bail!("the harness did not confirm delivery"),
        HarnessMessageOutcome::Claude(ClaudeMessageOutcome::Failed {
            reason,
            maybe_submitted: true,
        }) => bail!("delivery is uncertain ({reason}); not retrying to avoid duplicates"),
        HarnessMessageOutcome::Claude(ClaudeMessageOutcome::Failed {
            reason,
            maybe_submitted: false,
        }) => bail!("{reason}"),
    }
}

/// The single line the worker prints about the handoff.
fn handoff_report(handoff: &Result<Handoff>) -> String {
    match handoff {
        Ok(Handoff::Delivered) => {
            "sent /restack recovery instructions to the failing worktree".into()
        }
        Ok(Handoff::Unconfirmed) => "/restack recovery instructions may have reached the failing worktree; not retrying to avoid duplicates, check that worktree's session".into(),
        Err(error) => format!(
            "could not hand off /restack recovery ({error:#}); resolve in that worktree manually"
        ),
    }
}

fn worker_command(
    executable: &std::path::Path,
    branch: &str,
    idle: Option<&[IdleMember]>,
) -> Vec<String> {
    let mut command = vec![
        executable.to_string_lossy().into_owned(),
        "_restack-worker".into(),
        "--branch".into(),
        branch.to_owned(),
    ];
    if let Some(members) = idle {
        command.push("--idle-members".into());
        command.push(
            members
                .iter()
                .map(IdleMember::arg)
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    command
}

fn handoff_text(harness: wt_core::HarnessId, found: &Found<'_>) -> String {
    let prefix = match harness {
        wt_core::HarnessId::Claude => "/",
        wt_core::HarnessId::Codex => "$",
        wt_core::HarnessId::Opencode => "@",
        wt_core::HarnessId::Pi => "/skill:",
    };
    let body = match found {
        Found::Conflict { detail, backup_ref } => format!(
            "wt's restack engine just bailed on this worktree: {detail}. The pre-rebase tip is backed up at {backup_ref}. Resolve the conflict and finish the restack."
        ),
        Found::Stuck { reason, error } => {
            let next = match reason {
                wt_stack::StuckReason::Dirty => {
                    "Nothing was rewritten. Commit the work that belongs on this branch (or stash what does not), then finish the restack and push."
                }
                wt_stack::StuckReason::MidRebase => {
                    "Nothing was rewritten. Finish or abort that rebase, then finish the restack and push."
                }
                wt_stack::StuckReason::NoAnchor => {
                    "Nothing was rewritten. Work out which base this branch belongs on (it may have no commits of its own), then finish the restack and push."
                }
                wt_stack::StuckReason::Push => {
                    "The stack may already be rebased here locally, and origin still holds what this checkout last fetched. Find out why the push was refused (permissions, a hook, a branch rule) and fix what it reports, then run wt restack again to push. Do not bypass a hook (--no-verify) or change branch protection to get it through; if a hook or rule refuses on purpose and you cannot fix what it reports, stop and report."
                }
                // Never handed off; said in case a caller does.
                wt_stack::StuckReason::OriginMoved => {
                    "Origin could not be shown to hold only this checkout's work. Find out what it holds, and merge in anything that is not yours, before anything else."
                }
            };
            format!(
                "wt restacked this stack (idle restack) and stopped at this worktree: {}. {error}. {next}",
                reason.found()
            )
        }
    };
    format!(
        "{prefix}restack\n\n{body} Never force-push over commits on origin that this checkout never had."
    )
}

fn stack_service(context: &AppContext) -> StackService {
    let github = GithubClient::new(
        context.processes.clone(),
        context.config.paths.main_clone.clone(),
        GithubOptions::from_config(&context.config, false),
    );
    let config = StackConfig {
        main_clone: context.config.paths.main_clone.clone(),
        lock_dir: context.config.paths.lock_dir.clone(),
        trunk_branch: context.config.branch.base.clone(),
        fetch_options: crate::origin::options(context),
        state: StateConfig {
            path: context.config.paths.state_db.clone(),
            identity: RepositoryIdentity::new(
                context.config.repo_id.clone(),
                context.config.repo_path.to_string_lossy(),
            ),
        },
    };
    StackService::new(
        config,
        (*context.repository).clone(),
        context.processes.clone(),
        github,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        Found, Handoff, classify_handoff, handoff_report, handoff_text, idle_reply, worker_command,
    };
    use std::path::Path;
    use wt_harness::{CodexMessageOutcome, HarnessMessageOutcome};

    #[test]
    fn ambiguous_handoff_is_reported_once_and_not_as_sent() {
        let ambiguous = classify_handoff(HarnessMessageOutcome::Codex(
            CodexMessageOutcome::Ambiguous {
                reason: "lost reply".into(),
            },
        ));
        assert_eq!(ambiguous.as_ref().ok(), Some(&Handoff::Unconfirmed));
        let report = handoff_report(&ambiguous);
        assert_eq!(report.lines().count(), 1);
        assert!(report.contains("may have reached"), "{report}");
        assert!(!report.starts_with("sent "), "{report}");

        let queued = classify_handoff(HarnessMessageOutcome::Codex(
            CodexMessageOutcome::CliQueued {
                thread_id: "thread".into(),
            },
        ));
        assert_eq!(queued.as_ref().ok(), Some(&Handoff::Delivered));
        assert!(handoff_report(&queued).starts_with("sent /restack"));

        let failed = classify_handoff(HarnessMessageOutcome::Codex(CodexMessageOutcome::Failed {
            reason: "no session".into(),
        }));
        assert!(handoff_report(&failed).starts_with("could not hand off"));
    }

    #[test]
    fn worker_receives_branch_as_one_literal_argument() {
        let args = worker_command(Path::new("/opt/wt"), "topic/a; echo unsafe", None);
        assert_eq!(
            args,
            vec![
                "/opt/wt".to_owned(),
                "_restack-worker".to_owned(),
                "--branch".to_owned(),
                "topic/a; echo unsafe".to_owned()
            ]
        );
    }

    #[test]
    fn conflict_handoff_uses_the_selected_harness_skill_prefix_and_backup() {
        let found = Found::Conflict {
            detail: "conflict",
            backup_ref: "backup/x",
        };
        let claude = handoff_text(wt_core::HarnessId::Claude, &found);
        let codex = handoff_text(wt_core::HarnessId::Codex, &found);
        assert!(claude.starts_with("/restack\n"));
        assert!(codex.starts_with("$restack\n"));
        assert!(claude.contains("backup/x"));
        assert!(claude.contains("Resolve the conflict and finish the restack."));
    }

    /// An idle restack's worker carries the rows its confirmation showed,
    /// at the heads it showed.
    #[test]
    fn an_idle_worker_carries_the_members_it_was_shown() {
        let members = [member("root", "aaa"), member("child", "bbb")];
        let args = worker_command(Path::new("/opt/wt"), "topic/root", Some(&members));
        assert_eq!(&args[4..], ["--idle-members", "root=aaa,child=bbb"]);
        assert_eq!(super::IdleMember::parse("child=bbb").unwrap(), members[1]);
        assert!(super::IdleMember::parse("child").is_err());
    }

    fn member(slug: &str, head: &str) -> super::IdleMember {
        super::IdleMember {
            slug: slug.into(),
            head: head.into(),
        }
    }

    /// Each state the engine stops in, other than a conflict, says what it
    /// found and what the agent should do next.
    #[test]
    fn a_stuck_handoff_says_exactly_what_was_found() {
        use wt_stack::StuckReason as Reason;
        for (reason, found, next) in [
            (
                Reason::Dirty,
                "uncommitted or untracked changes",
                "Commit the work",
            ),
            (
                Reason::MidRebase,
                "a rebase was left mid-way",
                "Finish or abort that rebase",
            ),
            (
                Reason::NoAnchor,
                "could not find where the branch forks",
                "may have no commits of its own",
            ),
            (
                Reason::Push,
                "could not be pushed",
                "Do not bypass a hook (--no-verify)",
            ),
        ] {
            let text = handoff_text(
                wt_core::HarnessId::Pi,
                &Found::Stuck {
                    reason,
                    error: "the engine's own words",
                },
            );
            assert!(text.starts_with("/skill:restack\n\n"), "{text}");
            assert!(text.contains(found), "{reason:?}: {text}");
            assert!(text.contains("the engine's own words"), "{text}");
            assert!(text.contains(next), "{reason:?}: {text}");
            assert!(text.contains("push"), "{text}");
            assert!(
                text.ends_with(
                    "Never force-push over commits on origin that this checkout never had."
                ),
                "{text}"
            );
        }
        // Someone else's commits on origin are reported, never handed off.
        assert!(!Reason::OriginMoved.hand_off());
        assert!(
            [
                Reason::Dirty,
                Reason::MidRebase,
                Reason::NoAnchor,
                Reason::Push
            ]
            .iter()
            .all(|reason| reason.hand_off())
        );
    }

    #[test]
    fn the_idle_restack_notice_counts_first() {
        let skipped = (0..7)
            .map(|index| format!("row{index}: an agent is working"))
            .collect::<Vec<_>>();
        let reply = idle_reply(&["a".into(), "b".into()], &skipped, &[]);
        assert!(
            reply
                .message
                .starts_with("Restacking 2 stacks (2 at a time"),
            "{}",
            reply.message
        );
        assert!(
            reply
                .message
                .contains(". Skipped 7: row0: an agent is working")
        );
        assert!(reply.message.ends_with("; +2 more"), "{}", reply.message);
        assert!(reply.notice && !reply.failed);
        // Nothing could start: that is a failure, said with why.
        let reply = idle_reply(&[], &skipped[..1], &[]);
        assert!(reply.failed);
        assert_eq!(reply.message, "Skipped 1: row0: an agent is working");
        // A start that may have happened is never sent again.
        let reply = idle_reply(&[], &[], &["c: lost reply".into()]);
        assert_eq!(reply.outcome, Some(wt_board::ReplyOutcome::Uncertain));
    }

    /// The recheck under the stack's locks refuses a stack a shown row has
    /// left, before it reads any agent, and nothing is restacked.
    #[tokio::test]
    async fn an_idle_restack_refuses_a_stack_a_shown_row_left() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let guard = super::idle_guard(
            fixture.ctx.clone(),
            vec![member("one", "x"), member("gone", "y")],
        );
        let refused = (guard.0)(vec!["one".into()]).await.err().unwrap();
        assert_eq!(
            refused,
            "gone left the stack since it was shown; nothing was restacked"
        );
        fixture.close().await.unwrap();
    }

    /// The witness the host compares before it queues anything: a member
    /// gone or at another head skips its stack, and the notice says so.
    #[tokio::test]
    async fn a_stack_that_changed_since_it_was_shown_is_skipped_not_started() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let unit = |key: &str, head: &str| wt_board::RestackUnit {
            members: vec![wt_board::RestackMember {
                key: key.into(),
                branch: format!("feature/{key}"),
                head: Some(head.into()),
            }],
        };
        let reply = super::start_idle(
            &fixture.ctx,
            vec![unit("one", "not-its-head"), unit("missing", "x")],
            None,
            None,
        )
        .await
        .unwrap();
        assert!(reply.failed, "{reply:?}");
        assert_eq!(
            reply.message,
            "Skipped 2: one: one moved since it was shown; missing: missing is gone"
        );
        fixture.close().await.unwrap();
    }

    /// At most this many idle restacks run at once on a machine.
    #[tokio::test]
    async fn idle_restacks_share_a_bounded_set_of_machine_slots() {
        let dir = tempfile::tempdir().unwrap();
        let slots = wt_platform::lock::MachineSlots::open(
            dir.path(),
            "idle-restack",
            super::IDLE_RESTACK_SLOTS,
        )
        .await
        .unwrap();
        let held = (0..super::IDLE_RESTACK_SLOTS.get())
            .map(|_| slots.try_acquire().unwrap().unwrap())
            .collect::<Vec<_>>();
        assert!(slots.try_acquire().unwrap().is_none());
        drop(held);
        assert!(slots.try_acquire().unwrap().is_some());
    }

    /// The worker an `S` confirmation queues takes an idle-restack slot
    /// before anything else, and installs the recheck: with a Claude Code
    /// agent at work in the checkout it refuses, naming why, and the branch
    /// keeps its head.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_worker_waits_for_a_slot_and_refuses_under_a_working_agent() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-idle-worker-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let context = fixture.ctx.clone();
        let head = || async {
            context
                .repository
                .inventory(&context.cancellation)
                .await
                .unwrap()
                .into_iter()
                .find(|record| record.target.slug() == "one")
                .and_then(|record| record.head_sha)
                .unwrap()
        };
        let before = head().await;
        let members = || Some(vec![member("one", &before)]);
        // Every slot taken: the worker waits.
        let slots = wt_platform::lock::MachineSlots::open(
            &context.config.paths.lock_dir,
            "idle-restack",
            super::IDLE_RESTACK_SLOTS,
        )
        .await
        .unwrap();
        let held = (0..super::IDLE_RESTACK_SLOTS.get())
            .map(|_| slots.try_acquire().unwrap().unwrap())
            .collect::<Vec<_>>();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(500),
                super::run(&context, "feature/one", members(), Default::default()),
            )
            .await
            .is_err(),
            "the worker ran without a slot"
        );
        drop(held);
        // A Claude Code session whose registry says it works.
        let tmux = wt_tmux::TmuxClient::new(
            context.processes.clone(),
            wt_tmux::TmuxServer::named(context.config.tmux.socket.clone()),
        );
        let cancel = &context.cancellation;
        tmux.create_session(
            &wt_tmux::CreateSession {
                name: "one".into(),
                cwd: context.cwd.clone(),
                command: vec![
                    "bash".into(),
                    "-c".into(),
                    "exec -a claude sleep 300".into(),
                ],
                width: None,
                height: None,
            },
            cancel,
        )
        .await
        .unwrap();
        let live = tmux
            .list_sessions(cancel)
            .await
            .unwrap()
            .into_iter()
            .find(|session| session.name == "one")
            .unwrap();
        let pane = tmux.list_panes(&live.id, cancel).await.unwrap()[0]
            .pid
            .unwrap();
        let cwd = std::fs::canonicalize(&context.cwd).unwrap();
        let registry = context.home.join(".claude").join("sessions");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(
            registry.join(format!("{pane}.json")),
            serde_json::json!({"pid": pane,
                "sessionId": wt_harness::claude_session_id(&cwd, None), "cwd": cwd,
                "name": "one", "status": "busy", "startedAt": 1, "updatedAt": 2})
            .to_string(),
        )
        .unwrap();
        let kept = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let outcome = super::run(&context, "feature/one", members(), kept.clone()).await;
        fixture.close().await.unwrap();
        let outcome = outcome.unwrap();
        assert_eq!(
            outcome,
            wt_stack::RestackOutcome::Refused {
                error: "an agent is at work in one (one: working); nothing was restacked".into()
            }
        );
        // Kept on purpose: the worker records it as skipped, not failed.
        assert!(kept.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(head().await, before);
    }

    /// A headless action running in another checkout of the stack refuses
    /// the restack under its locks; the root's own action is the restack.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_action_running_in_a_member_refuses_the_restack() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-idle-action-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let context = fixture.ctx.clone();
        let heads = context
            .repository
            .inventory(&context.cancellation)
            .await
            .unwrap();
        let head = |slug: &str| {
            heads
                .iter()
                .find(|record| record.target.slug() == slug)
                .and_then(|record| record.head_sha.clone())
                .unwrap()
        };
        let guard = super::idle_guard(context.clone(), vec![member("one", &head("one"))]);
        let locked = || vec!["one".to_owned(), "two".to_owned()];
        let worker = |slug: &str| {
            let key = wt_actions::worker_lock_key(&context.config.paths.log_dir, slug);
            let dir = context.config.paths.lock_dir.clone();
            async move {
                wt_platform::lock::FileLock::try_acquire(&dir, &key, "test action worker")
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        // The root's own run does not count.
        let own = worker("one").await;
        assert!((guard.0)(locked()).await.is_ok());
        let other = worker("two").await;
        assert_eq!(
            (guard.0)(locked()).await.err().unwrap(),
            "an action is running in two; nothing was restacked"
        );
        // The heads are compared last: with a moved head and a running
        // action, the action is what refuses.
        let kept = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let moved = super::idle_guard_with(
            context.clone(),
            vec![member("one", "not-its-head")],
            kept.clone(),
        );
        assert_eq!(
            (moved.0)(locked()).await.err().unwrap(),
            "an action is running in two; nothing was restacked"
        );
        assert!(kept.swap(false, std::sync::atomic::Ordering::SeqCst));
        drop((own, other));
        assert_eq!(
            (moved.0)(locked()).await.err().unwrap(),
            "one moved since it was shown; nothing was restacked"
        );
        // A stale confirmation is a failure the row shows, not a kept stack.
        assert!(!kept.load(std::sync::atomic::Ordering::SeqCst));
        fixture.close().await.unwrap();
    }
}
