use anyhow::{Context, Result, bail};
use std::time::{Duration, Instant};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::Arc,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use wt_app_core::host_errors::{Notice, error_reply};
use wt_app_core::lanes::{Admission, Lane, cleanup_lane, lane_on_board, lanes_conflict};
use wt_runtime::TaskScope;
use wt_tui::UiReply;

use crate::terminal_hub::{HubInput, HubPort, Incoming, TerminalHub, TerminalId, TerminalLink};

use wt_app_core::context::AppContext;

/// Commands serialize only where their resources conflict and drain on shutdown.
/// Independent operations retain capacity while lifecycle jobs are running.
/// Services own their own cancellation and irreversible commit boundaries.
pub struct Controller {
    task: JoinHandle<()>,
    cancel: CancellationToken,
    automations: Arc<wt_sources::automation_source::AutomationDrain>,
    hub: TerminalHub,
}

struct RunningAction {
    lane: Lane,
    /// The terminal that asked; only it hears about this request.
    terminal: Arc<TerminalLink>,
    request_id: u64,
    generation: u64,
    name: Cow<'static, str>,
    target: Option<String>,
    pr: Option<u64>,
    /// When the controller accepted the request. Progress counts from here.
    started: Instant,
    /// When the request left the queue and began to run.
    admitted: Instant,
    preparation: bool,
    /// Sent by the terminal on its own; see [`Queued::background`].
    background: bool,
    /// Stops a cancellable request when its terminal leaves.
    cancellation: Option<CancellationToken>,
}

/// A request waiting for its lane.
struct Queued {
    request: wt_tui::UiRequest,
    terminal: Arc<TerminalLink>,
    accepted_at: Instant,
    /// Sent by the terminal on its own (a prefetch, an overlay refresh).
    /// Counted apart from the user's requests so neither crowds out the other.
    background: bool,
    /// Its place in its terminal's queue bound, given back when it leaves
    /// the queue.
    _room: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Queued {
    /// What a departing terminal or a shutdown drops before it starts:
    /// reads and session entry. Accepted writes stay queued and run.
    fn stops_unstarted(&self) -> bool {
        self.background || self.request.action.is_cancellable()
    }

    /// Whether this waits for its own terminal's screen. Once that terminal
    /// has left, it has nowhere to run (a perf investigation, a managed
    /// sign-in), cancellable or not.
    fn on_own_screen(&self, lane: &Lane) -> bool {
        matches!(lane, Lane::Terminal(_, _, on) if *on == self.terminal.id.get())
    }
}

#[derive(Clone)]
struct ActionLogContext {
    terminal: u64,
    operation_id: u64,
    operation: Cow<'static, str>,
    host: String,
    target: Option<String>,
    pr: Option<u64>,
}

impl ActionLogContext {
    fn for_action(
        terminal: TerminalId,
        operation_id: u64,
        action: &wt_tui::UiAction,
        lane: &Lane,
    ) -> Self {
        Self {
            terminal: terminal.get(),
            operation_id,
            operation: action_name(action),
            host: lane_host(lane).to_owned(),
            target: action_target(action),
            pr: action_pr(action),
        }
    }
}

impl Controller {
    /// Attaches terminals to this controller.
    pub fn hub(&self) -> &TerminalHub {
        &self.hub
    }

    pub async fn shutdown(self) -> Result<()> {
        // The controller reports the exact accepted operations it is draining.
        // Do not impose a second deadline here: accepted writes own their
        // timeout and commit boundary and cannot safely be cancelled by UI quit.
        let result = self.task.await;
        let automations = self.automations.shutdown().await;
        self.cancel.cancel();
        result.context("action controller exited")?;
        automations
    }
}

/// Start the controller. It serves the terminals attached through
/// [`Controller::hub`], none at first, and runs until the scope's token is
/// cancelled and the work it accepted has drained.
pub fn start(
    scope: &TaskScope,
    mut context: AppContext,
    fleet: crate::remote_board::Fleet,
) -> Controller {
    let shutdown = scope.token();
    let cancel = fleet.local.context.cancellation.clone();
    let automations = fleet.local.sources.automation_drain.clone();
    context.cancellation = cancel.clone();
    let context = Arc::new(context);
    let fleet = Arc::new(fleet);
    let (hub, port) = TerminalHub::new();
    let task_hub = hub.clone();
    let task = scope.spawn(async move {
        let hub = task_hub;
        let HubPort { mut input, views: mut merged_views } = port;
        let mut pending = VecDeque::<(Lane, Queued)>::new();
        let mut busy = Admission::default();
        let mut running = tokio::task::JoinSet::new();
        let mut task_lanes = HashMap::new();
        let mut progress_tick = Box::pin(tokio::time::sleep(Duration::from_secs(3)));
        let mut failed_lanes = BTreeSet::new();
        let mut perf_revision = merged_views.borrow().perf_revision;
        let mut draining = false;
        let router = EventRouter::default();
        // One task per attached terminal, ended with the controller.
        let mut pumps = tokio::task::JoinSet::new();
        // Terminals whose request channels may still hold requests: a
        // shutdown drains them before it ends.
        let mut streams = BTreeSet::<TerminalId>::new();
        loop {
            while let Some((lane, queued)) = take_available(&mut pending, &busy) {
                // The terminal may have left after this was queued and
                // before its `Detached` arrived: the screen it waits for
                // frees as that terminal's session ends.
                if queued.terminal.is_gone() && queued.on_own_screen(&lane) {
                    log_unstarted(&lane, &queued, "cancelled");
                    if let Some(cancellation) = &queued.request.cancellation {
                        cancellation.cancel();
                    }
                    continue;
                }
                let Queued { request, terminal, accepted_at, background, _room } = queued;
                drop(_room);
                let wt_tui::UiRequest { id, generation, action: command, cancellation } = request;
                let hold = busy.insert(lane.clone());
                // A remote host's worker schedules the planning of its own
                // removals; here the request only waits for that worker.
                if remote_only(&lane) {
                    hold.durable();
                }
                let operation_cancellation = command
                    .is_cancellable()
                    .then(|| cancellation.unwrap_or_else(|| shutdown.child_token()));
                let mut request_context = (*context).clone();
                if let Some(cancellation) = &operation_cancellation {
                    request_context.cancellation = cancellation.clone();
                }
                let context = Arc::new(request_context);
                let fleet = fleet.clone();
                let replies = terminal.clone();
                let router = router.clone();
                let shutdown = shutdown.clone();
                let task_lane = lane.clone();
                let is_preparation = command.is_preparation();
                let log_context = ActionLogContext::for_action(terminal.id, id, &command, &task_lane);
                let (operation_name, operation_target, operation_pr) =
                    (log_context.operation.clone(), log_context.target.clone(), log_context.pr);
                let worker_cancellation = operation_cancellation.clone();
                let task = running.spawn(async move {
                    let retry = create_retry(&command);
                    let request_replies = RequestReplies::new(replies, router, id, generation);
                    let execution = crate::host_dispatch::execute(
                        &context,
                        &fleet,
                        command,
                        &request_replies,
                        &shutdown,
                        &hold,
                    );
                    let (result, cancelled) = if let Some(cancellation) = worker_cancellation {
                        run_request_or_cancel(&shutdown, &cancellation, execution).await
                    } else {
                        (execution.await, false)
                    };
                    let mut reply = action_reply_with_context(result, retry, Some(&log_context));
                    reply.ui_generation = Some(generation);
                    reply.operation_id = Some(id);
                    (lane, reply, cancelled, request_replies.handoff_started())
                });
                // A request whose terminal already left starts only to be
                // stopped: it is cancellable, or it would not have stayed queued.
                if terminal.is_gone() && let Some(cancellation) = &operation_cancellation {
                    cancellation.cancel();
                }
                task_lanes.insert(task.id(), RunningAction {
                    lane: task_lane,
                    terminal,
                    request_id: id,
                    generation,
                    name: operation_name,
                    target: operation_target,
                    pr: operation_pr,
                    started: accepted_at,
                    admitted: Instant::now(),
                    preparation: is_preparation,
                    background,
                    cancellation: operation_cancellation,
                });
            }
            hub.set_in_flight(pending.len() + running.len());
            if draining && streams.is_empty() && pending.is_empty() && running.is_empty() { break; }
            tokio::select! {
                biased;
                _ = shutdown.cancelled(), if !draining => {
                    draining = true;
                    hub.close();
                    progress_tick.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(3));
                    // Pending menus, session entry and background reads can
                    // stop before they start. Drop them so shutdown drains
                    // only accepted work.
                    let mut dropped = Vec::new();
                    pending.retain(|(lane, queued)| {
                        let drained = !queued.stops_unstarted();
                        if !drained {
                            log_unstarted(lane, queued, "cancelled");
                            dropped.push((queued.terminal.clone(), queued.request.id, queued.request.generation, queued.background));
                        }
                        drained
                    });
                    // Each is answered as never run: a terminal still
                    // listening (a board of the wt service) settles it
                    // instead of reporting an outcome it cannot know.
                    for (terminal, id, generation, background) in dropped {
                        if id == 0 {
                            continue;
                        }
                        let reply = UiReply::no_change(if background { "" } else { NOT_STARTED_AT_SHUTDOWN });
                        let _ = terminal.deliver(UiReply { operation_id: Some(id), ui_generation: Some(generation), ..reply }).await;
                    }
                },
                finished = running.join_next_with_id(), if !running.is_empty() => match finished {
                    Some(Ok((id, (lane, reply, cancelled, handoff_started)))) => {
                        let active = task_lanes.remove(&id);
                        if let Some(active) = &active {
                            if reply.failed || reply.outcome == Some(wt_tui::ReplyOutcome::Uncertain) {
                                tracing::warn!(
                                    terminal = active.terminal.id.get(),
                                    operation_id = active.request_id,
                                    operation = %active.name,
                                    host = lane_host(&active.lane),
                                    target = active.target.as_deref().unwrap_or("-"),
                                    pr = active.pr,
                                    uncertain = reply.outcome == Some(wt_tui::ReplyOutcome::Uncertain),
                                    "action worker returned a failed or unconfirmed outcome"
                                );
                            }
                            log_request(
                                active.terminal.id,
                                active.request_id,
                                &active.name,
                                active.target.as_deref(),
                                &active.lane,
                                RequestTimes {
                                    queued: active.admitted.saturating_duration_since(active.started),
                                    run: active.admitted.elapsed(),
                                    prepared: handoff_started
                                        .map(|at| at.saturating_duration_since(active.started)),
                                },
                                request_outcome(&reply, cancelled),
                                active.background,
                            );
                        }
                        busy.remove(&lane);
                        let reply = sanitize_reply(reply);
                        if let Some(active) = &active
                            && let Err(reply) = active.terminal.deliver(reply).await
                        {
                            report_unobserved_reply(active, &reply);
                        }
                    },
                    Some(Err(error)) => {
                        tracing::error!(%error, "action worker exited unexpectedly");
                        if let Some(active) = task_lanes.remove(&error.id()) {
                            let reply = worker_panic_reply(&active, &error.to_string());
                            let log_context = ActionLogContext {
                                terminal: active.terminal.id.get(),
                                operation_id: active.request_id,
                                operation: active.name.clone(),
                                host: lane_host(&active.lane).to_owned(),
                                target: active.target.clone(),
                                pr: active.pr,
                            };
                            log_action_outcome(
                                Some(&log_context),
                                &reply,
                                reply.outcome == Some(wt_tui::ReplyOutcome::Uncertain),
                            );
                            log_request(
                                active.terminal.id,
                                active.request_id,
                                &active.name,
                                active.target.as_deref(),
                                &active.lane,
                                RequestTimes {
                                    queued: active.admitted.saturating_duration_since(active.started),
                                    run: active.admitted.elapsed(),
                                    prepared: None,
                                },
                                request_outcome(&reply, false),
                                active.background,
                            );
                            if let Err(reply) = active.terminal.deliver(reply).await {
                                report_unobserved_reply(&active, &reply);
                            }
                            failed_lanes.insert(active.lane.clone());
                            busy.remove(&active.lane);
                            let (skipped, kept): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut pending)
                                .into_iter()
                                .partition(|(queued, _)| lanes_conflict(queued, &active.lane));
                            pending = kept;
                            // Each terminal hears about its own requests only.
                            let mut skipped_by_terminal = BTreeMap::<TerminalId, (Arc<TerminalLink>, usize)>::new();
                            for (lane, queued) in skipped {
                                log_unstarted(&lane, &queued, "failed");
                                skipped_by_terminal.entry(queued.terminal.id).or_insert_with(|| (queued.terminal.clone(), 0)).1 += 1;
                                let reply = UiReply { operation_id: Some(queued.request.id), ..UiReply::failure("Host action worker failed; operation did not start") };
                                if let Err(reply) = queued.terminal.deliver(reply).await {
                                    report_unheard_failure(&queued.terminal, queued.request.id, &action_name(&queued.request.action), &reply);
                                }
                            }
                            for (terminal, skipped) in skipped_by_terminal.into_values() {
                                let _ = terminal.deliver(UiReply::failure(format!("{skipped} queued commands on the failed host were not started. Restart wt before retrying."))).await;
                            }
                        }
                    },
                    None => {},
                },
                // A running request gave capacity back; admit what waited on it.
                _ = busy.changed() => {},
                incoming = input.recv() => match incoming {
                    Some(HubInput::Attach { link, port }) => {
                        // A terminal that attaches during shutdown is
                        // dropped, and sees its replies end.
                        if !draining {
                            streams.insert(link.id);
                            pumps.spawn(hub.pump(link, port, router.clone()));
                        }
                    },
                    Some(HubInput::Request(incoming)) => {
                        let Incoming { link, request, background, permit } = *incoming;
                        if !background && task_lanes.is_empty() && pending.is_empty() {
                            progress_tick.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(3));
                        }
                        let snapshot = (!background).then(|| fleet.board.snapshot());
                        let board = snapshot.as_ref().and_then(|board| board.data()).map(|board| board.as_ref());
                        enqueue(&mut pending, &failed_lanes, link, request, background, permit, board).await;
                    },
                    Some(HubInput::StreamsClosed(terminal)) => {
                        streams.remove(&terminal);
                    },
                    Some(HubInput::Detached(terminal)) => {
                        streams.remove(&terminal);
                        pending.retain(|(lane, queued)| {
                            let kept = queued.terminal.id != terminal
                                || !(queued.stops_unstarted() || queued.on_own_screen(lane));
                            if !kept {
                                log_unstarted(lane, queued, "cancelled");
                                // Whoever holds the request's token (a
                                // client's server) learns it never ran.
                                if let Some(cancellation) = &queued.request.cancellation {
                                    cancellation.cancel();
                                }
                            }
                            kept
                        });
                        for active in task_lanes.values().filter(|active| active.terminal.id == terminal) {
                            if let Some(cancellation) = &active.cancellation {
                                cancellation.cancel();
                            }
                        }
                        tracing::debug!(terminal = terminal.get(), "terminal detached");
                    },
                    // The hub this loop holds keeps the channel open.
                    None => {},
                },
                _ = pumps.join_next(), if !pumps.is_empty() => {},
                changed = merged_views.changed() => {
                    if changed.is_ok() {
                        let views = merged_views.borrow_and_update().clone();
                        crate::host_dispatch::apply_views(&fleet, views, &mut perf_revision);
                    }
                },
                _ = &mut progress_tick, if !task_lanes.is_empty() || !pending.is_empty() => {
                    for active in task_lanes.values() {
                        if draining {
                            eprintln!("{}", shutdown_progress(active, Instant::now()));
                        } else if active.request_id != 0 && active.started.elapsed() >= Duration::from_secs(3) {
                            active.terminal.offer(progress_reply(
                                active.request_id, active.generation,
                                format!("{} on {}: running ({})", sentence(&active.name), shown_host(&active.lane), elapsed(active.started.elapsed())),
                            ));
                        }
                    }
                    for (index, (lane, queued)) in pending.iter().enumerate() {
                        let Queued { request, terminal, accepted_at, background, .. } = queued;
                        if draining {
                            eprintln!("wt: shutdown waiting: {} on {} is queued ({} elapsed, {})",
                            action_name(&request.action),
                            lane_host(lane),
                            elapsed(accepted_at.elapsed()),
                            operation_label(terminal, request.id),
                            );
                        } else if !background && accepted_at.elapsed() >= Duration::from_secs(3) {
                            let reason = waiting_reason(&busy, &task_lanes, &pending, index);
                            terminal.offer(progress_reply(
                                request.id, request.generation,
                                format!("{}: {reason} ({})", sentence(&action_name(&request.action)), elapsed(accepted_at.elapsed())),
                            ));
                        }
                    }
                    progress_tick.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(if draining { 10 } else { 3 }));
                },
            }
        }
    });
    Controller {
        task,
        cancel,
        automations,
        hub,
    }
}

/// A removal, or a cleanup, whose every checkout is on a remote host. The
/// worker there narrows its own hold; this controller only waits for it.
fn remote_only(lane: &Lane) -> bool {
    match lane {
        Lane::Removal(host, _) => host.is_some(),
        Lane::FleetCleanup(targets) => {
            !targets.is_empty() && targets.iter().all(|(host, _)| host.is_some())
        }
        _ => false,
    }
}

/// Queue a request in its lane, or answer at once why it cannot run.
async fn enqueue(
    pending: &mut VecDeque<(Lane, Queued)>,
    failed_lanes: &BTreeSet<Lane>,
    terminal: Arc<TerminalLink>,
    request: wt_tui::UiRequest,
    background: bool,
    room: Option<tokio::sync::OwnedSemaphorePermit>,
    board: Option<&wt_tui::Board>,
) {
    let lane =
        lane_on_board(&request.action, board).map(|lane| lane.on_terminal(terminal.id.get()));
    let refusal = match lane {
        Ok(lane) if !lane_failed(&lane, failed_lanes) => {
            // A newer identical prefetch from the same terminal replaces a
            // queued one; another terminal's is its own request.
            if matches!(lane, Lane::Prefetch(_)) {
                pending.retain(|(queued, other)| {
                    let kept = !matches!(queued, Lane::Prefetch(_))
                        || other.terminal.id != terminal.id
                        || other.request.action != request.action;
                    if !kept {
                        log_unstarted(queued, other, "replaced");
                    }
                    kept
                });
            }
            pending.push_back((
                lane,
                Queued {
                    request,
                    terminal,
                    accepted_at: Instant::now(),
                    background,
                    _room: room,
                },
            ));
            return;
        }
        Ok(_) => {
            "Host command worker failed; this command was not started. Restart wt before retrying."
                .to_owned()
        }
        Err(error) => format!("{error:#}"),
    };
    tracing::info!(
        terminal = terminal.id.get(),
        operation_id = request.id,
        operation = %action_name(&request.action),
        outcome = "failed",
        "controller request refused"
    );
    let reply = UiReply {
        operation_id: Some(request.id),
        ..UiReply::failure(refusal)
    };
    if let Err(reply) = terminal.deliver(reply).await {
        report_unheard_failure(&terminal, request.id, &action_name(&request.action), &reply);
    }
}

/// Why a queued request has not started, for its progress notice.
fn waiting_reason(
    busy: &Admission,
    running: &HashMap<tokio::task::Id, RunningAction>,
    pending: &VecDeque<(Lane, Queued)>,
    index: usize,
) -> String {
    let lane = &pending[index].0;
    let blocker = busy
        .blocker(lane)
        .and_then(|blocking| running.values().find(|active| active.lane == *blocking));
    if let Some(active) = blocker {
        let target = active
            .target
            .as_deref()
            .map(|target| format!(" for {target}"))
            .unwrap_or_default();
        return format!(
            "waiting for {}{target} on {}",
            active.name,
            shown_host(&active.lane)
        );
    }
    match Admission::ahead(pending, index) {
        Some((earlier_lane, earlier)) => format!(
            "waiting behind queued {} on {}",
            action_name(&earlier.request.action),
            shown_host(earlier_lane)
        ),
        None => "waiting for command capacity".to_owned(),
    }
}

/// The lane's kind, without the host or checkout it names.
fn lane_kind(lane: &Lane) -> &'static str {
    match lane {
        Lane::Host(_) => "host",
        Lane::HostControl(_) => "host-control",
        Lane::Target(_, _) => "target",
        Lane::Action(_, _) => "action",
        Lane::Stack(_, _) => "stack",
        Lane::SessionControl(_, _) => "session-control",
        Lane::Creation(_) => "creation",
        Lane::Removal(_, _) => "removal",
        Lane::Metadata(_, _) => "metadata",
        Lane::Preparation(_) => "preparation",
        Lane::Prefetch(_) => "prefetch",
        Lane::FleetCleanup(_) => "cleanup",
        Lane::Presentation => "presentation",
        Lane::Device => "device",
        Lane::ViewControl => "view-control",
        Lane::Terminal(..) => "terminal",
    }
}

fn request_outcome(reply: &UiReply, cancelled: bool) -> &'static str {
    if cancelled {
        "cancelled"
    } else if reply.stale {
        "stale"
    } else if reply.outcome == Some(wt_tui::ReplyOutcome::Uncertain) {
        "uncertain"
    } else if reply.failed {
        "failed"
    } else {
        "ok"
    }
}

/// Where a request's time went.
struct RequestTimes {
    /// Accepted to admitted: the wait for its lane.
    queued: Duration,
    /// Admitted to answered. For a request that hands the terminal over this
    /// includes the whole time the person stayed in the session.
    run: Duration,
    /// Accepted to the terminal handoff, for a request that made one: the
    /// wait the person felt before the session appeared.
    prepared: Option<Duration>,
}

/// A background read slower than this is logged like a user's request.
const SLOW_BACKGROUND: Duration = Duration::from_secs(1);
/// What a request dropped unstarted by a shutdown is answered.
const NOT_STARTED_AT_SHUTDOWN: &str = "Not started: wt is shutting down";

/// One record per request: how long it waited for its lane and how long it
/// ran. Carries names and identifiers only, never a request's content; a
/// request is named by its terminal and that terminal's own id. The
/// reads the terminal sends on its own (a prefetch per rested row, an overlay
/// refresh per second) are recorded at debug unless one failed or was slow.
#[allow(clippy::too_many_arguments)]
fn log_request(
    terminal: TerminalId,
    id: u64,
    operation: &str,
    target: Option<&str>,
    lane: &Lane,
    times: RequestTimes,
    outcome: &'static str,
    background: bool,
) {
    let RequestTimes {
        queued,
        run,
        prepared,
    } = times;
    let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    let prepared_ms = prepared.map(millis);
    let host = match lane {
        Lane::FleetCleanup(_) => "fleet",
        lane => match lane_host(lane) {
            LOCAL_HOST => "local",
            host => host,
        },
    };
    let lane = lane_kind(lane);
    let terminal = terminal.get();
    let queued_ms = millis(queued);
    let run_ms = millis(run);
    let routine =
        background && !matches!(outcome, "failed" | "uncertain") && queued + run <= SLOW_BACKGROUND;
    if routine {
        tracing::debug!(
            terminal,
            operation_id = id,
            operation,
            target = target.unwrap_or("-"),
            lane,
            host,
            queued_ms,
            run_ms,
            prepared_ms,
            outcome,
            "controller request"
        );
    } else {
        tracing::info!(
            terminal,
            operation_id = id,
            operation,
            target = target.unwrap_or("-"),
            lane,
            host,
            queued_ms,
            run_ms,
            prepared_ms,
            outcome,
            "controller request"
        );
    }
}

/// A request that left the queue without running.
fn log_unstarted(lane: &Lane, queued: &Queued, outcome: &'static str) {
    log_request(
        queued.terminal.id,
        queued.request.id,
        &action_name(&queued.request.action),
        action_target(&queued.request.action).as_deref(),
        lane,
        RequestTimes {
            queued: queued.accepted_at.elapsed(),
            run: Duration::ZERO,
            prepared: None,
        },
        outcome,
        queued.background,
    );
}

fn progress_reply(id: u64, generation: u64, message: String) -> UiReply {
    UiReply {
        operation_id: Some(id),
        ui_generation: Some(generation),
        progress: Some(message),
        ..Default::default()
    }
}

/// The operation a log line or progress notice names. Exhaustive so each new
/// action declares how it is attributed instead of logging "host action".
fn action_name(action: &wt_tui::UiAction) -> Cow<'static, str> {
    use wt_tui::UiAction as A;
    Cow::Borrowed(match action {
        A::OnHost { action, .. } => return action_name(action),
        A::RunAction { id, .. } => return Cow::Owned(format!("run action {id}")),
        A::ManagedSignIn { provider, .. } => return Cow::Owned(format!("sign in to {provider}")),
        A::Create { .. } | A::CreateResolved { .. } => "create worktree",
        A::Remove { .. } => "remove worktree",
        A::DismissFailedRemoval { .. } => "dismiss failed removal",
        A::CleanupTargets { .. } => "clean worktrees",
        A::PrepareCreate { .. } => "prepare worktree creation",
        A::PrepareRemove { .. } => "prepare worktree removal",
        A::PrepareGithub { .. } => "prepare GitHub action",
        A::PrepareReviewers { .. } => "prepare reviewer picker",
        A::PrepareReviewCheckout { .. } => "prepare review checkout",
        A::PrepareRestoreRemoved { .. } => "prepare worktree restore",
        A::PrepareHardRefresh => "prepare cache refresh",
        A::PrepareActions { .. } => "prepare action palette",
        A::PrepareDevLogs { .. } => "load dev server logs",
        A::PrepareSection { .. } => "prepare section picker",
        A::PrepareDeleteSection { .. } => "prepare section delete",
        A::PrepareStatus { .. } => "prepare status picker",
        A::PrepareBase { .. } => "prepare fork base picker",
        A::PrepareNotify { .. } => "prepare notify picker",
        A::SetNotify { .. } => "save notification",
        A::PrepareSessions { .. } => "prepare session picker",
        A::DiscoverSessions { .. } => "discover sessions",
        A::ReadPullRequest { .. } => "read pull request",
        A::PrepareHarnesses { .. } => "prepare harness picker",
        A::PrepareStopTerminal { .. } => "prepare session stop",
        A::PrepareIdleSessions { .. } | A::PrepareCloseIdleSessions { .. } => {
            "prepare idle session close"
        }
        A::CloseIdleSessions { .. } => "close idle sessions",
        A::PrepareRestackIdle { .. } | A::PrepareRestackIdleConfirm { .. } => {
            "prepare idle restack"
        }
        A::RestackIdle { .. } => "restack idle stacks",
        A::GithubFailedChecks { .. } => "load failed checks",
        A::ResolveCreation { .. } => "resolve worktree creation",
        A::SetTitle { .. } => "save title",
        A::SetStatus { .. } => "save status",
        A::SetIssueOverride { .. } => "save issue",
        A::SetBase { .. } => "save fork base",
        A::CyclePrimary => "change default harness",
        A::ToggleAutomations { .. } | A::ToggleRemovedAutomations { .. } => {
            "change automation preference"
        }
        A::CancelAutomations => "cancel queued automations",
        A::GithubMarkReady { .. } => "mark pull request ready",
        A::GithubSetAutoMerge { .. } => "change pull request auto-merge",
        A::GithubShip { .. } => "ship pull request",
        A::SubmitReviewers { .. } => "request reviewers",
        A::DismissReviewRequest { .. } => "dismiss review request",
        A::ReviewCheckout { .. } => "check out review",
        A::RestoreRemoved { .. } => "restore worktree",
        A::Restack { .. } => "restack",
        A::KillAction { .. } => "stop action",
        A::HardRefresh => "refresh caches",
        A::SetAttentionSeen { .. } => "acknowledge attention",
        A::SetHistoryActive { .. } => "change history view",
        A::SetPerf { .. } => "change performance view",
        A::PerfInvestigate { .. } => "investigate performance",
        A::OpenLink { .. } | A::OpenUrl { .. } => "open link",
        A::OpenSlotEditor { .. } | A::OpenEditor { .. } => "open editor",
        A::Copy { .. } => "copy",
        A::FoldSection { .. } => "fold section",
        A::MoveSection { .. } => "move to section",
        A::Reorder { .. } => "reorder",
        A::RenameSection { .. } => "rename section",
        A::DeleteSection { .. } => "delete section",
        A::Session { .. } | A::EnterHarness { .. } | A::SelectSession { .. } => "open session",
        A::StopTerminal { .. } | A::StopSession { .. } => "stop session",
        A::FreshSession { .. } => "start a fresh conversation",
        A::BackSession { .. } => "resume the earlier conversation",
        A::SetSessionHarness { .. } => "choose session harness",
        A::SetFullPermissions { on: true, .. } => "turn on full permissions",
        A::SetFullPermissions { on: false, .. } => "turn off full permissions",
        A::KillSession { .. } => "kill session",
    })
}

/// The pull request a GitHub write was pinned to, for log attribution.
fn action_pr(action: &wt_tui::UiAction) -> Option<u64> {
    use wt_tui::UiAction as A;
    match action {
        A::OnHost { action, .. } => action_pr(action),
        A::GithubMarkReady { pin, .. }
        | A::GithubSetAutoMerge { pin, .. }
        | A::GithubShip { pin, .. } => pin.as_ref().map(|pin| pin.number),
        A::SubmitReviewers { pr_number, .. } => Some(*pr_number),
        _ => None,
    }
}

/// The worktree (or session slot) an action is about. Exhaustive so each new
/// action declares its target instead of logging "-".
fn action_target(action: &wt_tui::UiAction) -> Option<String> {
    use wt_tui::UiAction as A;
    let surface_key = |surface: &wt_tui::ActionSurface| -> Result<Option<String>, String> {
        match surface {
            wt_tui::ActionSurface::Row { key } => Ok(Some(key.clone())),
            wt_tui::ActionSurface::Manager { key: Some(key) } => Ok(Some(key.clone())),
            wt_tui::ActionSurface::Manager { key: None } => Err("manager".to_owned()),
            wt_tui::ActionSurface::Slot { target } => Err(slot_label(target).to_owned()),
        }
    };
    let key = match action {
        A::OnHost { action, .. } => return action_target(action),
        A::RunAction { surface, .. } | A::PrepareActions { surface } => {
            match surface_key(surface) {
                Ok(key) => key?,
                Err(label) => return Some(label),
            }
        }
        A::Remove { key, .. }
        | A::DismissFailedRemoval { key, .. }
        | A::PrepareRemove { key }
        | A::PrepareDevLogs { key }
        | A::SetTitle { key, .. }
        | A::SetStatus { key, .. }
        | A::PrepareStatus { key }
        | A::SetIssueOverride { key, .. }
        | A::SetBase { key, .. }
        | A::PrepareBase { key }
        | A::SetNotify { key, .. }
        | A::PrepareNotify { key }
        | A::EnterHarness { key, .. }
        | A::PrepareHarnesses { key }
        | A::StopTerminal { key, .. }
        | A::PrepareStopTerminal { key, .. }
        | A::GithubMarkReady { key, .. }
        | A::GithubSetAutoMerge { key, .. }
        | A::GithubShip { key, .. }
        | A::GithubFailedChecks { key }
        | A::PrepareGithub { key, .. }
        | A::SubmitReviewers { key, .. }
        | A::PrepareReviewers { key }
        | A::Restack { key }
        | A::RestoreRemoved { key, .. }
        | A::PrepareRestoreRemoved { key }
        | A::ToggleRemovedAutomations { key, .. }
        | A::MoveSection { key, .. }
        | A::OpenEditor { key }
        | A::OpenUrl { key, .. }
        | A::ReadPullRequest { key } => key.clone(),
        A::Session { key, .. }
        | A::PrepareSessions { key, .. }
        | A::DiscoverSessions { key, .. }
        | A::ToggleAutomations { key, .. } => key.clone()?,
        A::SelectSession { selection }
        | A::StopSession { selection }
        | A::FreshSession { selection }
        | A::BackSession { selection }
        | A::SetFullPermissions { selection, .. }
        | A::KillSession { selection } => selection.key.clone()?,
        A::SetSessionHarness { key, .. } => key.clone()?,
        A::CreateResolved { plan } => plan.key.clone(),
        A::CleanupTargets { .. } => {
            return cleanup_target_summary(action);
        }
        A::CloseIdleSessions { sessions } => {
            let slugs = sessions
                .iter()
                .filter_map(|session| session.selection.key.as_deref())
                .filter_map(wt_core::parse_worktree_ledger_key)
                .map(|row| match row {
                    wt_core::WorktreeRef::Local { slug }
                    | wt_core::WorktreeRef::Remote { slug, .. } => slug,
                })
                .collect::<Vec<_>>();
            return match (sessions.len(), slugs.len()) {
                (0, _) => None,
                (1..=3, named) if named == sessions.len() => Some(slugs.join(", ")),
                (count, _) => Some(format!("{count} sessions")),
            };
        }
        A::RestackIdle { units } => {
            return match units.as_slice() {
                [] => None,
                [unit] => unit.root().map(|root| root.key.clone()),
                units => Some(format!("{} stacks", units.len())),
            };
        }
        A::ReviewCheckout { branch, .. } | A::PrepareReviewCheckout { branch, .. } => {
            return Some(branch.clone());
        }
        A::OpenSlotEditor { target } => return Some(slot_label(target).to_owned()),
        // Section keys, URLs, inputs and device controls name no checkout.
        A::PrepareCreate { .. }
        | A::ResolveCreation { .. }
        | A::Create { .. }
        | A::ManagedSignIn { .. }
        | A::PrepareHardRefresh
        | A::HardRefresh
        | A::SetAttentionSeen { .. }
        | A::CancelAutomations
        | A::SetHistoryActive { .. }
        | A::SetPerf { .. }
        | A::OpenLink { .. }
        | A::PerfInvestigate { .. }
        | A::DismissReviewRequest { .. }
        | A::KillAction { .. }
        | A::FoldSection { .. }
        | A::PrepareSection { .. }
        | A::PrepareDeleteSection { .. }
        | A::PrepareIdleSessions { .. }
        | A::PrepareCloseIdleSessions { .. }
        | A::PrepareRestackIdle { .. }
        | A::PrepareRestackIdleConfirm { .. }
        | A::Reorder { .. }
        | A::RenameSection { .. }
        | A::DeleteSection { .. }
        | A::CyclePrimary
        | A::Copy { .. } => return None,
    };
    let key = &key;
    match wt_core::parse_worktree_ledger_key(key)? {
        wt_core::WorktreeRef::Local { slug } | wt_core::WorktreeRef::Remote { slug, .. } => {
            Some(slug)
        }
    }
}

fn slot_label(target: &wt_tui::SessionTarget) -> &'static str {
    match target {
        wt_tui::SessionTarget::Harness => "harness",
        wt_tui::SessionTarget::Shell => "shell",
        wt_tui::SessionTarget::Diff => "diff",
        wt_tui::SessionTarget::Manager => "manager",
        wt_tui::SessionTarget::WtSource => "wt source",
        wt_tui::SessionTarget::Dotfiles => "dotfiles",
    }
}

fn cleanup_target_summary(action: &wt_tui::UiAction) -> Option<String> {
    let Ok(Lane::FleetCleanup(targets)) = cleanup_lane(action, None) else {
        return None;
    };
    match targets.len() {
        0 => None,
        1..=3 => Some(
            targets
                .into_iter()
                .map(|(_, slug)| slug)
                .collect::<Vec<_>>()
                .join(", "),
        ),
        count => Some(format!("{count} worktrees")),
    }
}

const LOCAL_HOST: &str = "local host";

/// The host a toast names: logs say `local host`, the board `this machine`.
fn shown_host(lane: &Lane) -> &str {
    match lane_host(lane) {
        LOCAL_HOST => "this machine",
        host => host,
    }
}

/// An operation's name opening a toast.
fn sentence(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map_or_else(String::new, |first| {
        format!("{}{}", first.to_uppercase(), chars.as_str())
    })
}

fn lane_host(lane: &Lane) -> &str {
    match lane {
        Lane::Host(Some(host))
        | Lane::HostControl(Some(host))
        | Lane::Target(Some(host), _)
        | Lane::Action(Some(host), _)
        | Lane::Stack(Some(host), _)
        | Lane::SessionControl(Some(host), _)
        | Lane::Creation(Some(host))
        | Lane::Removal(Some(host), _)
        | Lane::Metadata(Some(host), _)
        | Lane::Preparation(Some(host))
        | Lane::Prefetch(Some(host))
        | Lane::Terminal(Some(host), _, _) => host,
        Lane::Host(None)
        | Lane::HostControl(None)
        | Lane::Target(None, _)
        | Lane::Action(None, _)
        | Lane::Stack(None, _)
        | Lane::SessionControl(None, _)
        | Lane::Creation(None)
        | Lane::Removal(None, _)
        | Lane::Metadata(None, _)
        | Lane::Preparation(None)
        | Lane::Prefetch(None)
        | Lane::Terminal(None, _, _) => LOCAL_HOST,
        Lane::FleetCleanup(targets) => {
            let mut hosts = targets.iter().map(|(host, _)| host.as_deref());
            match hosts.next() {
                Some(first) if hosts.all(|host| host == first) => first.unwrap_or(LOCAL_HOST),
                Some(_) => "local and remote hosts",
                None => LOCAL_HOST,
            }
        }
        Lane::Presentation | Lane::Device | Lane::ViewControl => LOCAL_HOST,
    }
}

fn elapsed(duration: Duration) -> String {
    wt_core::elapsed(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

fn shutdown_progress(active: &RunningAction, now: Instant) -> String {
    let target = active
        .target
        .as_deref()
        .map(|target| format!(" for {target}"))
        .unwrap_or_default();
    format!(
        "wt: shutdown waiting: {}{} on {} is running ({} elapsed, {})",
        active.name,
        target,
        lane_host(&active.lane),
        elapsed(now.saturating_duration_since(active.started)),
        operation_label(&active.terminal, active.request_id),
    )
}

/// How the process's stderr names a request. Ids collide across terminals,
/// so a terminal other than the process's own board is named too.
fn operation_label(terminal: &TerminalLink, id: u64) -> String {
    if terminal.report_to_stderr {
        format!("operation {id}")
    } else {
        format!("operation {id} of {}", terminal.id)
    }
}

/// A request's answer reached nobody: its terminal left first. A failure or
/// an unknown outcome is already on the attention feed (every one is logged
/// there as it is made, see [`log_action_outcome`]); the process's own board
/// prints what it missed on its way out.
fn report_unobserved_reply(active: &RunningAction, reply: &UiReply) {
    let Some(status) = unobserved_reply_status(reply) else {
        return;
    };
    if active.request_id == 0 {
        return;
    }
    let target = active
        .target
        .as_deref()
        .map(|target| format!(" for {target}"))
        .unwrap_or_default();
    if !active.terminal.report_to_stderr {
        tracing::info!(
            terminal = active.terminal.id.get(),
            operation_id = active.request_id,
            operation = %active.name,
            host = lane_host(&active.lane),
            status,
            "request finished after its terminal left"
        );
        return;
    }
    let detail = reply.message.trim();
    if detail.is_empty() {
        eprintln!(
            "wt: shutdown: {} on {}{} {status} (operation {})",
            active.name,
            lane_host(&active.lane),
            target,
            active.request_id,
        );
    } else {
        eprintln!(
            "wt: shutdown: {} on {}{} {status} (operation {}): {detail}",
            active.name,
            lane_host(&active.lane),
            target,
            active.request_id,
        );
    }
}

/// A failure the controller answered without running the request (a
/// refusal, a worker that failed under it) after its terminal left. Nothing
/// else records these, so the attention feed gets them.
fn report_unheard_failure(terminal: &TerminalLink, id: u64, operation: &str, reply: &UiReply) {
    if !reply.failed {
        return;
    }
    let event_text =
        wt_core::sanitize_terminal_text(&format!("{operation}: {}", reply.message.trim()));
    tracing::warn!(
        target: "wt_attention",
        event_channel = "attention",
        event_source = "wt",
        event_text = %event_text,
        terminal = terminal.id.get(),
        operation_id = id,
        operation,
        "action failed with no terminal attached"
    );
}

fn unobserved_reply_status(reply: &UiReply) -> Option<&'static str> {
    if reply.failed {
        Some("failed")
    } else if reply.outcome == Some(wt_tui::ReplyOutcome::Uncertain) {
        Some("has an uncertain outcome")
    } else if matches!(reply.outcome, Some(wt_tui::ReplyOutcome::Accepted(_))) {
        Some("was accepted")
    } else if reply.outcome == Some(wt_tui::ReplyOutcome::NoChange) || reply.notice {
        None
    } else {
        Some("finished")
    }
}

/// The operation's result, and whether it was cancelled before it produced one.
async fn run_request_or_cancel<F>(
    shutdown: &CancellationToken,
    cancellation: &CancellationToken,
    operation: F,
) -> (Result<UiReply>, bool)
where
    F: std::future::Future<Output = Result<UiReply>>,
{
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => (Ok(UiReply::no_change("Request cancelled during shutdown")), true),
        _ = cancellation.cancelled() => (Ok(UiReply::no_change("Request cancelled")), true),
        result = operation => (result, false),
    }
}

fn lane_failed(lane: &Lane, failed: &BTreeSet<Lane>) -> bool {
    failed.iter().any(|failed| lanes_conflict(lane, failed))
}

fn worker_panic_reply(active: &RunningAction, error: &str) -> UiReply {
    if active.preparation {
        UiReply {
            operation_id: Some(active.request_id),
            ui_generation: Some(active.generation),
            ..UiReply::failure(format!("Preparation worker failed: {error}"))
        }
    } else {
        UiReply {
            operation_id: Some(active.request_id),
            ui_generation: Some(active.generation),
            ..UiReply::uncertain(format!(
                "Action worker stopped unexpectedly: {error}; the outcome is unknown and will not be resent. Check its result before retrying."
            ))
        }
    }
}

/// Takes the queued request that may start now, in arrival order (see
/// [`Admission`] for the rule). The caller records it with
/// [`Admission::insert`].
pub fn take_available<T>(pending: &mut VecDeque<(Lane, T)>, busy: &Admission) -> Option<(Lane, T)> {
    let position = busy.next(pending)?;
    pending.remove(position)
}

fn create_retry(
    action: &wt_tui::UiAction,
) -> Option<(Option<String>, String, Option<wt_tui::CreatePlacement>)> {
    let (host, action, _) = wt_app_core::host_routing::resolve(action.clone()).ok()?;
    match action {
        wt_tui::UiAction::Create { input, placement } => Some((host, input, placement)),
        _ => None,
    }
}

#[cfg(test)]
fn action_reply(
    result: Result<UiReply>,
    retry: Option<(Option<String>, String, Option<wt_tui::CreatePlacement>)>,
) -> UiReply {
    action_reply_with_context(result, retry, None)
}

fn action_reply_with_context(
    result: Result<UiReply>,
    retry: Option<(Option<String>, String, Option<wt_tui::CreatePlacement>)>,
    context: Option<&ActionLogContext>,
) -> UiReply {
    let (mut reply, ambiguous) = match result {
        Ok(reply) => (reply, false),
        Err(error) if error.downcast_ref::<Notice>().is_some() => (
            // A notice means nothing was written (e.g. already at the top),
            // so a pending change ends at once instead of waiting.
            UiReply {
                notice: true,
                ..UiReply::no_change(error.to_string())
            },
            false,
        ),
        Err(error) => {
            let ambiguous = crate::remote_host::RemoteHostError::is_ambiguous(&error);
            // A lost reply after sending is not a failure: the write may
            // have happened. The TUI keeps showing it as unconfirmed until
            // a read settles it or its deadline passes; nothing is resent.
            let reply = if ambiguous {
                UiReply::uncertain(format!(
                    "{error:#}; the result is unknown and will not be resent; check before retrying"
                ))
            } else {
                error_reply(&error)
            };
            (reply, ambiguous)
        }
    };
    if reply.outcome == Some(wt_tui::ReplyOutcome::Uncertain) {
        log_action_outcome(context, &reply, true);
    } else if reply.failed {
        log_action_outcome(context, &reply, false);
    }
    if reply.failed
        && !ambiguous
        && reply.modal.is_none()
        && let Some((host, input, placement)) = retry
    {
        reply.modal_host = host;
        reply.modal = Some(wt_tui::UiModal::Text {
            action: wt_tui::TextAction::Create { placement },
            prompt: "New worktree name: ".into(),
            initial: input,
            allow_empty: false,
        });
    }
    reply
}

fn log_action_outcome(context: Option<&ActionLogContext>, reply: &UiReply, uncertain: bool) {
    let event = match context {
        Some(context) => wt_core::feed::FeedEvent::HostOperation {
            operation: context.operation.to_string(),
            host: context.host.clone(),
            target: context.target.clone(),
            message: reply.message.clone(),
            uncertain,
        },
        None => wt_core::feed::FeedEvent::notice(
            if uncertain { "WARN" } else { "ERROR" },
            reply.message.clone(),
        ),
    }
    .sanitized();
    let event_text = event.text();
    let event_data = serde_json::to_string(&event).unwrap_or_default();
    if let Some(context) = context {
        if uncertain {
            tracing::warn!(
                target: "wt_attention",
                event_channel = "attention",
                event_source = "wt",
                event_text = %event_text,
                event_data = %event_data,
                terminal = context.terminal,
                operation_id = context.operation_id,
                operation = %context.operation,
                host = %context.host,
                worktree = context.target.as_deref().unwrap_or("-"),
                pr = context.pr,
                "action outcome unknown"
            );
        } else {
            tracing::error!(
                target: "wt_attention",
                event_channel = "attention",
                event_source = "wt",
                event_text = %event_text,
                event_data = %event_data,
                terminal = context.terminal,
                operation_id = context.operation_id,
                operation = %context.operation,
                host = %context.host,
                worktree = context.target.as_deref().unwrap_or("-"),
                pr = context.pr,
                "action failed"
            );
        }
    } else if uncertain {
        tracing::warn!(
            target: "wt_attention",
            event_channel = "attention",
            event_source = "wt",
            event_text = %event_text,
            event_data = %event_data,
            "action outcome unknown"
        );
    } else {
        tracing::error!(
            target: "wt_attention",
            event_channel = "attention",
            event_source = "wt",
            event_text = %event_text,
            event_data = %event_data,
            "action failed"
        );
    }
}

fn sanitize_reply(mut reply: UiReply) -> UiReply {
    reply.message = wt_core::sanitize_terminal_text(&reply.message);
    if let Some(modal) = &mut reply.modal {
        let clean = wt_core::sanitize_terminal_text;
        match modal {
            wt_tui::UiModal::Reviewers { candidates, .. } => {
                for option in candidates {
                    option.label = wt_core::sanitize_terminal_text(&option.label);
                }
            }
            wt_tui::UiModal::Confirm { title, lines, .. }
            | wt_tui::UiModal::Log { title, lines, .. } => {
                *title = clean(title);
                for line in lines {
                    *line = clean(line);
                }
            }
            wt_tui::UiModal::Picker { title, options, .. } => {
                *title = clean(title);
                for option in options {
                    option.label = clean(&option.label);
                }
            }
            wt_tui::UiModal::Text {
                prompt, initial, ..
            } => {
                *prompt = clean(prompt);
                *initial = clean(initial);
            }
        }
    }
    reply
}

/// Intermediate replies retain the input intent which requested them. Progress
/// messages are not operation completions; only handoff tickets carry the ID.
pub struct RequestReplies {
    /// The terminal that made the request: everything sent here reaches it
    /// alone, whatever the reply carries.
    terminal: Arc<TerminalLink>,
    events: EventRouter,
    id: u64,
    generation: u64,
    /// When the request first offered the terminal to a session.
    handoff_started: std::sync::OnceLock<Instant>,
}

impl RequestReplies {
    fn new(terminal: Arc<TerminalLink>, events: EventRouter, id: u64, generation: u64) -> Self {
        Self {
            terminal,
            events,
            id,
            generation,
            handoff_started: std::sync::OnceLock::new(),
        }
    }

    /// When the request's preparation ended and it handed the terminal
    /// over. What follows is the person's time in the session, not a wait.
    fn handoff_started(&self) -> Option<Instant> {
        self.handoff_started.get().copied()
    }

    /// A creation cannot enter inventory until its optimistic row has the
    /// exact key. No acknowledgement means no checkout mutation is sent.
    pub async fn prepare_creation(
        &self,
        key: String,
        already_exists: bool,
        shutdown: &CancellationToken,
    ) -> Result<bool> {
        let mut events = self.events.subscribe(&self.terminal, self.id);
        let reply = UiReply {
            creation_prepared: Some(wt_tui::CreationPrepared {
                key,
                already_exists,
            }),
            ..Default::default()
        };
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(false),
            result = self.send(reply) => result?,
        }
        loop {
            let event = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(false),
                event = events.recv() => event,
            };
            match event {
                Some(wt_tui::UiEventKind::CreationBound) => return Ok(true),
                // A terminal that left bound nothing.
                Some(wt_tui::UiEventKind::CreationDeclined) | None => return Ok(false),
                Some(other) => ignore_event(self.terminal.id, self.id, &other, "a creation"),
            }
        }
    }

    pub async fn send(&self, mut reply: UiReply) -> Result<()> {
        reply.ui_generation = Some(self.generation);
        if reply.handoff.is_some() {
            let _ = self.handoff_started.set(Instant::now());
        }
        if reply.handoff.is_some()
            || reply.creation_prepared.is_some()
            || reply.creation_placement.is_some()
        {
            reply.operation_id = Some(self.id);
        }
        self.terminal
            .deliver(reply)
            .await
            .map_err(|_| anyhow::anyhow!("terminal reply channel closed"))
    }
}

fn ignore_event(
    terminal: TerminalId,
    operation_id: u64,
    event: &wt_tui::UiEventKind,
    waiting: &str,
) {
    tracing::debug!(
        terminal = terminal.get(),
        operation_id,
        event = event.name(),
        waiting,
        "terminal event ignored"
    );
}

/// Routes each terminal's events to the request that owns the operation.
/// Several terminals share one controller and their operation ids collide,
/// so a wait is keyed by its terminal and operation: a terminal can only
/// speak for its own operations.
#[derive(Clone, Default)]
pub(crate) struct EventRouter(Arc<std::sync::Mutex<Routes>>);

type WaitKey = (TerminalId, u64);

#[derive(Default)]
struct Routes {
    /// Each wait's sender, with a number telling it from a later wait for
    /// the same operation.
    waiting: HashMap<WaitKey, (u64, tokio::sync::mpsc::UnboundedSender<wt_tui::UiEventKind>)>,
    next: u64,
}

/// A request's wait for its terminal's events about its operation.
pub(crate) struct EventWait {
    events: tokio::sync::mpsc::UnboundedReceiver<wt_tui::UiEventKind>,
    router: EventRouter,
    key: WaitKey,
    number: u64,
}

impl EventWait {
    /// `None` once the terminal has gone: nothing it was handed will answer.
    async fn recv(&mut self) -> Option<wt_tui::UiEventKind> {
        self.events.recv().await
    }
}

impl Drop for EventWait {
    fn drop(&mut self) {
        let mut routes = self.router.routes();
        if routes
            .waiting
            .get(&self.key)
            .is_some_and(|(number, _)| *number == self.number)
        {
            routes.waiting.remove(&self.key);
        }
    }
}

impl EventRouter {
    fn routes(&self) -> std::sync::MutexGuard<'_, Routes> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Listen for the operation's events. Subscribe before sending the reply
    /// they answer, so an answer cannot arrive unheard. A terminal that has
    /// left answers nothing: the wait ends at once.
    fn subscribe(&self, terminal: &TerminalLink, id: u64) -> EventWait {
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let key = (terminal.id, id);
        let mut routes = self.routes();
        routes.next += 1;
        let number = routes.next;
        // Checked under the lock: the hub marks a terminal gone before it
        // closes its routes, so no wait is added after they close.
        if !terminal.is_gone() {
            routes.waiting.insert(key, (number, sender));
        }
        EventWait {
            events,
            router: self.clone(),
            key,
            number,
        }
    }

    /// Deliver an event from `terminal` to its own operation's wait.
    pub(crate) fn route(&self, terminal: TerminalId, event: wt_tui::UiEvent) {
        let routes = self.routes();
        let delivered = routes
            .waiting
            .get(&(terminal, event.operation_id))
            .is_some_and(|(_, waiting)| waiting.send(event.kind.clone()).is_ok());
        if !delivered {
            ignore_event(terminal, event.operation_id, &event.kind, "nothing");
        }
    }

    /// The terminal left: each of its waits hears nothing more.
    pub(crate) fn close_terminal(&self, terminal: TerminalId) {
        self.routes()
            .waiting
            .retain(|(waiting, _), _| *waiting != terminal);
    }
}

/// What the terminal runs for a prepared session. The terminal may be
/// another process with another environment (a board connected to the
/// service), so what the command depends on beyond its arguments is pinned
/// here, from this process: the program is resolved on this process's
/// `PATH`, so the client is the same tmux or ssh binary that created the
/// session, and `TMUX_TMPDIR`, where tmux finds a server named with `-L`,
/// is this process's value (or removed when it has none). The terminal's
/// `TERM`, locale and `TMUX` stay its own: they describe its terminal.
pub(crate) fn handoff_command(
    prepared: wt_app_core::harness::PreparedSession,
) -> wt_tui::HandoffCommand {
    wt_tui::HandoffCommand {
        program: resolve_program(prepared.program),
        args: prepared.args,
        cwd: prepared.cwd,
        env: vec![("TMUX_TMPDIR".into(), std::env::var_os("TMUX_TMPDIR"))],
    }
}

/// A bare program name as the executable this process would run; a name
/// found nowhere on `PATH` stays bare and fails in the terminal as before.
fn resolve_program(program: std::ffi::OsString) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    if std::path::Path::new(&program).components().count() != 1 {
        return program;
    }
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(&program))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .map_or(program, std::path::PathBuf::into_os_string)
}

pub async fn handoff_prepared(
    prepared: wt_app_core::harness::PreparedSession,
    replies: &RequestReplies,
    shutdown: &CancellationToken,
) -> Result<UiReply> {
    handoff_navigable(prepared, replies, shutdown, None).await
}

/// Hand the terminal to a session. The terminal runs each command and says
/// how it ended; this decides what follows (another session for a private
/// navigation code, or the board) and ends the handoff. A shutdown stops
/// only this wait: the session the terminal runs is the person's to end.
pub async fn handoff_navigable(
    mut prepared: wt_app_core::harness::PreparedSession,
    replies: &RequestReplies,
    shutdown: &CancellationToken,
    mut navigation: Option<wt_app_core::harness::SessionNavigation<'_>>,
) -> Result<UiReply> {
    let result: Result<()> = loop {
        let mut events = replies.events.subscribe(&replies.terminal, replies.id);
        let step = wt_tui::HandoffStep::Run(handoff_command(prepared));
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(UiReply::no_change("")),
            result = replies.send(UiReply {
                handoff: Some(step),
                ..Default::default()
            }) => {
                if result.is_err() {
                    // A terminal that left runs nothing; like a shutdown,
                    // that ends only this wait.
                    if shutdown.is_cancelled() || replies.terminal.is_gone() {
                        return Ok(UiReply::no_change(""));
                    }
                    bail!("terminal closed before session attach");
                }
            }
        }
        let exit = loop {
            let event = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(UiReply::no_change("")),
                event = events.recv() => event,
            };
            match event {
                // A newer UI intent can decline the step before suspension,
                // and a terminal that left runs nothing. No attach client
                // was started; the prepared session stays alive.
                Some(wt_tui::UiEventKind::HandoffDeclined) => {
                    tracing::info!(
                        terminal = replies.terminal.id.get(),
                        operation_id = replies.id,
                        ui_generation = replies.generation,
                        "terminal handoff declined by newer input before attach"
                    );
                    return Ok(UiReply::no_change(""));
                }
                None => {
                    tracing::info!(
                        terminal = replies.terminal.id.get(),
                        operation_id = replies.id,
                        "terminal left during its handoff"
                    );
                    return Ok(UiReply::no_change(""));
                }
                Some(wt_tui::UiEventKind::HandoffNotStarted { message }) => {
                    break Err(anyhow::anyhow!("attach tmux client: {message}"));
                }
                Some(wt_tui::UiEventKind::HandoffExited(exit)) => break Ok(exit),
                Some(other) => ignore_event(replies.terminal.id, replies.id, &other, "a session"),
            }
        };
        let exit = match exit {
            Ok(exit) => exit,
            Err(error) => break Err(error),
        };
        // Private detach codes select another session. Callers without
        // worktree navigation return to the board for these codes.
        if exit.code != Some(0) && !matches!(exit.code, Some(110..=112)) {
            break Err(exit_failure(&exit));
        }
        if let Some(navigation) = &mut navigation {
            match navigation.next(exit.code).await {
                Ok(Some(next)) => {
                    prepared = next;
                    continue;
                }
                Ok(None) => {}
                Err(error) => break Err(error),
            }
        }
        break Ok(());
    };
    let end = wt_tui::HandoffStep::End {
        error: result.as_ref().err().map(|error| format!("{error:#}")),
    };
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {}
        sent = replies.send(UiReply { handoff: Some(end), ..Default::default() }) => {
            if sent.is_err() {
                tracing::debug!(terminal = replies.terminal.id.get(), operation_id = replies.id, "terminal left before its handoff ended");
            }
        }
    }
    result?;
    Ok(UiReply::message(match &navigation {
        Some(navigation) => format!("Returned from {}", navigation.shown().await),
        None => "Returned from session".to_owned(),
    }))
}

fn exit_failure(exit: &wt_tui::HandoffExit) -> anyhow::Error {
    let status = wt_core::sanitize_terminal_text(&exit.status);
    let detail = wt_core::sanitize_terminal_text(&exit.stderr);
    let detail = detail.trim();
    if detail.is_empty() {
        return anyhow::anyhow!("tmux client exited with {status}");
    }
    // tmux rejects the terminal's TERM terminfo; name it, since the
    // terminal's process environment is otherwise invisible.
    if detail.contains("open terminal failed") {
        let term = exit
            .term
            .as_deref()
            .map_or_else(|| "unset".into(), wt_core::sanitize_terminal_text);
        return anyhow::anyhow!("tmux client exited with {status}: {detail} (TERM={term})");
    }
    anyhow::anyhow!("tmux client exited with {status}: {detail}")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use wt_app_core::host_errors::notice;
    use wt_app_core::lanes::lane_for;

    #[tokio::test]
    async fn cancelled_preparations_complete_as_no_change_without_failure() {
        let shutdown = CancellationToken::new();
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let result = run_request_or_cancel(
            &shutdown,
            &cancellation,
            std::future::pending::<Result<UiReply>>(),
        )
        .await;
        assert!(result.1, "a cancelled request reports itself as cancelled");
        let result = result.0.unwrap();
        assert!(!result.failed);
        assert_eq!(result.outcome, Some(wt_tui::ReplyOutcome::NoChange));
        let reply = action_reply(Ok(result), None);
        assert!(!reply.failed);
        assert_eq!(reply.outcome, Some(wt_tui::ReplyOutcome::NoChange));
    }

    #[tokio::test]
    async fn cancelled_remote_entry_releases_terminal_admission_for_local_entry() {
        let remote = wt_tui::UiAction::OnHost {
            host: Some("offline".into()),
            action: Box::new(wt_tui::UiAction::Session {
                key: Some("remote-tree".into()),
                target: wt_tui::SessionTarget::Shell,
            }),
        };
        let local = wt_tui::UiAction::Session {
            key: Some("local-tree".into()),
            target: wt_tui::SessionTarget::Shell,
        };
        assert!(remote.is_cancellable());
        let remote_lane = lane_for(&remote).unwrap();
        let local_lane = lane_for(&local).unwrap();
        let mut busy = Admission::from([remote_lane.clone()]);
        let mut pending = VecDeque::from([(local_lane.clone(), local)]);
        assert!(take_available(&mut pending, &busy).is_none());

        let shutdown = CancellationToken::new();
        let cancellation = CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let worker = tokio::spawn(async move {
            run_request_or_cancel(
                &shutdown,
                &worker_cancellation,
                std::future::pending::<Result<UiReply>>(),
            )
            .await
        });
        tokio::task::yield_now().await;
        cancellation.cancel();
        let reply = tokio::time::timeout(Duration::from_secs(1), worker)
            .await
            .unwrap()
            .unwrap()
            .0
            .unwrap();
        assert!(!reply.failed);
        assert_eq!(reply.outcome, Some(wt_tui::ReplyOutcome::NoChange));

        busy.remove(&remote_lane);
        assert_eq!(take_available(&mut pending, &busy).unwrap().0, local_lane);
    }

    #[test]
    fn failed_lane_blocks_every_conflicting_lane_after_worker_panic() {
        let host = Lane::Host(Some("builder".into()));
        let failed = BTreeSet::from([host.clone()]);
        assert!(lane_failed(
            &Lane::Creation(Some("builder".into())),
            &failed
        ));
        assert!(lane_failed(
            &Lane::Removal(Some("builder".into()), "row".into()),
            &failed
        ));
        assert!(!lane_failed(&Lane::Host(Some("other".into())), &failed));

        let removal = Lane::Removal(Some("builder".into()), "row".into());
        let failed = BTreeSet::from([removal.clone()]);
        assert!(lane_failed(&removal, &failed));
        assert!(lane_failed(&Lane::Host(Some("builder".into())), &failed));
        assert!(!lane_failed(
            &Lane::Removal(Some("builder".into()), "other".into()),
            &failed
        ));
    }

    #[test]
    fn mutation_worker_panic_is_uncertain_but_preparation_panic_is_failure() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let mut active = RunningAction {
            lane: Lane::Removal(None, "row".into()),
            terminal: TerminalLink::for_test(1, sender),
            cancellation: None,
            request_id: 7,
            generation: 3,
            name: "remove worktree".into(),
            target: Some("row".into()),
            pr: None,
            started: Instant::now(),
            admitted: Instant::now(),
            background: false,
            preparation: false,
        };
        let reply = worker_panic_reply(&active, "panic");
        assert!(!reply.failed);
        assert_eq!(reply.outcome, Some(wt_tui::ReplyOutcome::Uncertain));

        active.preparation = true;
        let reply = worker_panic_reply(&active, "panic");
        assert!(reply.failed);
        assert!(reply.outcome.is_none());
    }

    #[test]
    fn shutdown_reports_background_acceptance_without_calling_it_finished() {
        let ongoing = UiReply {
            message: "Removal job 12-a continues in the background; use `wt logs` to follow it"
                .into(),
            outcome: Some(wt_tui::ReplyOutcome::Accepted(wt_runtime::Stamp::now())),
            ..Default::default()
        };
        assert_eq!(unobserved_reply_status(&ongoing), Some("was accepted"));
        assert_eq!(
            unobserved_reply_status(&UiReply::no_change("Request cancelled")),
            None
        );
    }

    /// One terminal's side of the router, as its pump would drive it.
    struct TestTerminal {
        router: EventRouter,
        link: Arc<TerminalLink>,
    }

    impl TestTerminal {
        fn route(&self, event: wt_tui::UiEvent) {
            self.router.route(self.link.id, event);
        }

        /// The terminal leaves, in the order the hub's pump does it.
        fn close(&self) {
            self.link.leave();
            self.router.close_terminal(self.link.id);
        }
    }

    fn replies_for(
        id: u64,
        generation: u64,
    ) -> (
        RequestReplies,
        TestTerminal,
        tokio::sync::mpsc::Receiver<UiReply>,
    ) {
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        let router = EventRouter::default();
        let link = TerminalLink::for_test(1, sender);
        (
            RequestReplies::new(link.clone(), router.clone(), id, generation),
            TestTerminal { router, link },
            receiver,
        )
    }

    fn event(operation_id: u64, kind: wt_tui::UiEventKind) -> wt_tui::UiEvent {
        wt_tui::UiEvent { operation_id, kind }
    }

    #[tokio::test]
    async fn creation_waits_for_exact_identity_presentation_before_permission_to_mutate() {
        for acknowledge in [false, true] {
            let (replies, router, mut receiver) = replies_for(71, 8);
            let shutdown = CancellationToken::new();
            let worker = tokio::spawn(async move {
                replies
                    .prepare_creation("canonical-key".into(), false, &shutdown)
                    .await
                    .unwrap()
            });
            let reply = receiver.recv().await.unwrap();
            assert_eq!(reply.operation_id, Some(71));
            assert_eq!(reply.ui_generation, Some(8));
            assert_eq!(reply.creation_prepared.unwrap().key, "canonical-key");
            // Another operation's answer and a session's are not this one's.
            router.route(event(72, wt_tui::UiEventKind::CreationBound));
            router.route(event(71, wt_tui::UiEventKind::HandoffDeclined));
            tokio::task::yield_now().await;
            assert!(
                !worker.is_finished(),
                "host mutation escaped before presentation"
            );
            router.route(event(
                71,
                if acknowledge {
                    wt_tui::UiEventKind::CreationBound
                } else {
                    wt_tui::UiEventKind::CreationDeclined
                },
            ));
            assert_eq!(worker.await.unwrap(), acknowledge);
        }
    }

    #[tokio::test]
    async fn a_terminal_that_leaves_binds_no_creation() {
        let (replies, router, mut receiver) = replies_for(71, 8);
        let shutdown = CancellationToken::new();
        let worker = tokio::spawn(async move {
            replies
                .prepare_creation("canonical-key".into(), false, &shutdown)
                .await
                .unwrap()
        });
        receiver.recv().await.unwrap();
        router.close();
        assert!(!worker.await.unwrap());
    }

    #[tokio::test]
    async fn shutdown_cancels_creation_waiting_for_identity_acknowledgement() {
        let (replies, _router, mut receiver) = replies_for(72, 8);
        let shutdown = CancellationToken::new();
        let cancel = shutdown.clone();
        let worker = tokio::spawn(async move {
            replies
                .prepare_creation("canonical-key".into(), false, &cancel)
                .await
                .unwrap()
        });
        receiver.recv().await.unwrap();
        shutdown.cancel();
        assert!(!worker.await.unwrap());
    }

    #[test]
    fn an_event_for_no_waiting_operation_is_ignored() {
        let router = EventRouter::default();
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let terminal = TerminalLink::for_test(1, sender.clone());
        let other = TerminalLink::for_test(2, sender);
        let mut waiting = router.subscribe(&terminal, 5);
        router.route(terminal.id, event(6, wt_tui::UiEventKind::HandoffDeclined));
        // Another terminal's operation 5 is not this one, though the ids match.
        router.route(other.id, event(5, wt_tui::UiEventKind::HandoffDeclined));
        assert!(waiting.events.try_recv().is_err());
        drop(waiting);
        // A finished wait hears nothing more, and a new one only its own.
        router.route(terminal.id, event(5, wt_tui::UiEventKind::HandoffDeclined));
        let mut again = router.subscribe(&terminal, 5);
        assert!(again.events.try_recv().is_err());
        router.route(terminal.id, event(5, wt_tui::UiEventKind::CreationBound));
        assert_eq!(
            again.events.try_recv().unwrap(),
            wt_tui::UiEventKind::CreationBound
        );
        // The other terminal leaving ends nothing of this one's.
        other.leave();
        router.close_terminal(other.id);
        router.route(terminal.id, event(5, wt_tui::UiEventKind::CreationDeclined));
        assert_eq!(
            again.events.try_recv().unwrap(),
            wt_tui::UiEventKind::CreationDeclined
        );
        // Once a terminal has left, a new wait of its own ends at once.
        terminal.leave();
        router.close_terminal(terminal.id);
        let mut late = router.subscribe(&terminal, 6);
        assert!(matches!(
            late.events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    }
    use wt_tui::UiAction;

    fn session(program: &str) -> wt_app_core::harness::PreparedSession {
        wt_app_core::harness::PreparedSession {
            program: program.into(),
            args: Vec::new(),
            cwd: std::env::temp_dir(),
        }
    }

    fn exited(code: i32, stderr: &str, term: Option<&str>) -> wt_tui::UiEventKind {
        wt_tui::UiEventKind::HandoffExited(wt_tui::HandoffExit {
            code: Some(code),
            status: format!("exit status: {code}"),
            stderr: stderr.into(),
            term: term.map(str::to_owned),
        })
    }

    fn run_step(reply: UiReply) -> wt_tui::HandoffCommand {
        match reply.handoff {
            Some(wt_tui::HandoffStep::Run(command)) => command,
            other => panic!("expected a command, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_declined_handoff_releases_the_controller_without_ending_it() {
        let (replies, router, mut received) = replies_for(42, 7);
        let task = tokio::spawn(async move {
            handoff_prepared(session("tmux"), &replies, &CancellationToken::new()).await
        });
        let reply = received.recv().await.unwrap();
        assert_eq!(reply.operation_id, Some(42));
        assert_eq!(reply.ui_generation, Some(7));
        let command = run_step(reply);
        assert_eq!(
            std::path::Path::new(&command.program).file_name(),
            Some(std::ffi::OsStr::new("tmux"))
        );
        // The terminal finds the server where this process does.
        assert_eq!(
            command.env,
            [("TMUX_TMPDIR".into(), std::env::var_os("TMUX_TMPDIR"))]
        );
        router.route(event(42, wt_tui::UiEventKind::HandoffDeclined));
        let result = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!result.failed);
        assert_eq!(result.outcome, Some(wt_tui::ReplyOutcome::NoChange));
        assert!(result.message.is_empty());
        // Nothing ran, so there is nothing to end.
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_terminal_that_leaves_mid_session_releases_the_controller() {
        let (replies, router, mut received) = replies_for(42, 7);
        let task = tokio::spawn(async move {
            handoff_prepared(session("tmux"), &replies, &CancellationToken::new()).await
        });
        received.recv().await.unwrap();
        router.close();
        let result = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the controller waited on a terminal that left")
            .unwrap()
            .unwrap();
        assert_eq!(result.outcome, Some(wt_tui::ReplyOutcome::NoChange));
    }

    #[tokio::test]
    async fn failed_attach_retains_the_cause_after_resuming_the_board() {
        let (replies, router, mut received) = replies_for(1, 7);
        let task = tokio::spawn(async move {
            handoff_prepared(session("tmux"), &replies, &CancellationToken::new()).await
        });
        received.recv().await.unwrap();
        router.route(event(
            1,
            exited(1, "\x1b[31mno such session: missing\x1b[0m\n", None),
        ));
        let Some(wt_tui::HandoffStep::End {
            error: Some(resumed),
        }) = received.recv().await.unwrap().handoff
        else {
            panic!("the handoff ended without its failure");
        };
        assert_eq!(
            resumed,
            "tmux client exited with exit status: 1: no such session: missing"
        );
        let error = format!("{:#}", task.await.unwrap().unwrap_err());
        assert_eq!(resumed, error);
    }

    /// tmux reads the terminal's TERM, which in a service is not the
    /// controller's own.
    #[tokio::test]
    async fn an_unusable_terminal_is_named_by_the_terminal_s_term() {
        for (term, named) in [(Some("xterm-ghostty"), "xterm-ghostty"), (None, "unset")] {
            let (replies, router, mut received) = replies_for(1, 7);
            let task = tokio::spawn(async move {
                handoff_prepared(session("tmux"), &replies, &CancellationToken::new()).await
            });
            received.recv().await.unwrap();
            router.route(event(
                1,
                exited(
                    1,
                    "open terminal failed: missing or unsuitable terminal",
                    term,
                ),
            ));
            let error = format!("{:#}", task.await.unwrap().unwrap_err());
            assert_eq!(
                error,
                format!(
                    "tmux client exited with exit status: 1: open terminal failed: missing or unsuitable terminal (TERM={named})"
                )
            );
        }
    }

    #[tokio::test]
    async fn a_client_that_could_not_start_fails_the_request() {
        let (replies, router, mut received) = replies_for(1, 7);
        let task = tokio::spawn(async move {
            handoff_prepared(session("tmux"), &replies, &CancellationToken::new()).await
        });
        received.recv().await.unwrap();
        router.route(event(
            1,
            wt_tui::UiEventKind::HandoffNotStarted {
                message: "No such file or directory (os error 2)".into(),
            },
        ));
        let error = format!("{:#}", task.await.unwrap().unwrap_err());
        assert_eq!(
            error,
            "attach tmux client: No such file or directory (os error 2)"
        );
        assert!(matches!(
            received.recv().await.unwrap().handoff,
            Some(wt_tui::HandoffStep::End { error: Some(_) })
        ));
    }

    /// A private navigation code with no worktree to navigate returns to the
    /// board, like a clean exit.
    #[tokio::test]
    async fn a_session_without_navigation_returns_to_the_board_on_a_navigation_code() {
        let (replies, router, mut received) = replies_for(1, 7);
        let task = tokio::spawn(async move {
            handoff_prepared(session("tmux"), &replies, &CancellationToken::new()).await
        });
        received.recv().await.unwrap();
        router.route(event(1, exited(110, "", None)));
        assert_eq!(
            received.recv().await.unwrap().handoff,
            Some(wt_tui::HandoffStep::End { error: None })
        );
        assert_eq!(
            task.await.unwrap().unwrap().message,
            "Returned from session"
        );
    }

    #[tokio::test]
    async fn a_session_request_records_its_preparation_apart_from_the_time_attached() {
        let accepted = Instant::now();
        let (sender, mut received) = tokio::sync::mpsc::channel(4);
        let router = EventRouter::default();
        let link = TerminalLink::for_test(1, sender);
        let replies = Arc::new(RequestReplies::new(link.clone(), router.clone(), 9, 1));
        // Preparation: resolving the target, starting the session. A notice
        // sent meanwhile is not the handoff.
        tokio::time::sleep(Duration::from_millis(80)).await;
        replies.send(UiReply::message("Connecting…")).await.unwrap();
        assert!(replies.handoff_started().is_none());
        let session = tokio::spawn({
            let replies = replies.clone();
            async move { handoff_prepared(session("tmux"), &replies, &CancellationToken::new()).await }
        });
        while received.recv().await.unwrap().handoff.is_none() {}
        // The second the person sits in the session.
        tokio::time::sleep(Duration::from_secs(1)).await;
        router.route(link.id, event(9, exited(0, "", None)));
        session.await.unwrap().unwrap();
        let run = accepted.elapsed();
        let prepared = replies
            .handoff_started()
            .expect("the handoff was stamped")
            .saturating_duration_since(accepted);
        assert!(prepared >= Duration::from_millis(80), "{prepared:?}");
        // The second the person sat in the session is not preparation.
        assert!(
            run - prepared >= Duration::from_millis(900),
            "{prepared:?} of {run:?}"
        );

        let (logging, output) = capture_logs();
        log_request(
            link.id,
            9,
            "open session",
            Some("row"),
            &Lane::Terminal(None, Some("row".into()), 0),
            RequestTimes {
                queued: Duration::ZERO,
                run,
                prepared: Some(prepared),
            },
            "ok",
            false,
        );
        drop(logging);
        let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let record: serde_json::Value = serde_json::from_str(logs.trim()).unwrap();
        let fields = &record["fields"];
        assert_eq!(fields["prepared_ms"], prepared.as_millis() as u64);
        assert!(
            fields["run_ms"].as_u64().unwrap() >= fields["prepared_ms"].as_u64().unwrap() + 900
        );
    }

    /// A shutdown stops the controller's wait; the session the terminal runs
    /// is the person's to end.
    #[tokio::test]
    async fn shutdown_during_handoff_is_a_no_change_not_an_attach_failure() {
        let (replies, _router, mut received) = replies_for(3, 4);
        let shutdown = CancellationToken::new();
        let worker_shutdown = shutdown.clone();
        let task = tokio::spawn(async move {
            handoff_prepared(session("tmux"), &replies, &worker_shutdown).await
        });
        received.recv().await.unwrap();
        shutdown.cancel();
        let reply = task.await.unwrap().unwrap();
        assert_eq!(reply.outcome, Some(wt_tui::ReplyOutcome::NoChange));
    }

    /// Through the whole controller: a creation whose row the terminal could
    /// not bind creates nothing.
    #[tokio::test]
    async fn a_declined_creation_sends_no_checkout_mutation() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let host = Arc::new(crate::host_service::HostService::start(
            &scope,
            fixture.ctx.clone(),
            CancellationToken::new(),
        ));
        let fleet = crate::remote_board::start(&scope, &fixture.ctx, host);
        let controller = start(&scope, fixture.ctx.clone(), fleet);
        let mut actions = controller
            .hub()
            .attach(crate::terminal_hub::AttachOptions::in_process())
            .unwrap()
            .actions;
        // Nobody waits on an unknown operation; it changes nothing.
        actions
            .events
            .send(event(999, wt_tui::UiEventKind::CreationBound))
            .unwrap();
        actions
            .requests
            .send(wt_tui::UiRequest {
                id: 11,
                generation: 1,
                action: UiAction::Create {
                    placement: None,
                    input: "declined-tree".into(),
                },
                cancellation: None,
            })
            .await
            .unwrap();
        let reply = loop {
            let mut reply = tokio::time::timeout(Duration::from_secs(30), actions.replies.recv())
                .await
                .expect("the controller answers")
                .expect("the controller is running");
            if reply.operation_id != Some(11) || reply.progress.is_some() {
                continue;
            }
            if let Some(prepared) = reply.creation_prepared.take() {
                assert_eq!(prepared.key, "declined-tree");
                actions
                    .events
                    .send(event(11, wt_tui::UiEventKind::CreationDeclined))
                    .unwrap();
                continue;
            }
            break reply;
        };
        assert_eq!(reply.message, "Creation cancelled before checkout started");
        assert_eq!(reply.outcome, Some(wt_tui::ReplyOutcome::NoChange));
        let checkout = fixture.ctx.config.paths.worktree_root.join("declined-tree");
        assert!(!checkout.exists(), "a declined creation made a checkout");
        let branches = std::process::Command::new("git")
            .args(["branch", "--list", "declined-tree"])
            .current_dir(&fixture.ctx.config.paths.main_clone)
            .output()
            .unwrap();
        assert!(
            branches.stdout.is_empty(),
            "a declined creation made a branch"
        );
        scope.cancel();
        controller.shutdown().await.unwrap();
        let _ = scope.shutdown(Duration::from_secs(5)).await;
        fixture.close().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_keeps_accepted_work_alive_past_the_notice_deadline() {
        let cancel = CancellationToken::new();
        let (finish, work) = tokio::sync::oneshot::channel();
        let (finish_automation, automation) = tokio::sync::oneshot::channel();
        let controller = Controller {
            task: tokio::spawn(async move {
                work.await.unwrap();
            }),
            cancel: cancel.clone(),
            automations: wt_sources::automation_source::AutomationDrain::new(
                CancellationToken::new(),
                tokio::spawn(async move {
                    automation.await.unwrap();
                }),
            ),
            hub: TerminalHub::new().0,
        };
        let shutdown = tokio::spawn(controller.shutdown());
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert!(!cancel.is_cancelled());
        assert!(!shutdown.is_finished());
        finish.send(()).unwrap();
        tokio::task::yield_now().await;
        assert!(
            !cancel.is_cancelled(),
            "accepted automation still owns its command token"
        );
        assert!(!shutdown.is_finished());
        finish_automation.send(()).unwrap();
        shutdown.await.unwrap().unwrap();
        assert!(cancel.is_cancelled());
    }

    /// JSON log records written on this thread while the guard lives.
    pub(crate) fn capture_logs() -> (
        tracing::subscriber::DefaultGuard,
        Arc<std::sync::Mutex<Vec<u8>>>,
    ) {
        #[derive(Clone)]
        struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for LogWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        /// Parallel tests hit these callsites with no subscriber. Reporting
        /// `sometimes` keeps any interest rebuilt while this subscriber is
        /// alive from caching `never`, so each event asks it directly.
        struct PerEventInterest;

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for PerEventInterest {
            fn register_callsite(
                &self,
                _: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                tracing::subscriber::Interest::sometimes()
            }
        }

        use tracing_subscriber::layer::SubscriberExt;
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .without_time()
            .with_ansi(false)
            .with_writer({
                let output = output.clone();
                move || LogWriter(output.clone())
            })
            .finish()
            .with(PerEventInterest);
        (tracing::subscriber::set_default(subscriber), output)
    }

    #[tokio::test]
    async fn a_request_is_answered_and_logged_once_with_its_lane_and_timings() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let (logging, output) = capture_logs();
        let scope = TaskScope::new();
        let host = Arc::new(crate::host_service::HostService::start(
            &scope,
            fixture.ctx.clone(),
            CancellationToken::new(),
        ));
        let fleet = crate::remote_board::start(&scope, &fixture.ctx, host);
        let controller = start(&scope, fixture.ctx.clone(), fleet);
        let mut actions = controller
            .hub()
            .attach(crate::terminal_hub::AttachOptions::in_process())
            .unwrap()
            .actions;
        actions
            .requests
            .send(wt_tui::UiRequest {
                id: 7,
                generation: 3,
                action: UiAction::FoldSection {
                    key: "private-section".into(),
                    folded: true,
                },
                cancellation: None,
            })
            .await
            .unwrap();
        let reply = loop {
            let reply = tokio::time::timeout(Duration::from_secs(30), actions.replies.recv())
                .await
                .expect("the controller answers")
                .expect("the controller is running");
            if reply.operation_id == Some(7) && reply.progress.is_none() {
                break reply;
            }
        };
        assert!(matches!(
            reply.outcome,
            Some(wt_tui::ReplyOutcome::Accepted(_))
        ));
        assert_eq!(reply.ui_generation, Some(3));
        scope.cancel();
        controller.shutdown().await.unwrap();
        let _ = scope.shutdown(Duration::from_secs(5)).await;
        fixture.close().await.unwrap();
        drop(logging);

        let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let records = logs
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|record| record["fields"]["message"] == "controller request")
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 1, "{logs}");
        let record = &records[0];
        assert_eq!(record["level"], "INFO");
        let fields = &record["fields"];
        assert_eq!(fields["operation_id"], 7);
        assert_eq!(fields["operation"], "fold section");
        assert_eq!(fields["lane"], "presentation");
        assert_eq!(fields["host"], "local");
        assert_eq!(fields["outcome"], "ok");
        assert!(fields["queued_ms"].is_u64() && fields["run_ms"].is_u64());
        // The record names the operation, never what it carried.
        assert!(!record.to_string().contains("private-section"));
    }

    #[test]
    fn request_records_name_the_outcome_and_the_executing_host() {
        assert_eq!(request_outcome(&UiReply::message("done"), false), "ok");
        assert_eq!(request_outcome(&UiReply::failure("no"), false), "failed");
        assert_eq!(request_outcome(&UiReply::stale("changed"), false), "stale");
        assert_eq!(
            request_outcome(&UiReply::uncertain("lost"), false),
            "uncertain"
        );
        assert_eq!(
            request_outcome(&UiReply::no_change("Request cancelled"), true),
            "cancelled"
        );
        let (logging, output) = capture_logs();
        log_request(
            TerminalId::test(1),
            1,
            "remove worktree",
            Some("row"),
            &Lane::Removal(Some("builder".into()), "row".into()),
            RequestTimes {
                queued: Duration::from_millis(1500),
                run: Duration::from_millis(20),
                prepared: None,
            },
            "ok",
            false,
        );
        log_request(
            TerminalId::test(1),
            2,
            "clean worktrees",
            Some("a, b"),
            &cleanup([(None, "a"), (Some("builder".into()), "b")]),
            RequestTimes {
                queued: Duration::ZERO,
                run: Duration::ZERO,
                prepared: None,
            },
            "failed",
            false,
        );
        // The terminal's own reads are routine: only a failed or slow one
        // is worth a line at this level.
        let prefetch = Lane::Prefetch(None);
        let quick = Duration::from_millis(40);
        for (id, run, outcome) in [
            (3, quick, "ok"),
            (4, quick, "cancelled"),
            (5, quick, "replaced"),
            (6, quick, "failed"),
            (7, Duration::from_millis(1200), "ok"),
        ] {
            log_request(
                TerminalId::test(1),
                id,
                "prefetch action palette",
                None,
                &prefetch,
                RequestTimes {
                    queued: quick,
                    run,
                    prepared: None,
                },
                outcome,
                true,
            );
        }
        drop(logging);
        let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let records = logs
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            records
                .iter()
                .map(|record| record["fields"]["operation_id"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 6, 7],
            "{logs}"
        );
        let fields = &records[0]["fields"];
        assert_eq!(fields["host"], "builder");
        assert_eq!(fields["lane"], "removal");
        assert_eq!(fields["target"], "row");
        assert_eq!(records[1]["fields"]["target"], "a, b");
        assert_eq!(fields["queued_ms"], 1500);
        assert_eq!(fields["run_ms"], 20);
        assert!(fields.get("prepared_ms").is_none(), "{fields}");
        assert_eq!(records[1]["fields"]["host"], "fleet");
        assert_eq!(records[1]["fields"]["lane"], "cleanup");
    }

    #[test]
    fn a_queued_request_names_what_it_waits_for() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let terminal = TerminalLink::for_test(1, sender);
        let queued = |action: UiAction| Queued {
            request: wt_tui::UiRequest {
                id: 1,
                generation: 0,
                action,
                cancellation: None,
            },
            terminal: terminal.clone(),
            accepted_at: Instant::now(),
            background: false,
            _room: None,
        };
        let restack = UiAction::Restack { key: "row".into() };
        let remove = UiAction::Remove {
            key: "later".into(),
            force: false,
            revision: None,
            seen: None,
        };
        let pending = VecDeque::from([
            (lane_for(&restack).unwrap(), queued(restack)),
            (lane_for(&remove).unwrap(), queued(remove)),
        ]);
        let busy = Admission::from([Lane::Creation(None)]);
        let running = HashMap::new();
        // Nothing running excludes the later removal: it keeps its place
        // behind the whole-host request that arrived first.
        assert_eq!(
            waiting_reason(&busy, &running, &pending, 1),
            "waiting behind queued restack on this machine"
        );
    }

    #[test]
    fn remote_create_failure_restores_input_but_ambiguous_outcome_does_not() {
        let retry = Some((Some("builder".into()), "keep my title".into(), None));
        let failed = UiReply {
            failed: true,
            message: "branch already exists".into(),
            ..Default::default()
        };
        let reply = action_reply(Ok(failed), retry.clone());
        assert_eq!(reply.modal_host.as_deref(), Some("builder"));
        assert!(
            matches!(reply.modal, Some(wt_tui::UiModal::Text { initial, .. }) if initial == "keep my title")
        );
        let ambiguous = crate::remote_host::RemoteHostError::Ambiguous {
            host: "builder".into(),
            detail: "SSH stream closed".into(),
        };
        let reply = action_reply(Err(ambiguous.into()), retry);
        assert!(!reply.failed);
        assert_eq!(reply.outcome, Some(wt_tui::ReplyOutcome::Uncertain));
        assert!(reply.message.contains("ambiguous"));
        assert!(reply.modal.is_none());
    }

    #[test]
    fn a_notice_is_a_plain_toast_not_a_failure() {
        let reply = action_reply(Err(notice("already at top")), None);
        assert!(!reply.failed);
        assert!(reply.notice);
        assert_eq!(reply.message, "already at top");
    }

    #[test]
    fn failures_and_ambiguity_are_logged_once_as_attention_but_notice_is_not() {
        use std::sync::Arc;

        #[derive(Clone)]
        struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for LogWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        /// Parallel tests hit these callsites with no subscriber. Reporting
        /// `sometimes` keeps any interest rebuilt while this subscriber is
        /// alive from caching `never`, so each event asks it directly.
        struct PerEventInterest;

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for PerEventInterest {
            fn register_callsite(
                &self,
                _: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                tracing::subscriber::Interest::sometimes()
            }
        }

        use tracing_subscriber::layer::SubscriberExt;
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .without_time()
            .with_ansi(false)
            .with_writer({
                let output = output.clone();
                move || LogWriter(output.clone())
            })
            .finish()
            .with(PerEventInterest);
        let emit = || {
            action_reply(Ok(UiReply::failure("GitHub rejected the update")), None);
            action_reply_with_context(
                Err(anyhow::anyhow!("remote connection failed")),
                None,
                Some(&ActionLogContext {
                    terminal: 1,
                    operation_id: 7,
                    operation: "remove worktree".into(),
                    host: "MaxBook".into(),
                    target: Some("new-frontend".into()),
                    pr: None,
                }),
            );
            // Configured actions and GitHub writes name their own operation,
            // checkout and pinned pull request rather than a generic action.
            let run = UiAction::RunAction {
                surface: wt_tui::ActionSurface::Row {
                    key: "review-row".into(),
                },
                id: "address-pr-review".into(),
                arg: None,
                extras: String::new(),
                seen: None,
            };
            action_reply_with_context(
                Ok(UiReply::failure("Codex delivery failed")),
                None,
                Some(&ActionLogContext::for_action(
                    TerminalId::test(1),
                    8,
                    &run,
                    &lane_for(&run).unwrap(),
                )),
            );
            let auto_merge = UiAction::GithubSetAutoMerge {
                key: wt_core::remote_worktree_ledger_key("builder", "auto-row"),
                enable: true,
                pin: Some(wt_tui::PrPin {
                    number: 42,
                    head_sha: Some("abc".into()),
                }),
            };
            action_reply_with_context(
                Ok(UiReply::failure("auto-merge rejected")),
                None,
                Some(&ActionLogContext::for_action(
                    TerminalId::test(1),
                    9,
                    &auto_merge,
                    &lane_for(&auto_merge).unwrap(),
                )),
            );
            action_reply(
                Err(crate::remote_host::RemoteHostError::Ambiguous {
                    host: "builder".into(),
                    detail: "reply was lost after send".into(),
                }
                .into()),
                None,
            );
            action_reply(Err(notice("already at top")), None);
        };
        let guard = tracing::subscriber::set_default(subscriber);
        // Callsite interest is process-global: a parallel test that first
        // reaches one of these callsites with no subscriber can cache it as
        // disabled concurrently with our rebuild. Rebuild and re-emit until
        // the cache includes this subscriber, then judge the last pass only.
        for _ in 0..50 {
            output.lock().unwrap().clear();
            tracing::callsite::rebuild_interest_cache();
            emit();
            if output
                .lock()
                .unwrap()
                .iter()
                .filter(|byte| **byte == b'\n')
                .count()
                >= 5
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(guard);
        tracing::callsite::rebuild_interest_cache();

        let output = output.lock().unwrap().clone();
        let log = String::from_utf8(output).unwrap();
        let events = log
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 5, "{log}");
        assert_eq!(
            events
                .iter()
                .filter(|event| event["fields"]["event_channel"] == "attention")
                .count(),
            5,
            "{log}"
        );
        let by_id = |id: u64| {
            events
                .iter()
                .find(|event| event["fields"]["operation_id"] == id)
                .unwrap_or_else(|| panic!("operation {id} logged: {log}"))
        };
        let run = by_id(8);
        assert_eq!(run["fields"]["operation"], "run action address-pr-review");
        assert_eq!(run["fields"]["worktree"], "review-row");
        assert_eq!(run["fields"]["host"], "local host");
        assert!(run["fields"].get("pr").is_none(), "{log}");
        let auto_merge = by_id(9);
        assert_eq!(
            auto_merge["fields"]["operation"],
            "change pull request auto-merge"
        );
        assert_eq!(auto_merge["fields"]["worktree"], "auto-row");
        assert_eq!(auto_merge["fields"]["host"], "builder");
        assert_eq!(auto_merge["fields"]["pr"], 42);
        assert!(!log.contains("host action"), "{log}");
        assert!(
            events
                .iter()
                .all(|event| event["fields"]["event_source"] == "wt"),
            "{log}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["fields"]["event_text"] == "GitHub rejected the update")
                .count(),
            1,
            "{log}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["fields"]["event_text"]
                    .as_str()
                    .is_some_and(|text| text.contains("remote connection failed")))
                .count(),
            1,
            "{log}"
        );
        let contextual = events
            .iter()
            .find(|event| event["fields"]["operation_id"] == 7)
            .expect("contextual failure event");
        assert_eq!(contextual["fields"]["operation"], "remove worktree");
        assert_eq!(contextual["fields"]["host"], "MaxBook");
        assert_eq!(contextual["fields"]["worktree"], "new-frontend");
        assert!(
            contextual["fields"]["event_text"]
                .as_str()
                .unwrap()
                .contains("remove worktree on MaxBook for new-frontend")
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["fields"]["event_text"]
                    .as_str()
                    .is_some_and(|text| text.contains("result is unknown")))
                .count(),
            1,
            "{log}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["level"] == "WARN")
                .count(),
            1,
            "{log}"
        );
        assert!(!log.contains("already at top"), "{log}");
    }

    #[test]
    fn metadata_has_reserved_capacity_during_unrelated_removals() {
        // Exercise routing as well as admission, including managed hosts, so
        // no entry point regresses to a host lane.
        for host in [None, Some("MaxBook".to_owned())] {
            let route = |action| match &host {
                Some(host) => UiAction::OnHost {
                    host: Some(host.clone()),
                    action: Box::new(action),
                },
                None => action,
            };
            let actions = [
                UiAction::SetTitle {
                    key: "selected".into(),
                    title: "new title".into(),
                },
                UiAction::SetIssueOverride {
                    key: "selected".into(),
                    issue_id: None,
                },
                UiAction::SetStatus {
                    key: "selected".into(),
                    state: None,
                    note: None,
                    verify_after_merge: None,
                    verify_in: None,
                    seen: None,
                },
            ];
            let busy = (0..4)
                .map(|i| Lane::Removal(host.clone(), format!("other-{i}")))
                .collect();
            for action in actions {
                let action = route(action);
                let lane = lane_for(&action).unwrap();
                assert_eq!(lane, Lane::Metadata(host.clone(), "selected".into()));
                let mut pending = VecDeque::from([(lane.clone(), action.clone())]);
                assert_eq!(
                    take_available(&mut pending, &busy),
                    Some((lane.clone(), action))
                );
                assert!(lanes_conflict(
                    &lane,
                    &Lane::Removal(host.clone(), "selected".into())
                ));
                assert!(lanes_conflict(&lane, &lane));
                assert!(!lanes_conflict(&lane, &Lane::Host(host.clone())));
                assert!(lanes_conflict(
                    &lane,
                    &cleanup([(host.clone(), "selected")])
                ));
                assert!(!lanes_conflict(&lane, &cleanup([(host.clone(), "other")])));
                assert!(!lanes_conflict(&lane, &Lane::Creation(host.clone())));
            }
        }
    }

    #[test]
    fn metadata_does_not_wait_for_compaction_or_github_host_jobs() {
        let action = wt_tui::UiAction::SetTitle {
            key: "selected".into(),
            title: "Saved now".into(),
        };
        let lane = lane_for(&action).unwrap();
        let busy = Admission::from([
            Lane::Host(None),
            Lane::Host(Some("one".into())),
            Lane::Host(Some("two".into())),
            Lane::Host(Some("three".into())),
        ]);
        let mut pending = VecDeque::from([(lane.clone(), action.clone())]);
        assert_eq!(take_available(&mut pending, &busy), Some((lane, action)));
    }

    #[test]
    fn preferences_and_checkout_actions_do_not_wait_for_creation_on_either_host() {
        use wt_tui::UiAction;
        for host in [None, Some("MaxBook".to_owned())] {
            for action in [
                UiAction::CyclePrimary,
                UiAction::CancelAutomations,
                UiAction::ToggleAutomations {
                    key: None,
                    seen: None,
                },
                UiAction::GithubMarkReady {
                    key: "existing".into(),
                    pin: None,
                },
                UiAction::DiscoverSessions {
                    key: Some("existing".into()),
                    target: wt_tui::SessionTarget::Harness,
                },
            ] {
                let action = UiAction::OnHost {
                    host: host.clone(),
                    action: Box::new(action),
                };
                let lane = lane_for(&action).unwrap();
                let mut pending = VecDeque::from([(lane.clone(), action.clone())]);
                assert_eq!(
                    take_available(
                        &mut pending,
                        &Admission::from([Lane::Creation(host.clone())])
                    ),
                    Some((lane, action))
                );
            }
            let action = UiAction::OnHost {
                host: host.clone(),
                action: Box::new(UiAction::CyclePrimary),
            };
            let lane = lane_for(&action).unwrap();
            let mut pending = VecDeque::from([(lane.clone(), action.clone())]);
            let busy = (0..4)
                .map(|i| Lane::Removal(host.clone(), format!("busy-{i}")))
                .collect();
            assert_eq!(take_available(&mut pending, &busy), Some((lane, action)));
        }
    }

    #[test]
    fn target_commands_keep_real_conflicts_and_control_capacity_is_bounded() {
        let target = Lane::Target(Some("MaxBook".into()), "existing".into());
        for (other, expected) in [
            (
                Lane::Removal(Some("MaxBook".into()), "existing".into()),
                true,
            ),
            (Lane::Removal(Some("MaxBook".into()), "other".into()), false),
            (Lane::Removal(None, "existing".into()), false),
            (
                Lane::Terminal(Some("MaxBook".into()), Some("existing".into()), 0),
                false,
            ),
            (Lane::Host(Some("MaxBook".into())), true),
            (cleanup([(Some("MaxBook".into()), "existing")]), true),
            (cleanup([(Some("MaxBook".into()), "other")]), false),
            (cleanup([(None, "existing")]), false),
        ] {
            assert_eq!(lanes_conflict(&target, &other), expected);
            assert_eq!(lanes_conflict(&other, &target), expected);
        }
        let stop = Lane::SessionControl(Some("MaxBook".into()), Some("existing".into()));
        let terminal = Lane::Terminal(Some("MaxBook".into()), Some("existing".into()), 0);
        assert!(lanes_conflict(&stop, &terminal));
        assert!(lanes_conflict(&terminal, &stop));
        assert!(!lanes_conflict(
            &stop,
            &Lane::Terminal(None, Some("existing".into()), 0)
        ));
        // One control at a time per host; a view control is this device's own.
        let mut pending = VecDeque::from([(Lane::HostControl(None), ())]);
        assert!(
            take_available(&mut pending, &Admission::from([Lane::HostControl(None)])).is_none()
        );
        assert!(take_available(&mut pending, &Admission::from([Lane::ViewControl])).is_some());
    }

    #[test]
    fn progress_is_not_a_completion_or_a_worker_protocol_message() {
        let reply = progress_reply(7, 9, "create worktree: running (3s)".into());
        assert_eq!(reply.operation_id, Some(7));
        assert_eq!(reply.ui_generation, Some(9));
        assert!(reply.outcome.is_none());
        assert!(!reply.failed);
        let wire = serde_json::to_value(&reply).unwrap();
        assert!(wire.get("progress").is_none());
        assert!(
            serde_json::from_value::<UiReply>(wire)
                .unwrap()
                .progress
                .is_none()
        );
    }

    #[test]
    fn a_background_read_never_holds_a_menu_the_user_is_waiting_for() {
        let warm = lane_for(&wt_tui::UiAction::DiscoverSessions {
            key: Some("one".into()),
            target: wt_tui::SessionTarget::Harness,
        })
        .unwrap();
        assert_eq!(warm, Lane::Prefetch(None));
        let menu = Lane::Preparation(None);
        // A running prefetch leaves the preparation slot free...
        let mut pending = VecDeque::from([(warm.clone(), 1), (menu.clone(), 2)]);
        let busy = Admission::from([warm.clone()]);
        assert_eq!(take_available(&mut pending, &busy), Some((menu.clone(), 2)));
        // ...and only one prefetch runs at a time.
        assert_eq!(take_available(&mut pending, &busy), None);
        // A foreground preparation does not wait for the prefetch either.
        let mut pending = VecDeque::from([(warm.clone(), 3)]);
        let busy = Admission::from([menu]);
        assert_eq!(take_available(&mut pending, &busy), Some((warm, 3)));
    }

    #[test]
    fn metadata_admission_is_bounded_without_consuming_ordinary_capacity() {
        let active = Lane::Metadata(None, "first".into());
        let next = Lane::Metadata(None, "second".into());
        let removal = Lane::Removal(None, "third".into());
        let mut pending = VecDeque::from([(next.clone(), 1), (removal.clone(), 2)]);
        let busy = Admission::from([active]);
        assert_eq!(take_available(&mut pending, &busy), Some((removal, 2)));
        assert_eq!(take_available(&mut pending, &busy), None);
        assert_eq!(
            take_available(&mut pending, &Admission::default()),
            Some((next, 1))
        );
    }

    #[test]
    fn busy_host_preserves_its_order_without_blocking_other_hosts() {
        let remote = Lane::Host(Some("builder".into()));
        let local = Lane::Host(None);
        let title = |value: &str| UiAction::SetTitle {
            key: "same".into(),
            title: value.into(),
        };
        let mut pending = VecDeque::from([
            (remote.clone(), title("first")),
            (remote.clone(), title("second")),
            (local.clone(), title("local")),
        ]);
        let busy = Admission::from([remote.clone()]);
        assert_eq!(
            take_available(&mut pending, &busy),
            Some((local, title("local")))
        );
        assert_eq!(take_available(&mut pending, &busy), None);
        assert_eq!(
            take_available(&mut pending, &Admission::default()),
            Some((remote.clone(), title("first")))
        );
        assert_eq!(
            take_available(&mut pending, &Admission::default()),
            Some((remote, title("second")))
        );
    }

    #[test]
    fn read_only_preparations_run_in_a_lane_separate_from_host_mutations() {
        let preparation = UiAction::PrepareRemove { key: "row".into() };
        let mutation = UiAction::Remove {
            key: "row".into(),
            force: false,
            revision: Some(wt_tui::RemovalRevision {
                key: "row".into(),
                path: "/work/row".into(),
                branch: "row".into(),
                head: "head".into(),
                digest: "digest".into(),
                hazards: vec![],
                published_base: None,
            }),
            seen: None,
        };
        let preparation_lane = lane_for(&preparation).unwrap();
        let mutation_lane = lane_for(&mutation).unwrap();
        assert_eq!(preparation_lane, Lane::Preparation(None));
        assert_eq!(mutation_lane, Lane::Removal(None, "row".into()));
        assert!(!lanes_conflict(&preparation_lane, &mutation_lane));

        let mut pending = VecDeque::from([
            (preparation_lane.clone(), preparation.clone()),
            (mutation_lane.clone(), mutation),
        ]);
        let busy = Admission::from([Lane::Host(None)]);
        assert_eq!(
            take_available(&mut pending, &busy),
            Some((preparation_lane, preparation))
        );
    }

    #[test]
    fn cleanup_owns_only_the_checkouts_it_removes() {
        assert_eq!(
            lane_for(&UiAction::CleanupTargets { targets: vec![] }).unwrap(),
            Lane::FleetCleanup(BTreeSet::new())
        );
    }

    #[test]
    fn durable_removal_only_blocks_same_target_and_global_host_operations() {
        let active = Lane::Removal(None, "old-worktree".into());
        let other_remove = Lane::Removal(None, "other-worktree".into());
        let create = lane_for(&UiAction::Create {
            placement: None,
            input: "new".into(),
        })
        .unwrap();
        assert_eq!(create, Lane::Creation(None));
        assert!(!lanes_conflict(&active, &other_remove));
        assert!(!lanes_conflict(&active, &create));
        assert!(lanes_conflict(&active, &Lane::Host(None)));
        assert!(lanes_conflict(&active, &cleanup([(None, "old-worktree")])));
        assert!(!lanes_conflict(&active, &cleanup([(None, "unrelated")])));

        let mut pending = VecDeque::from([
            (other_remove.clone(), "other removal"),
            (create.clone(), "new creation"),
            (
                Lane::Removal(None, "old-worktree".into()),
                "same-target removal",
            ),
            (Lane::Host(None), "global host write"),
        ]);
        let busy = Admission::from([active]);
        assert_eq!(
            take_available(&mut pending, &busy),
            Some((other_remove, "other removal"))
        );
        assert_eq!(
            take_available(&mut pending, &busy),
            Some((create, "new creation"))
        );
        assert_eq!(take_available(&mut pending, &busy), None);
    }

    #[test]
    fn operation_log_targets_are_safe_slugs_not_qualified_keys_or_user_input() {
        let key = wt_core::remote_worktree_ledger_key("MaxBook", "new-frontend");
        assert_eq!(
            action_target(&UiAction::Remove {
                key,
                force: true,
                revision: Some(wt_tui::RemovalRevision {
                    key: "new-frontend".into(),
                    path: "/work/new-frontend".into(),
                    branch: "new-frontend".into(),
                    head: "head".into(),
                    digest: "digest".into(),
                    hazards: vec![],
                    published_base: None,
                }),
                seen: None,
            }),
            Some("new-frontend".into())
        );
        assert_eq!(
            action_target(&UiAction::Create {
                placement: None,
                input: "potentially sensitive title".into(),
            }),
            None
        );
    }

    #[test]
    fn shutdown_progress_identifies_the_accepted_operation_and_host() {
        let started = Instant::now() - Duration::from_secs(75);
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let progress = shutdown_progress(
            &RunningAction {
                lane: Lane::Host(Some("MaxBook".into())),
                terminal: Arc::new(TerminalLink::new(
                    TerminalId::test(1),
                    sender,
                    crate::terminal_hub::ReplyBound::Wait,
                    true,
                )),
                cancellation: None,
                request_id: 42,
                generation: 0,
                preparation: false,
                name: "remove worktree".into(),
                target: Some("new-frontend".into()),
                pr: None,
                started,
                admitted: started,
                background: false,
            },
            Instant::now(),
        );
        assert!(progress.contains("remove worktree for new-frontend on MaxBook is running"));
        assert!(progress.contains("1m15s elapsed"));
        assert!(progress.contains("operation 42"));
    }

    #[test]
    fn view_controls_have_reserved_capacity_while_host_work_is_saturated() {
        let busy = Admission::from([
            Lane::Host(None),
            Lane::Host(Some("builder-a".into())),
            Lane::Host(Some("builder-b".into())),
            Lane::Presentation,
        ]);
        let control = UiAction::SetAttentionSeen { at_ms: 42 };
        let control_lane = lane_for(&control).unwrap();
        assert_eq!(control_lane, Lane::ViewControl);
        let mut pending = VecDeque::from([
            (
                Lane::Terminal(None, Some("existing".into()), 0),
                UiAction::EnterHarness {
                    key: "existing".into(),
                    harness: wt_core::HarnessId::Codex,
                },
            ),
            (control_lane.clone(), control.clone()),
        ]);
        assert_eq!(
            take_available(&mut pending, &busy),
            Some((
                Lane::Terminal(None, Some("existing".into()), 0),
                UiAction::EnterHarness {
                    key: "existing".into(),
                    harness: wt_core::HarnessId::Codex
                }
            ))
        );
        assert_eq!(
            take_available(&mut pending, &busy),
            Some((control_lane, control))
        );
        assert_eq!(take_available(&mut pending, &busy), None);
    }

    #[test]
    fn special_terminal_entry_only_waits_for_another_terminal_entry() {
        let terminal = UiAction::Session {
            key: None,
            target: wt_tui::SessionTarget::WtSource,
        };
        assert_eq!(lane_for(&terminal).unwrap(), Lane::Terminal(None, None, 0));
        let mut pending = VecDeque::from([(Lane::Terminal(None, None, 0), terminal.clone())]);
        assert_eq!(
            take_available(
                &mut pending,
                &Admission::from([
                    Lane::Terminal(Some("other-host".into()), Some("one".into()), 0),
                    Lane::Creation(None)
                ])
            ),
            None
        );
        assert_eq!(
            take_available(
                &mut pending,
                &Admission::from([
                    Lane::Creation(None),
                    Lane::Removal(None, "other".into()),
                    cleanup([(None, "other")])
                ])
            ),
            Some((Lane::Terminal(None, None, 0), terminal))
        );
    }

    #[test]
    fn terminal_checkout_conflicts_only_with_removal_or_cleanup_of_that_checkout() {
        let host = "builder".to_owned();
        let terminal = lane_for(&UiAction::Session {
            key: Some(wt_core::remote_worktree_ledger_key(&host, "one")),
            target: wt_tui::SessionTarget::Harness,
        })
        .unwrap();
        assert_eq!(
            terminal,
            Lane::Terminal(Some(host.clone()), Some("one".into()), 0)
        );
        for (other, conflict) in [
            (Lane::Removal(Some(host.clone()), "one".into()), true),
            (Lane::Removal(None, "one".into()), false),
            (Lane::Removal(Some(host.clone()), "two".into()), false),
            (Lane::Host(Some(host.clone())), false),
            (Lane::Creation(Some(host.clone())), false),
            (cleanup([(Some(host.clone()), "one")]), true),
            (cleanup([(Some(host.clone()), "two")]), false),
            (cleanup([(None, "one")]), false),
        ] {
            assert_eq!(lanes_conflict(&terminal, &other), conflict, "{other:?}");
            assert_eq!(
                lanes_conflict(&other, &terminal),
                conflict,
                "symmetric {other:?}"
            );
        }
        let explicit = UiAction::OnHost {
            host: Some(host.clone()),
            action: Box::new(UiAction::EnterHarness {
                key: "one".into(),
                harness: wt_core::HarnessId::Codex,
            }),
        };
        assert_eq!(lane_for(&explicit).unwrap(), terminal);
    }

    #[test]
    fn preparation_has_one_reserved_slot_beyond_four_ordinary_actions() {
        let long_jobs = ["a", "b", "c", "d"].map(|key| Lane::Removal(None, key.into()));
        let busy = Admission::from(long_jobs.clone());
        let preparation = UiAction::PrepareRemove { key: "row".into() };
        let preparation_lane = lane_for(&preparation).unwrap();
        // A fifth long job on a checkout nothing else touches, so the test
        // isolates capacity from conflicts.
        let fifth_long_job = Lane::Action(None, Some("e".into()));
        let creation_lane = Lane::Creation(None);
        let mut pending = VecDeque::from([
            (fifth_long_job, UiAction::HardRefresh),
            (preparation_lane.clone(), preparation.clone()),
            (
                creation_lane.clone(),
                UiAction::Create {
                    placement: None,
                    input: "new-row".into(),
                },
            ),
        ]);
        assert_eq!(
            take_available(&mut pending, &busy),
            Some((preparation_lane.clone(), preparation))
        );
        assert_eq!(
            take_available(&mut pending, &busy),
            Some((
                creation_lane.clone(),
                UiAction::Create {
                    placement: None,
                    input: "new-row".into()
                }
            ))
        );
        let with_reserved = long_jobs
            .into_iter()
            .chain([preparation_lane, creation_lane])
            .collect::<Admission>();
        assert_eq!(take_available(&mut pending, &with_reserved), None);
    }

    #[test]
    fn view_controls_still_serialize_and_do_not_consume_host_capacity() {
        let busy = Admission::from([
            Lane::ViewControl,
            Lane::Host(None),
            Lane::Host(Some("builder-a".into())),
            Lane::Host(Some("builder-b".into())),
        ]);
        let next_host = Lane::Host(Some("builder-c".into()));
        let mut pending = VecDeque::from([
            (Lane::ViewControl, "another view control"),
            (next_host.clone(), "host job"),
        ]);
        assert_eq!(
            take_available(&mut pending, &busy),
            Some((next_host, "host job"))
        );
        assert_eq!(take_available(&mut pending, &busy), None);
        for action in [
            UiAction::SetHistoryActive { active: true },
            UiAction::SetPerf {
                active: true,
                continuous: false,
                refresh: true,
            },
        ] {
            assert_eq!(lane_for(&action).unwrap(), Lane::ViewControl);
        }
    }

    #[test]
    fn qualified_rows_and_captured_create_modals_keep_their_host_lane() {
        let action = UiAction::SetTitle {
            key: wt_core::remote_worktree_ledger_key("builder", "same"),
            title: "title".into(),
        };
        assert_eq!(
            lane_for(&action).unwrap(),
            Lane::Metadata(Some("builder".into()), "same".into())
        );
        let action = UiAction::OnHost {
            host: Some("builder".into()),
            action: Box::new(UiAction::Create {
                placement: None,
                input: "retry title".into(),
            }),
        };
        assert_eq!(
            create_retry(&action),
            Some((Some("builder".into()), "retry title".into(), None))
        );
    }

    #[test]
    fn fleet_cleanup_lane_owns_exactly_its_local_and_remote_targets() {
        let action = UiAction::CleanupTargets {
            targets: vec![
                wt_tui::CleanupTarget {
                    key: "local-row".into(),
                    path: "/local/row".into(),
                    branch: "local-row".into(),
                    head: "head".into(),
                },
                wt_tui::CleanupTarget {
                    key: wt_core::remote_worktree_ledger_key("builder", "remote-row"),
                    path: "/remote/row".into(),
                    branch: "remote-row".into(),
                    head: "head".into(),
                },
            ],
        };
        assert_eq!(
            lane_for(&action).unwrap(),
            cleanup([(None, "local-row"), (Some("builder".into()), "remote-row")])
        );
        assert_eq!(
            lane_for(&UiAction::CleanupTargets { targets: vec![] }).unwrap(),
            Lane::FleetCleanup(BTreeSet::new())
        );
        // An explicit host route owns host-local keys, as host routing does.
        let routed = UiAction::OnHost {
            host: Some("builder".into()),
            action: Box::new(UiAction::CleanupTargets {
                targets: vec![wt_tui::CleanupTarget {
                    key: "remote-local-key".into(),
                    path: "/remote/local".into(),
                    branch: "b".into(),
                    head: "h".into(),
                }],
            }),
        };
        assert_eq!(
            lane_for(&routed).unwrap(),
            cleanup([(Some("builder".into()), "remote-local-key")])
        );
        // A remote worker receives host-local keys without a route.
        assert_eq!(
            lane_for(&UiAction::CleanupTargets {
                targets: vec![wt_tui::CleanupTarget {
                    key: "remote-local-key".into(),
                    path: "/remote/local".into(),
                    branch: "b".into(),
                    head: "h".into(),
                }],
            })
            .unwrap(),
            cleanup([(None, "remote-local-key")])
        );

        let active = lane_for(&action).unwrap();
        let host = Lane::Host(Some("builder".into()));
        assert!(lanes_conflict(&active, &host));
        assert!(lanes_conflict(&host, &active));
        assert!(!lanes_conflict(
            &active,
            &Lane::Host(Some("elsewhere".into()))
        ));
        assert!(lanes_conflict(&active, &cleanup([(None, "unrelated")])));
        assert!(!lanes_conflict(
            &active,
            &Lane::Preparation(Some("builder".into()))
        ));
        let preparation = Lane::Preparation(Some("builder".into()));
        let mut pending = VecDeque::from([(preparation.clone(), "open removal review")]);
        assert_eq!(
            take_available(&mut pending, &Admission::from([active.clone()])),
            Some((preparation, "open removal review"))
        );
        let mut pending = VecDeque::from([(host.clone(), "host mutation")]);
        assert_eq!(
            take_available(&mut pending, &Admission::from([active])),
            None
        );
    }

    #[test]
    fn busy_cleanup_admits_unrelated_checkouts_and_holds_its_own_targets() {
        let remote = Some("builder".to_owned());
        let busy = Admission::from([cleanup([(None, "a"), (remote.clone(), "b")])]);
        for admitted in [
            Lane::Terminal(None, Some("c".into()), 0),
            Lane::Terminal(remote.clone(), Some("c".into()), 0),
            Lane::Terminal(None, Some("b".into()), 0),
            Lane::Terminal(None, None, 0),
            Lane::Metadata(None, "c".into()),
            Lane::Target(None, "c".into()),
            Lane::SessionControl(None, Some("c".into())),
            Lane::Removal(None, "c".into()),
            Lane::Creation(None),
            Lane::Creation(remote.clone()),
            Lane::Host(Some("elsewhere".into())),
        ] {
            let mut pending = VecDeque::from([(admitted.clone(), ())]);
            assert_eq!(
                take_available(&mut pending, &busy),
                Some((admitted.clone(), ())),
                "{admitted:?} should not wait for unrelated cleanup"
            );
        }
        for held in [
            Lane::Terminal(None, Some("a".into()), 0),
            Lane::Terminal(remote.clone(), Some("b".into()), 0),
            Lane::Metadata(None, "a".into()),
            Lane::Metadata(remote.clone(), "b".into()),
            Lane::Target(remote.clone(), "b".into()),
            Lane::SessionControl(None, Some("a".into())),
            Lane::Removal(remote.clone(), "b".into()),
            Lane::Host(None),
            Lane::Host(remote.clone()),
            cleanup([(None, "z")]),
        ] {
            let mut pending = VecDeque::from([(held.clone(), ())]);
            assert_eq!(
                take_available(&mut pending, &busy),
                None,
                "{held:?} must wait for cleanup of its target"
            );
        }
    }

    #[test]
    fn waiting_progress_names_cleanup_targets() {
        let action = UiAction::CleanupTargets {
            targets: ["a", "b"]
                .into_iter()
                .map(|key| wt_tui::CleanupTarget {
                    key: key.into(),
                    path: format!("/{key}"),
                    branch: key.into(),
                    head: "h".into(),
                })
                .collect(),
        };
        assert_eq!(action_target(&action).as_deref(), Some("a, b"));
        assert_eq!(lane_host(&lane_for(&action).unwrap()), "local host");
    }

    /// Closing idle sessions names the rows it closes in, as slugs, up to
    /// three; more are counted.
    #[test]
    fn closing_idle_sessions_names_its_slugs() {
        let session = |key: String| wt_tui::IdleSession {
            selection: wt_tui::SessionSelection {
                key: Some(key),
                target: wt_tui::SessionTarget::Harness,
                harness: wt_core::HarnessId::Claude,
                session_id: None,
                live_slot: None,
                managed_name: None,
                mode: wt_tui::SessionMode::Resume,
                live: true,
                seen_live: None,
            },
            seen: wt_tui::Seen(wt_tui::IdleKind::Finished),
        };
        let close = |keys: Vec<String>| UiAction::CloseIdleSessions {
            sessions: keys.into_iter().map(session).collect(),
        };
        let remote = wt_core::remote_worktree_ledger_key("MaxBook", "far");
        assert_eq!(
            action_target(&close(vec!["one".into(), remote.clone()])).as_deref(),
            Some("one, far")
        );
        assert_eq!(
            action_target(&close(vec!["a".into(), "b".into(), "c".into(), remote])).as_deref(),
            Some("4 sessions")
        );
    }

    fn cleanup<const N: usize>(targets: [(Option<String>, &str); N]) -> Lane {
        Lane::FleetCleanup(
            targets
                .into_iter()
                .map(|(host, key)| (host, key.to_owned()))
                .collect(),
        )
    }
}
