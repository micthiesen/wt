//! Durable action metadata and bounded log tails drive the action pane.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use notify::{RecursiveMode, Watcher};
use wt_actions::{ActionRun, ActionRunStatus, ActionService};
use wt_board::{Board, LogView};
use wt_config::EffectTag;
use wt_core::Domain;
use wt_core::feed::{ActionOutcome, FeedEvent};
use wt_platform::process::ProcessStream;
use wt_runtime::{
    Confirmed, LeafHandle, Mutation, Pending, Persistence, RefreshPolicy, SourceHandle,
    SourceSnapshot, SourceSpec, SourceState, Stamp, Target, TaskScope, derived_channel,
    start_source,
};

use crate::issue_source::StatusBatch;
use wt_app_core::context::AppContext;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ActionHistory {
    runs: Vec<ActionRun>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ActionLogs {
    logs: BTreeMap<String, LogView>,
    /// Rows whose running creation install is queued for an install slot.
    /// Read with the logs because, like them, it changes while the run's
    /// record does not.
    install_waiting: BTreeSet<String>,
}

#[derive(Default)]
struct TailCursor {
    stdout: Option<u64>,
    stderr: Option<u64>,
    lines: VecDeque<String>,
    pending_stdout: String,
    pending_stderr: String,
}

#[derive(Default)]
struct TailCursors {
    by_run: BTreeMap<String, TailCursor>,
}

const TERMINAL_HISTORY_LIMIT: usize = 120;
const MAX_TAILS: usize = 32;
const TAIL_LINES: usize = 100;
const TAIL_SEED_BYTES: usize = 64 * 1024;
const TAIL_DELTA_BYTES: usize = 32 * 1024;

/// Action id of the dependency install that creation starts. The board marks
/// a row initializing while a run with this id is running.
pub use wt_ops::commands::new::CREATE_INSTALL_ACTION_ID;

/// Spacing of follow-up tracker reads while an expectation is unconfirmed.
const CONFIRM_POLL: Duration = Duration::from_secs(5);

/// How a restack that stopped on a conflict reads. Its worker has already
/// handed the conflict to the failing worktree's session, so the run ended
/// the way a conflict is meant to, not in a failure of the action.
use wt_core::feed::CONFLICT_LABEL;

fn restack_conflict(meta: &wt_actions::ActionMeta) -> bool {
    meta.action_id == wt_ops::restack_action::ACTION_ID
        && meta.exit_code == Some(wt_ops::restack_action::CONFLICT_EXIT)
}

/// How an ended run reads: the outcome its job reported ("kept", "handed
/// to its agent"), else its status.
fn ended_label(meta: &wt_actions::ActionMeta) -> String {
    if let Some(label) = meta
        .extra
        .get("label")
        .and_then(serde_json::Value::as_str)
        .filter(|label| !label.is_empty())
    {
        return wt_core::sanitize_terminal_text(label);
    }
    match meta.status {
        ActionRunStatus::Succeeded => "succeeded",
        ActionRunStatus::Skipped => "skipped",
        ActionRunStatus::Failed if restack_conflict(meta) => CONFLICT_LABEL,
        ActionRunStatus::Failed => "failed",
        ActionRunStatus::Killed => "killed",
        ActionRunStatus::Running => "running",
        ActionRunStatus::Ambiguous => "start uncertain",
    }
    .to_owned()
}

/// The oldest GitHub read an action that needs a pull request may rely on.
/// The host holds its GitHub writes to the same bound, so a palette built
/// from the board offers what a commit will accept.
pub const PR_EVIDENCE_AGE: Duration = Duration::from_secs(10 * 60);

/// What the palettes need that is read from the checkouts and the action
/// history file rather than from run records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CheckoutFacts {
    recent_args: BTreeMap<String, Vec<wt_board::ArgValue>>,
    slots_blocked: BTreeMap<String, String>,
}

/// Why a slot's checkout can't run anything, short enough for a palette
/// row. `None` for an available slot and for a target that is not a slot.
pub fn slot_unavailable(
    config: &wt_config::Config,
    target: wt_board::SessionTarget,
) -> Option<String> {
    let paths = &config.paths;
    let (path, missing) = match target {
        wt_board::SessionTarget::WtSource => match &paths.wt_source {
            None => return Some("paths.wt_source not set".into()),
            Some(path) => (path, "wt source checkout missing"),
        },
        wt_board::SessionTarget::Dotfiles => (&paths.dotfiles, "dotfiles checkout missing"),
        wt_board::SessionTarget::Main | wt_board::SessionTarget::Manager => {
            (&paths.main_clone, "main clone missing")
        }
        _ => return None,
    };
    (!path.is_dir()).then(|| missing.into())
}

/// The palette's reading of the facts a dispatch checks requirements
/// against. The host derives its commit check from the same function.
pub fn action_facts(row: &wt_actions::ActionRow) -> wt_board::ActionFacts {
    wt_board::ActionFacts {
        pr: match &row.pr {
            wt_actions::ActionPrObservation::Unknown => wt_board::PrFact::Unknown,
            wt_actions::ActionPrObservation::ConfirmedAbsent => wt_board::PrFact::Absent,
            wt_actions::ActionPrObservation::Present(pr) => wt_board::PrFact::Present {
                open: pr.state == "OPEN",
                draft: pr.is_draft,
            },
        },
        tracker_id: wt_actions::evaluate_requirements(&[wt_config::RequireTag::IssueTracker], row)
            .is_none(),
        active_run: None,
    }
}

/// The action slot a run holds.
fn action_slot(meta: &wt_actions::ActionMeta) -> &str {
    if meta.action_key.is_empty() {
        &meta.slug
    } else {
        &meta.action_key
    }
}

async fn checkout_facts(
    config: Arc<wt_config::Config>,
    arg_actions: &[String],
) -> anyhow::Result<CheckoutFacts> {
    let probed = config.clone();
    let slots_blocked = tokio::task::spawn_blocking(move || {
        [
            wt_board::SessionTarget::WtSource,
            wt_board::SessionTarget::Main,
            wt_board::SessionTarget::Manager,
            wt_board::SessionTarget::Dotfiles,
        ]
        .into_iter()
        .filter_map(|target| {
            Some((
                wt_board::slot_name(target).to_owned(),
                slot_unavailable(&probed, target)?,
            ))
        })
        .collect()
    })
    .await?;
    let history = config.paths.cache_root.join("action-history.json");
    let mut recent_args = BTreeMap::new();
    for id in arg_actions {
        let values = wt_actions::recent_values(&history, id)
            .await
            .into_iter()
            .map(|entry| wt_board::ArgValue {
                shown: wt_core::sanitize_terminal_text(&entry.value),
                label: entry.label.as_deref().map(wt_core::sanitize_terminal_text),
                value: entry.value,
            })
            .collect::<Vec<_>>();
        if !values.is_empty() {
            recent_args.insert(id.clone(), values);
        }
    }
    Ok(CheckoutFacts {
        recent_args,
        slots_blocked,
    })
}

/// Sources an action's declared effects refresh on completion. The issue
/// statuses leaf also settles issue-status expectations, so it must be the
/// confirmable leaf, not a display view.
pub struct RefreshTargets {
    pub git: LeafHandle<Vec<wt_vcs::WorktreeSnapshot>>,
    pub github: LeafHandle<wt_github::GithubData>,
    pub dev: Option<LeafHandle<Vec<wt_dev::DevStatusRow>>>,
    pub origin: Option<LeafHandle<wt_vcs::FetchOriginReport>>,
    pub issues: LeafHandle<StatusBatch>,
}

impl RefreshTargets {
    fn completed(&self, run: &ActionRun) {
        for effect in &run.meta.affects {
            match effect {
                // The action ran in one checkout: read that row (and the
                // listing) for the user who ran it. What it did to other
                // checkouts moved their refs or HEADs, which the watcher
                // routes. An action with no checkout reads them all.
                EffectTag::Git => {
                    let key = run
                        .meta
                        .worktree_ref
                        .as_ref()
                        .map_or_else(|| run.meta.slug.clone(), wt_core::worktree_ledger_key);
                    // A restack moves every branch of its stack, and a member's
                    // place on its base changes when its parent's branch moves
                    // though its own HEAD does not: read every row.
                    if key.is_empty() || run.meta.action_id == wt_ops::restack_action::ACTION_ID {
                        self.git.refresh();
                    } else {
                        self.git.request_keys(wt_runtime::Request::Refresh, [key]);
                    }
                    if let Some(origin) = &self.origin {
                        origin.refresh();
                    }
                }
                EffectTag::Github => {
                    self.github.refresh();
                }
                EffectTag::Dev => {
                    if let Some(dev) = &self.dev {
                        dev.refresh();
                    }
                }
                EffectTag::Issue => {
                    self.issues.refresh();
                }
            }
        }
        if run.meta.issue_status.is_some() {
            self.issues.refresh();
        }
    }
}

/// The leaves behind the board's action facts, for a host whose write
/// changed only them: refreshing the whole board would also read the Git
/// status of every checkout.
#[derive(Clone)]
pub struct ActionLeaves {
    runs: SourceHandle<ActionHistory>,
    logs: SourceHandle<ActionLogs>,
    checkouts: SourceHandle<CheckoutFacts>,
}

impl ActionLeaves {
    pub fn refresh(&self) {
        self.runs.refresh();
        self.logs.refresh();
        self.checkouts.refresh();
    }
}

pub fn overlay(
    scope: &TaskScope,
    context: &AppContext,
    board: SourceHandle<Board>,
    metadata: SourceHandle<crate::local_source::Metadata>,
    targets: RefreshTargets,
) -> (SourceHandle<Board>, ActionLeaves) {
    let service = wt_app_core::actions::service(context).map_err(|error| error.to_string());
    let run_service = service.clone();
    let reconciled = Arc::new(AtomicBool::new(false));
    let run_reconciled = reconciled.clone();
    let runs = start_source(
        scope,
        SourceSpec {
            name: "action-runs",
            domain: Domain::Actions,
            persistence: Persistence::Never("authoritative action store; read directly"),
            policy: RefreshPolicy {
                debounce: Duration::from_millis(50),
                minimum_interval: Duration::from_millis(250),
            },
        },
        move |cancel| {
            let service = run_service.clone();
            let reconciled = run_reconciled.clone();
            async move {
                let service = service.map_err(anyhow::Error::msg)?;
                if !reconciled.swap(true, Ordering::AcqRel)
                    && let Err(error) = service.reconcile_runs(&cancel).await
                {
                    reconciled.store(false, Ordering::Release);
                    return Err(error.into());
                }
                Ok::<_, anyhow::Error>(ActionHistory {
                    runs: service.list_runs_bounded(TERMINAL_HISTORY_LIMIT).await?,
                })
            }
        },
    );
    let cursors = Arc::new(tokio::sync::Mutex::new(TailCursors::default()));
    let log_runs = runs.clone();
    let log_service = service.clone();
    let log_cursors = cursors.clone();
    let lock_dir = context.config.paths.lock_dir.clone();
    let logs = start_source(
        scope,
        SourceSpec {
            name: "action-logs",
            domain: Domain::Actions,
            persistence: Persistence::Never("log files are the source"),
            policy: RefreshPolicy {
                debounce: Duration::from_millis(30),
                minimum_interval: Duration::from_millis(250),
            },
        },
        move |_| {
            let service = log_service.clone();
            let runs = log_runs.subscribe().borrow().clone();
            let cursors = log_cursors.clone();
            let lock_dir = lock_dir.clone();
            async move {
                let service = service.map_err(anyhow::Error::msg)?;
                let history = runs.data().map(Arc::as_ref);
                let mut logs = load_logs(&service, history, &cursors).await?;
                logs.install_waiting = install_waiting(&lock_dir, history).await;
                Ok::<_, anyhow::Error>(logs)
            }
        },
    );
    watch(
        scope,
        context.config.paths.log_dir.join("actions"),
        runs.view(),
        logs.view(),
    );
    let retrying = context
        .config
        .actions
        .iter()
        .filter(|action| action.retry_on_failure)
        .map(|action| action.id.clone())
        .collect();
    let config = context.config.clone();
    let definitions = [
        wt_board::ActionSurface::Row { key: String::new() },
        wt_board::ActionSurface::Manager { key: None },
        wt_board::ActionSurface::Slot {
            target: wt_board::SessionTarget::Main,
        },
    ]
    .iter()
    .flat_map(|surface| wt_app_core::action_builtins::definitions(&config, surface))
    .collect::<Vec<_>>();
    let arg_actions = definitions
        .iter()
        .filter(|definition| definition.arg_prompt.is_some())
        .map(|definition| definition.id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let facts_config = config.clone();
    let checkouts = start_source(
        scope,
        SourceSpec {
            name: "action-facts",
            domain: Domain::Actions,
            persistence: Persistence::Never("checkout and history files are the source"),
            policy: RefreshPolicy {
                debounce: Duration::from_millis(50),
                minimum_interval: Duration::from_secs(1),
            },
        },
        move |_| {
            let config = facts_config.clone();
            let arg_actions = arg_actions.clone();
            async move { checkout_facts(config, &arg_actions).await }
        },
    );
    let leaves = ActionLeaves {
        runs: runs.view(),
        logs: logs.view(),
        checkouts: checkouts.view(),
    };
    let board = project(
        scope,
        board,
        runs.view(),
        logs.view(),
        targets,
        retrying,
        Palettes {
            config,
            metadata,
            checkouts: checkouts.view(),
        },
    );
    (board, leaves)
}

/// What the board's palette facts are prepared from, beside the runs.
struct Palettes {
    config: Arc<wt_config::Config>,
    metadata: SourceHandle<crate::local_source::Metadata>,
    checkouts: SourceHandle<CheckoutFacts>,
}

/// Whether the watcher itself reports a run appearing in the runs directory.
/// Not where notify polls (macOS, `wt_app_core::watcher`): a polled
/// directory is walked one level each second, and walkdir opens every entry
/// that is a directory to do it, so a month of saved runs is thousands of
/// opens a second for nothing. There the directory's own mark is read
/// instead ([`runs_mark`]), as it is wherever the watch is refused.
const ROOT_BY_EVENTS: bool = !cfg!(target_os = "macos");

/// How long a run directory with no record is taken for a run about to
/// start. A start waits for its worktree's running worker between making
/// the directory and writing the record, which can be as long as an action
/// runs; a directory older than this is a start that died.
const UNRECORDED_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The directories the watcher covers: the directory of each run the pane
/// holds that can still change, of each run that has no record yet and, with
/// `ROOT_BY_EVENTS`, the runs directory. A recursive watch says the same at
/// a price that grows with history: polled, it stats every file of every
/// saved run each second. An ended run is not followed for the same reason:
/// nothing writes to it again, and its leaving shows on the runs directory.
fn watched_dirs(
    root: &Path,
    history: Option<&ActionHistory>,
    unrecorded: &BTreeSet<PathBuf>,
) -> BTreeSet<PathBuf> {
    ROOT_BY_EVENTS
        .then(|| root.to_path_buf())
        .into_iter()
        .chain(
            history
                .into_iter()
                .flat_map(|history| history.runs.iter())
                .filter(|run| can_change(run))
                .map(|run| run.run_dir.clone()),
        )
        .chain(unrecorded.iter().cloned())
        .collect()
}

/// What changes when a run appears in or leaves the runs directory: its
/// modification time and its link count, which on APFS counts its entries.
/// Both, because two runs created within one timestamp leave the time alone.
async fn runs_mark(root: &Path) -> Option<(SystemTime, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = tokio::fs::metadata(root).await.ok()?;
    Some((metadata.modified().ok()?, metadata.nlink()))
}

/// The run directories with no record yet, after the names of those that
/// have one. A start makes its directory, waits for its worktree's worker
/// and only then writes `meta.json`. The directory appearing is all the
/// runs directory ever says of that run, and a read at that moment skips
/// it, so the watcher follows the directory until the record lands.
/// `recorded` is the names already seen with a record, which are not
/// looked at again: a run that stays keeps its record.
fn unrecorded_runs(
    root: &Path,
    recorded: BTreeSet<std::ffi::OsString>,
    now: SystemTime,
) -> (BTreeSet<std::ffi::OsString>, BTreeSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return (recorded, BTreeSet::new());
    };
    let mut known = BTreeSet::new();
    let mut waiting = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let dir = entry.path();
        if recorded.contains(&name) || dir.join("meta.json").exists() {
            known.insert(name);
        } else if entry.metadata().is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata.modified().is_ok_and(|made| {
                    now.duration_since(made)
                        .map_or(true, |age| age < UNRECORDED_AGE)
                })
        }) {
            waiting.insert(dir);
        }
    }
    (known, waiting)
}

/// What a change at a path asks to be read again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Touched {
    /// A run's record or its end: the runs.
    Record,
    /// A run's output: the logs.
    Log,
    /// An entry of the runs directory itself, a run appearing or leaving:
    /// the runs, and which of them have no record yet.
    Entry,
}

fn touched(root: &Path, path: &Path) -> Option<Touched> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("meta.json" | "done.json") => Some(Touched::Record),
        Some("stream.log" | "stderr.log") => Some(Touched::Log),
        _ => (path.parent() == Some(root)).then_some(Touched::Entry),
    }
}

/// The watcher with the directories it follows. It moves to a blocking
/// thread to change them: registering a directory reads it.
struct RunWatches {
    watcher: wt_app_core::watcher::WtWatcher,
    dirs: BTreeSet<PathBuf>,
}

impl RunWatches {
    /// Follow `desired` and nothing else. True when a directory was added:
    /// what changed in it before this is not reported, so its reader reads
    /// again. A directory the backend refuses (inotify out of watches, or
    /// the run pruned) is not recorded, so the next change tries it again
    /// and the caller reads what it cannot follow.
    fn follow(mut self, desired: BTreeSet<PathBuf>) -> (Self, bool) {
        for gone in self.dirs.difference(&desired) {
            let _ = self.watcher.unwatch(gone);
        }
        let mut added = false;
        let mut dirs = BTreeSet::new();
        for dir in desired {
            if self.dirs.contains(&dir) {
                dirs.insert(dir);
            } else if self
                .watcher
                .watch(&dir, RecursiveMode::NonRecursive)
                .is_ok()
            {
                added = true;
                dirs.insert(dir);
            }
        }
        self.dirs = dirs;
        (self, added)
    }
}

fn watch(
    scope: &TaskScope,
    directory: PathBuf,
    runs: SourceHandle<ActionHistory>,
    logs: SourceHandle<ActionLogs>,
) {
    let cancel = scope.token();
    scope.spawn(async move {
        let run_callback = runs.clone();
        let log_callback = logs.clone();
        let entries = Arc::new(tokio::sync::Notify::new());
        let entry_callback = entries.clone();
        let root = directory.clone();
        let watches = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&directory)?;
            let watcher = wt_app_core::watcher::new(
                move |event: notify::Result<notify::Event>| match event {
                    Ok(event) if !matches!(event.kind, notify::EventKind::Access(_)) => {
                        for path in event.paths {
                            match touched(&directory, &path) {
                                Some(Touched::Record) => {
                                    run_callback.refresh();
                                }
                                Some(Touched::Log) => {
                                    log_callback.refresh();
                                }
                                Some(Touched::Entry) => entry_callback.notify_one(),
                                None => {}
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "action notifications failed");
                        log_callback.refresh();
                        entry_callback.notify_one();
                    }
                    _ => {}
                },
            )?;
            Ok::<_, anyhow::Error>(RunWatches {
                watcher,
                dirs: BTreeSet::new(),
            })
        })
        .await;
        let mut watches = match watches {
            Ok(Ok(watches)) => Some(watches),
            failed => {
                tracing::warn!(failed = ?failed.map(|inner| inner.map(|_| ())), "action history uses refresh backstop");
                None
            }
        };
        logs.refresh();
        let mut run_updates = runs.subscribe();
        // The first pass reads the runs directory as a change to it does.
        entries.notify_one();
        let period = Duration::from_secs(1);
        let mut active_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        active_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut active = has_active_runs(&run_updates.borrow());
        let mut root_tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        root_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut root_mark = runs_mark(&root).await;
        let mut recorded = BTreeSet::new();
        let mut unrecorded = BTreeSet::new();
        let mut desired = BTreeSet::new();
        let mut root_refused = false;
        loop {
            let root_followed = watches
                .as_ref()
                .is_some_and(|watches| watches.dirs.contains(&root));
            // A run nothing reports on is read each second while it can change.
            let unfollowed = watches
                .as_ref()
                .is_none_or(|watches| watches.dirs != desired);
            let entries_changed = tokio::select! {
                _ = cancel.cancelled() => break,
                _ = active_tick.tick(), if active || (unfollowed && !unrecorded.is_empty()) => {
                    logs.refresh();
                    if unfollowed {
                        runs.refresh();
                    }
                    continue;
                }
                _ = root_tick.tick(), if !root_followed => {
                    let mark = runs_mark(&root).await;
                    if mark == root_mark {
                        continue;
                    }
                    root_mark = mark;
                    true
                }
                _ = entries.notified() => true,
                changed = run_updates.changed() => {
                    if changed.is_err() { break; }
                    logs.refresh();
                    false
                }
            };
            if entries_changed {
                let (dir, known) = (root.clone(), std::mem::take(&mut recorded));
                match tokio::task::spawn_blocking(move || {
                    unrecorded_runs(&dir, known, SystemTime::now())
                })
                .await
                {
                    Ok((known, waiting)) => {
                        recorded = known;
                        unrecorded = waiting;
                    }
                    Err(error) => tracing::warn!(%error, "action runs directory was not read"),
                }
                // After the scan: a run it found with its record is then in
                // a read that started later, and one it found without is
                // followed. Read first, a record landing between the two
                // would be in neither.
                runs.refresh();
            }
            desired = {
                let snapshot = run_updates.borrow();
                active = has_active_runs(&snapshot);
                let history = snapshot.data().map(Arc::as_ref);
                if let Some(history) = history {
                    // By name: a record holds its directory's resolved path.
                    unrecorded.retain(|dir| {
                        !history
                            .runs
                            .iter()
                            .any(|run| run.run_dir.file_name() == dir.file_name())
                    });
                }
                watched_dirs(&root, history, &unrecorded)
            };
            if watches
                .as_ref()
                .is_some_and(|watches| watches.dirs != desired)
                && let Some(current) = watches.take()
            {
                let wanted = desired.clone();
                match tokio::task::spawn_blocking(move || current.follow(wanted)).await {
                    Ok((followed, added)) => {
                        if ROOT_BY_EVENTS
                            && !followed.dirs.contains(&root)
                            && !std::mem::replace(&mut root_refused, true)
                        {
                            tracing::warn!(
                                root = %root.display(),
                                "the action runs directory cannot be watched; it is read each second instead"
                            );
                        }
                        watches = Some(followed);
                        if added {
                            runs.refresh();
                            logs.refresh();
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "action history uses refresh backstop");
                    }
                }
            }
        }
        wt_app_core::watcher_cleanup::drop_watcher(watches).await;
    });
}

async fn load_logs(
    service: &ActionService,
    history: Option<&ActionHistory>,
    cursors: &tokio::sync::Mutex<TailCursors>,
) -> anyhow::Result<ActionLogs> {
    let Some(history) = history else {
        return Ok(ActionLogs::default());
    };
    let mut selected = BTreeSet::new();
    let mut latest_slots = BTreeSet::new();
    let mut tail_count = 0usize;
    for run in &history.runs {
        if matches!(
            run.meta.status,
            ActionRunStatus::Running | ActionRunStatus::Ambiguous
        ) {
            if tail_count < MAX_TAILS {
                selected.insert(run.meta.run_id.clone());
                tail_count += 1;
            }
            continue;
        }
        let key = if run.meta.action_key.is_empty() {
            &run.meta.slug
        } else {
            &run.meta.action_key
        };
        if latest_slots.insert(key.clone()) && tail_count < MAX_TAILS {
            selected.insert(run.meta.run_id.clone());
            tail_count += 1;
        }
    }
    let mut cursors = cursors.lock().await;
    cursors.by_run.retain(|run_id, _| selected.contains(run_id));
    let mut logs = BTreeMap::new();
    for run in &history.runs {
        if !selected.contains(&run.meta.run_id) {
            continue;
        }
        let cursor = cursors.by_run.entry(run.meta.run_id.clone()).or_default();
        for (stream, label, offset, pending) in [
            (
                ProcessStream::Stdout,
                "out",
                &mut cursor.stdout,
                &mut cursor.pending_stdout,
            ),
            (
                ProcessStream::Stderr,
                "err",
                &mut cursor.stderr,
                &mut cursor.pending_stderr,
            ),
        ] {
            let limit = if offset.is_none() {
                TAIL_SEED_BYTES
            } else {
                TAIL_DELTA_BYTES
            };
            let Ok((next, bytes)) = service
                .read_log_chunk(&run.meta.run_id, stream, *offset, limit)
                .await
            else {
                continue;
            };
            *offset = Some(next);
            append_log_lines(&mut cursor.lines, pending, label, &bytes);
        }
        if !matches!(
            run.meta.status,
            ActionRunStatus::Running | ActionRunStatus::Ambiguous
        ) {
            flush_pending(&mut cursor.lines, &mut cursor.pending_stdout, "out");
            flush_pending(&mut cursor.lines, &mut cursor.pending_stderr, "err");
        }
        logs.insert(
            run.meta.run_id.clone(),
            LogView {
                id: run.meta.run_id.clone(),
                title: wt_core::sanitize_terminal_text(&run.meta.action_name),
                lines: cursor.lines.iter().cloned().collect(),
            },
        );
    }
    Ok(ActionLogs {
        logs,
        install_waiting: BTreeSet::new(),
    })
}

/// The row a run belongs to, as the board keys it.
fn row_key(meta: &wt_actions::ActionMeta) -> String {
    meta.worktree_ref
        .as_ref()
        .map(wt_core::worktree_ledger_key)
        .unwrap_or_else(|| meta.slug.clone())
}

/// The rows whose running creation install has not been given an install
/// slot yet. Only local installs are asked about: the slots are this
/// machine's.
async fn install_waiting(lock_dir: &Path, history: Option<&ActionHistory>) -> BTreeSet<String> {
    let mut waiting = BTreeSet::new();
    for run in history.into_iter().flat_map(|history| &history.runs) {
        if run.meta.action_id == CREATE_INSTALL_ACTION_ID
            && run.meta.status == ActionRunStatus::Running
            && wt_lifecycle::slots::DEPENDENCY_INSTALLS
                .is_waiting(lock_dir, &run.meta.slug)
                .await
        {
            waiting.insert(row_key(&run.meta));
        }
    }
    waiting
}

fn append_log_lines(lines: &mut VecDeque<String>, pending: &mut String, label: &str, bytes: &[u8]) {
    pending.push_str(&String::from_utf8_lossy(bytes));
    let mut complete = Vec::new();
    let mut start = 0;
    for (index, character) in pending.char_indices() {
        if character == '\n' {
            complete.push(pending[start..index].trim_end_matches('\r').to_owned());
            start = index + character.len_utf8();
        }
    }
    if start > 0 {
        pending.drain(..start);
    }
    for line in complete {
        push_tail_line(lines, label, line);
    }
    if pending.len() > 16 * 1024 {
        let mut start = pending.len() - 16 * 1024;
        while !pending.is_char_boundary(start) {
            start += 1;
        }
        pending.drain(..start);
    }
}

fn flush_pending(lines: &mut VecDeque<String>, pending: &mut String, label: &str) {
    if !pending.is_empty() {
        push_tail_line(lines, label, std::mem::take(pending));
    }
}

fn push_tail_line(lines: &mut VecDeque<String>, label: &str, line: String) {
    lines.push_back(wt_core::sanitize_terminal_text(&format!(
        "[{label}] {line}"
    )));
    while lines.len() > TAIL_LINES {
        lines.pop_front();
    }
}

/// A run whose record or output may still be written: every write to a
/// run's directory happens before its record says it ended.
fn can_change(run: &ActionRun) -> bool {
    matches!(
        run.meta.status,
        ActionRunStatus::Running | ActionRunStatus::Ambiguous
    )
}

fn has_active_runs(history: &SourceSnapshot<ActionHistory>) -> bool {
    history
        .data()
        .is_some_and(|history| history.runs.iter().any(can_change))
}

fn project(
    scope: &TaskScope,
    board: SourceHandle<Board>,
    runs: SourceHandle<ActionHistory>,
    logs: SourceHandle<ActionLogs>,
    targets: RefreshTargets,
    retrying: BTreeSet<String>,
    palettes: Palettes,
) -> SourceHandle<Board> {
    let (output, mut publisher) = derived_channel(scope, "action-board");
    let cancel = scope.token();
    scope.spawn(async move {
        let mut boards = board.subscribe();
        let mut updates = runs.subscribe();
        let mut log_updates = logs.subscribe();
        let mut statuses = targets.issues.subscribe();
        let mut metadata = palettes.metadata.subscribe();
        let mut checkouts = palettes.checkouts.subscribe();
        let mut github = targets.github.subscribe();
        let mut worktrees = targets.git.subscribe();
        boards.mark_changed(); updates.mark_changed(); log_updates.mark_changed(); statuses.mark_changed();
        palettes.checkouts.refresh();
        let mut tracker = Tracker::new(epoch_ms());
        tracker.retrying = retrying;
        let mut failures = wt_app_core::feeds::FailureClock::default();
        let mut last_runs = None;
        let mut last_error = None;
        // The tracker's read model can lag the action's write past the read
        // its completion triggered. While an accepted expectation waits, keep
        // a tracker read queued (the issue lane enforces its own floor) so it
        // is confirmed rather than expiring.
        let mut confirm = tokio::time::interval(CONFIRM_POLL);
        confirm.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let next_expiry = tracker.next_expiry();
            let awaiting = tracker.awaiting_confirmation();
            // A GitHub read ages out of what a PR-dependent action may rely
            // on; the facts are prepared again at that moment.
            let evidence_expiry = targets
                .github
                .confirmed()
                .and_then(|github| github.age())
                .and_then(|age| PR_EVIDENCE_AGE.checked_sub(age))
                .map(|left| tokio::time::Instant::now() + left + Duration::from_millis(1));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    let demand = publisher.take_demand();
                    board.forward(&demand); runs.forward(&demand); logs.forward(&demand); palettes.checkouts.forward(&demand); continue;
                }
                changed = boards.changed() => {
                    if changed.is_err() { break; }
                    boards.borrow_and_update();
                }
                changed = updates.changed() => {
                    if changed.is_err() { break; }
                    let snapshot = updates.borrow_and_update().clone();
                    let error = match snapshot.state() {SourceState::Failed(error) => Some(error.clone()), _ => None};
                    let data = snapshot.data().cloned();
                    if data == last_runs && error == last_error { continue; }
                    last_runs = data; last_error = error;
                    if let Some(history) = snapshot.data() {
                        if let Some(state) = metadata.borrow().data() {
                            tracker.ids = wt_store::last_worktree_ids(state.as_ref());
                        }
                        for run in tracker.observe(&history.runs, tokio::time::Instant::now()) {
                            targets.completed(run);
                            tracing::info!(slug = run.meta.slug, action = run.meta.action_name, status = ?run.meta.status, "action completed");
                        }
                    }
                    // A start records its argument and a run can deploy.
                    palettes.checkouts.refresh();
                }
                changed = metadata.changed() => {
                    if changed.is_err() { break; }
                    metadata.borrow_and_update();
                }
                changed = checkouts.changed() => {
                    if changed.is_err() { break; }
                    checkouts.borrow_and_update();
                }
                changed = github.changed() => {
                    if changed.is_err() { break; }
                    github.borrow_and_update();
                }
                changed = worktrees.changed() => {
                    if changed.is_err() { break; }
                    worktrees.borrow_and_update();
                    palettes.checkouts.refresh();
                    continue;
                }
                _ = async { match evidence_expiry {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }} => {}
                changed = log_updates.changed() => {
                    if changed.is_err() { break; }
                    log_updates.borrow_and_update();
                }
                changed = statuses.changed() => {
                    if changed.is_err() { break; }
                    statuses.borrow_and_update();
                }
                _ = async { match next_expiry {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }} => {}
                _ = confirm.tick(), if awaiting => {
                    targets.issues.refresh();
                }
            }
            let now = tokio::time::Instant::now();
            tracker.renew_running(now);
            tracker.settle(targets.issues.confirmed().as_ref(), now);
            let github = targets
                .github
                .confirmed()
                .filter(|github| github.fresh_within(PR_EVIDENCE_AGE));
            let stored = metadata.borrow().clone();
            let next = compose(
                boards.borrow().clone(),
                updates.borrow().clone(),
                log_updates.borrow().clone(),
                &tracker,
                &mut failures,
                Some(PaletteInputs {
                    config: &palettes.config,
                    state: stored.data().map(|metadata| metadata.as_ref()),
                    github: github.as_ref(),
                    checkouts: checkouts.borrow().clone(),
                }),
            );
            publisher.publish_if_changed(next);
        }
    });
    output
}

/// An action that sets an issue's status, shown on its row until the issue
/// tracker reports it. Display-only: nothing decides on this projection.
#[derive(Clone, Debug, PartialEq, Eq)]
struct IssueExpectation {
    run_id: String,
    row_key: String,
    issue_id: String,
    status: String,
}

impl Mutation<StatusBatch> for IssueExpectation {
    /// The newest run for an issue replaces older ones.
    fn key(&self) -> String {
        self.issue_id.clone()
    }

    fn target(&self) -> Target {
        Target::row(None, self.row_key.clone())
    }

    fn label(&self) -> String {
        wt_core::sanitize_terminal_text(&format!("moving {} to {}", self.issue_id, self.status))
    }

    fn domains(&self) -> &'static [Domain] {
        &[Domain::Issues]
    }

    fn apply(&self, view: &mut StatusBatch) {
        view.statuses
            .insert(self.issue_id.clone(), self.status.clone());
    }

    fn observed(&self, confirmed: &StatusBatch) -> bool {
        confirmed.statuses.get(&self.issue_id) == Some(&self.status)
    }
}

/// Completed-action attention and issue-status expectations.
///
/// A running run's expectation is in flight. The engine bounds in-flight
/// entries (60s), but an action may legitimately run longer, so every pass
/// re-begins the expectations of runs that are still running; one stays
/// visible exactly while its run is live. A successful completion accepts it
/// at the moment the completion was observed: only a tracker read that
/// started afterwards and shows the status settles it, otherwise the
/// accepted deadline drops it. A failed, killed or uncertain run drops it at
/// once. A settled run never comes back.
struct Tracker {
    boot_ms: u64,
    handled: BTreeSet<String>,
    seen: BTreeSet<String>,
    pending: Pending<StatusBatch, IssueExpectation>,
    /// Operation id of each run with a pending expectation.
    ops: BTreeMap<String, u64>,
    next_op: u64,
    /// Runs whose expectation was accepted (completion observed).
    accepted: BTreeSet<String>,
    /// Expectations of runs that were running at the last observation.
    running: BTreeMap<String, IssueExpectation>,
    settled: BTreeSet<String>,
    attention: VecDeque<wt_board::AttentionLine>,
    /// Each worktree's ID (or the one it held last), from the last
    /// state read, so a run's line names its worktree after it is gone.
    ids: BTreeMap<String, wt_core::WorktreeId>,
    /// Ids of actions with `retry_on_failure`. An automation's failed run
    /// of one is reported by the automation engine, once, when it gives up.
    retrying: BTreeSet<String>,
}

impl Tracker {
    fn new(boot_ms: u64) -> Self {
        Self {
            boot_ms,
            handled: BTreeSet::new(),
            seen: BTreeSet::new(),
            pending: Pending::default(),
            ops: BTreeMap::new(),
            next_op: 0,
            accepted: BTreeSet::new(),
            running: BTreeMap::new(),
            settled: BTreeSet::new(),
            attention: VecDeque::new(),
            ids: BTreeMap::new(),
            retrying: BTreeSet::new(),
        }
    }

    fn observe<'a>(
        &mut self,
        runs: &'a [ActionRun],
        now: tokio::time::Instant,
    ) -> Vec<&'a ActionRun> {
        let mut completed = Vec::new();
        self.running.clear();
        // Input is newest first. A failed newer command must suppress an older
        // successful command's pending projection for the same issue.
        let mut latest_issue = BTreeSet::new();
        for run in runs {
            let meta = &run.meta;
            let terminal = !matches!(
                meta.status,
                ActionRunStatus::Running | ActionRunStatus::Ambiguous
            );
            let current = self.seen.contains(&meta.run_id) || meta.started_at >= self.boot_ms;
            if terminal && self.handled.insert(meta.run_id.clone()) && current {
                let retried = meta.kind == wt_actions::ActionRunKind::Shell
                    && meta.status == ActionRunStatus::Failed
                    && meta.exit_code.is_some_and(|code| code != 0)
                    && !meta.auto_fire_keys.is_empty()
                    && self.retrying.contains(&meta.action_id);
                let label = match meta.status {
                    ActionRunStatus::Running | ActionRunStatus::Ambiguous => "uncertain".to_owned(),
                    _ => ended_label(meta),
                };
                let outcome = match meta.status {
                    ActionRunStatus::Succeeded => ActionOutcome::Succeeded,
                    ActionRunStatus::Skipped => ActionOutcome::Skipped,
                    ActionRunStatus::Failed if restack_conflict(meta) => ActionOutcome::Conflict,
                    ActionRunStatus::Failed => ActionOutcome::Failed,
                    ActionRunStatus::Killed
                    | ActionRunStatus::Running
                    | ActionRunStatus::Ambiguous => ActionOutcome::Uncertain,
                };
                let detail = meta
                    .extra
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .filter(|detail| !detail.is_empty())
                    .map(str::to_owned);
                let event = FeedEvent::Action {
                    outcome,
                    label,
                    worktree: meta.slug.clone(),
                    name: meta.action_name.clone(),
                    detail,
                };
                if retried {
                    let text = wt_core::sanitize_terminal_text(&event.text());
                    tracing::info!(slug = %meta.slug, %text, "failed automation run left to its retry");
                } else if let Some(line) =
                    wt_app_core::feeds::record(&meta.slug, self.ids.get(&meta.slug).copied(), event)
                {
                    self.attention.push_back(line);
                }
                while self.attention.len() > 10 {
                    self.attention.pop_front();
                }
                completed.push(run);
            }
            self.seen.insert(meta.run_id.clone());
            let Some(expectation) = &meta.issue_status else {
                continue;
            };
            if !latest_issue.insert(expectation.issue_id.clone()) {
                continue;
            }
            if self.settled.contains(&meta.run_id) {
                continue;
            }
            let valid = meta.status == ActionRunStatus::Running
                || (meta.status == ActionRunStatus::Succeeded && current);
            if !valid {
                self.drop_issue(&expectation.issue_id);
                self.settled.insert(meta.run_id.clone());
                continue;
            }
            let mutation = IssueExpectation {
                run_id: meta.run_id.clone(),
                row_key: meta
                    .worktree_ref
                    .as_ref()
                    .map(wt_core::worktree_ledger_key)
                    .unwrap_or_else(|| meta.slug.clone()),
                issue_id: expectation.issue_id.clone(),
                status: expectation.status.clone(),
            };
            let op = match self.ops.get(&meta.run_id) {
                Some(op) => *op,
                None => {
                    self.next_op = self.next_op.wrapping_add(1);
                    self.ops.insert(meta.run_id.clone(), self.next_op);
                    self.next_op
                }
            };
            if !self.pending.contains(op) {
                self.pending.begin(op, mutation.clone(), now);
            }
            if terminal {
                if self.accepted.insert(meta.run_id.clone()) {
                    self.pending.accept(op, Stamp::at(now), now);
                }
            } else {
                self.running.insert(meta.run_id.clone(), mutation);
            }
        }
        self.sweep();
        completed
    }

    /// Keep expectations of still-running runs in flight past the engine's
    /// in-flight bound.
    fn renew_running(&mut self, now: tokio::time::Instant) {
        for (run_id, mutation) in &self.running {
            if let Some(op) = self.ops.get(run_id)
                && self.pending.contains(*op)
                && !self.accepted.contains(run_id)
            {
                self.pending.begin(*op, mutation.clone(), now);
            }
        }
    }

    fn drop_issue(&mut self, issue_id: &str) {
        let ops = self
            .ops
            .values()
            .copied()
            .filter(|op| {
                self.pending
                    .mutation(*op)
                    .is_some_and(|mutation| mutation.issue_id == issue_id)
            })
            .collect::<Vec<_>>();
        for op in ops {
            self.pending.remove(op);
        }
    }

    /// Settle against the confirmed tracker read. Without one (empty or
    /// restored) only deadlines apply.
    fn settle(&mut self, statuses: Option<&Confirmed<StatusBatch>>, now: tokio::time::Instant) {
        let empty = StatusBatch::default();
        let confirmed = statuses.map_or(&empty, |statuses| &**statuses);
        let observed = statuses.map(Confirmed::observed);
        for expired in self.pending.settle(confirmed, |_, _| observed, now) {
            tracing::info!(
                issue = expired.mutation.issue_id,
                status = expired.mutation.status,
                "issue tracker did not reflect the action's status before the deadline"
            );
        }
        self.sweep();
    }

    /// Forget runs whose expectation is gone; they never reappear.
    fn sweep(&mut self) {
        let pending = &self.pending;
        let settled = &mut self.settled;
        let accepted = &mut self.accepted;
        self.ops.retain(|run_id, op| {
            let live = pending.contains(*op);
            if !live {
                settled.insert(run_id.clone());
                accepted.remove(run_id);
            }
            live
        });
        let ops = &self.ops;
        self.running.retain(|run_id, _| ops.contains_key(run_id));
    }

    /// An accepted expectation is waiting for a tracker read to show it.
    fn awaiting_confirmation(&self) -> bool {
        self.pending
            .views()
            .iter()
            .any(|view| view.phase == wt_runtime::PendingPhase::Accepted)
    }

    fn next_expiry(&self) -> Option<tokio::time::Instant> {
        self.pending.next_deadline()
    }

    /// Issue statuses the pending expectations show.
    fn projected_statuses(&self) -> BTreeMap<String, String> {
        if self.pending.is_empty() {
            return BTreeMap::new();
        }
        self.pending.project(&StatusBatch::default()).statuses
    }
}

fn compose(
    board: SourceSnapshot<Board>,
    runs: SourceSnapshot<ActionHistory>,
    logs: SourceSnapshot<ActionLogs>,
    tracker: &Tracker,
    failures: &mut wt_app_core::feeds::FailureClock,
    palettes: Option<PaletteInputs<'_>>,
) -> SourceSnapshot<Board> {
    let Some(data) = board.data() else {
        // This compose reports nothing, so every tracked failure has cleared.
        failures.sweep();
        return board;
    };
    let mut data = data.as_ref().clone();
    if let SourceState::Failed(error) = runs.state() {
        failures.attention(
            &mut data,
            "Action history",
            &wt_core::sanitize_terminal_text(error),
        );
    }
    failures.sweep();
    data.slot_logs.clear();
    let projected = tracker.projected_statuses();
    for row in &mut data.rows {
        row.logs.clear();
        if let Some(status) = row.issue_id.as_ref().and_then(|id| projected.get(id)) {
            row.issue_status = Some(status.clone());
        }
        let history = runs.data().map(Arc::as_ref);
        let mut row_runs = history
            .into_iter()
            .flat_map(|history| history.runs.iter())
            .filter(|run| row_key(&run.meta) == row.key);
        let latest = row_runs.next();
        // Any run, not only the latest: an action started during the install
        // must not make the row look ready.
        row.installing = latest.into_iter().chain(row_runs).any(|run| {
            run.meta.action_id == CREATE_INSTALL_ACTION_ID
                && run.meta.status == ActionRunStatus::Running
        });
        row.install_queued = row.installing
            && logs
                .data()
                .is_some_and(|logs| logs.install_waiting.contains(&row.key));
        // The latest restack this row ran as a stack's root, whatever ran
        // after it: its handoffs say which agents still owe an answer.
        row.restack_handoffs = history
            .into_iter()
            .flat_map(|history| history.runs.iter())
            .filter(|run| {
                row_key(&run.meta) == row.key
                    && run.meta.action_id == wt_ops::restack_action::ACTION_ID
                    && run.meta.status != ActionRunStatus::Running
            })
            .find_map(|run| run.meta.extra.get("outcomeData"))
            .and_then(|data| serde_json::from_value(data.clone()).ok())
            .unwrap_or_default();
        if let Some(run) = latest {
            let label = ended_label(&run.meta);
            row.details.push(format!(
                "Action: {} ({label})",
                wt_core::sanitize_terminal_text(&run.meta.action_name)
            ));
            if matches!(
                run.meta.status,
                ActionRunStatus::Running | ActionRunStatus::Ambiguous
            ) {
                row.badge.push_str(&format!(" · action {label}"));
            }
            if matches!(
                run.meta.status,
                ActionRunStatus::Failed | ActionRunStatus::Ambiguous
            ) {
                row.needs_attention = true;
                if let Some(error) = run
                    .meta
                    .extra
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                {
                    row.details.push(wt_core::sanitize_terminal_text(error));
                }
            }
            if let Some(log) = logs
                .data()
                .and_then(|history| history.logs.get(&run.meta.run_id))
            {
                row.logs.push(log.clone());
            }
        }
    }
    if let Some(history) = runs.data() {
        let row_keys = data
            .rows
            .iter()
            .map(|row| row.key.as_str())
            .collect::<BTreeSet<_>>();
        for run in &history.runs {
            if !row_keys.contains(run.meta.action_key.as_str())
                && !row_keys.contains(run.meta.slug.as_str())
                && let Some(log) = logs
                    .data()
                    .and_then(|history| history.logs.get(&run.meta.run_id))
            {
                data.slot_logs
                    .entry(run.meta.slug.clone())
                    .or_default()
                    .push(log.clone());
            }
        }
    }
    data.attention
        .retain(|line| !matches!(line.event, FeedEvent::Action { .. }));
    for event in &tracker.attention {
        if !data.activity.iter().any(|line| {
            line.at_ms == event.at_ms && line.source == event.source && line.text == event.text
        }) {
            data.activity.push(wt_board::ActivityLine {
                id: None,
                at_ms: event.at_ms,
                level: "INFO".into(),
                channel: "attention".into(),
                source: event.source.clone(),
                text: event.text.clone(),
                event: Some(event.event.clone()),
                folded: 0,
            });
        }
    }
    data.attention.extend(tracker.attention.iter().cloned());
    wt_app_core::feeds::bound_feeds(&mut data);
    data.pending_views.extend(tracker.pending.views());
    let checkouts = palettes.map(|palettes| {
        palette_facts(&mut data, runs.data().map(Arc::as_ref), &palettes);
        palettes.checkouts
    });
    let board = board
        .with_data(Some(Arc::new(data)))
        .with_input(&runs)
        .with_input(&logs);
    match checkouts {
        Some(checkouts) => board.with_input(&checkouts),
        None => board,
    }
}

/// What the palette facts are prepared from on one pass.
struct PaletteInputs<'a> {
    config: &'a wt_config::Config,
    /// The stored worktree state, for each row's issue id.
    state: Option<&'a serde_json::Value>,
    /// A live GitHub read no older than [`PR_EVIDENCE_AGE`].
    github: Option<&'a Confirmed<wt_github::GithubData>>,
    checkouts: SourceSnapshot<CheckoutFacts>,
}

/// Publish what the palettes are built from: each local row's facts as a
/// dispatch would resolve them now, and the host's active runs, recent
/// argument values and unavailable slots.
fn palette_facts(data: &mut Board, history: Option<&ActionHistory>, inputs: &PaletteInputs<'_>) {
    let mut runs = BTreeMap::new();
    for run in history.into_iter().flat_map(|history| &history.runs) {
        if matches!(
            run.meta.status,
            ActionRunStatus::Running | ActionRunStatus::Ambiguous
        ) {
            // Newest first: the first run of a slot is the one to stop.
            runs.entry(action_slot(&run.meta).to_owned())
                .or_insert_with(|| wt_board::ActiveRunView {
                    action_key: action_slot(&run.meta).to_owned(),
                    run_id: run.meta.run_id.clone(),
                    action_name: wt_core::sanitize_terminal_text(&run.meta.action_name),
                });
        }
    }
    let facts = inputs.checkouts.data();
    let slugs = inputs.state.and_then(|state| state.get("slugs"));
    for row in &mut data.rows {
        // Another host's rows carry the facts that host prepared.
        if wt_core::is_remote_worktree_ledger_key(&row.key) {
            continue;
        }
        let (pr, observation) =
            wt_ops::action_dispatch::pr_observation(inputs.github, Some(row.branch.as_str()));
        let action_row = wt_ops::action_dispatch::action_row(
            inputs.config,
            &row.slug,
            slugs.and_then(|slugs| slugs.get(&row.slug)),
            row.issue_id.clone(),
            observation,
            pr.map(|pr| pr.number.to_string()),
        );
        row.action_facts = wt_board::ActionFacts {
            // A local row's key is its slug, which is also its action slot.
            active_run: runs.get(&row.key).cloned(),
            ..action_facts(&action_row)
        };
    }
    data.actions = wt_board::ActionState {
        recent_args: facts
            .map(|facts| facts.recent_args.clone())
            .unwrap_or_default(),
        runs,
        slots_blocked: facts
            .map(|facts| facts.slots_blocked.clone())
            .unwrap_or_default(),
    };
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_log_tail_keeps_partial_line_and_bounds_unterminated_output() {
        let mut lines = VecDeque::new();
        let mut pending = String::new();
        append_log_lines(&mut lines, &mut pending, "out", b"first\npartial");
        assert_eq!(lines.back().map(String::as_str), Some("[out] first"));
        assert_eq!(pending, "partial");
        append_log_lines(&mut lines, &mut pending, "out", b" line\n");
        assert_eq!(lines.back().map(String::as_str), Some("[out] partial line"));
        append_log_lines(&mut lines, &mut pending, "err", &vec![b'x'; 20 * 1024]);
        assert_eq!(pending.len(), 16 * 1024);
    }

    fn run(id: &str, status: &str, started: u64) -> ActionRun {
        serde_json::from_value(serde_json::json!({
            "meta": {"version":1,"slug":"row","runId":id,"kind":"shell","actionId":"move","actionName":"Move issue","prompt":"","affects":["issue"],"startedAt":started,"status":status,"issueStatus":{"issueId":"ENG-1","status":"Review"}},
            "runDir":"/tmp/unused","command":[],"cwd":"/tmp/unused"
        })).unwrap()
    }

    /// An isolated configuration with the code-owned actions only.
    fn config() -> (tempfile::TempDir, wt_config::Config) {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("user.toml");
        std::fs::write(
            &config_path,
            format!(
                "[paths]\nmain_clone = {:?}\nworktree_root = {:?}\nstate_db = {:?}\ncache_db = {:?}\n[branch]\nprefix = \"fixture\"\n",
                root.path().join("main").to_string_lossy(),
                root.path().join("worktrees").to_string_lossy(),
                root.path().join("state.sqlite").to_string_lossy(),
                root.path().join("cache.sqlite").to_string_lossy(),
            ),
        )
        .unwrap();
        let options = wt_config::LoadOptions::new(
            root.path(),
            root.path(),
            [(
                "WT_CONFIG".into(),
                config_path.to_string_lossy().into_owned(),
            )]
            .into_iter()
            .collect(),
        );
        let config = wt_config::Config::load(&options).unwrap();
        (root, config)
    }

    #[test]
    fn the_display_policy_carries_the_catalog_the_palettes_list() {
        let (_root, mut config) = config();
        config.actions = vec![wt_config::ActionDef {
            id: "deploy".into(),
            name: "Deploy".into(),
            kind: wt_config::ActionKind::Shell,
            shell: Some("deploy {{arg}}".into()),
            group: Some("stage".into()),
            key: Some("p".into()),
            requires: vec![
                wt_config::RequireTag::Pr,
                wt_config::RequireTag::IssueTracker,
            ],
            arg_prompt: Some(wt_config::ActionArgPrompt {
                label: "Stage".into(),
            }),
            ..Default::default()
        }];
        config.ui.action_groups_last = vec!["stage".into()];
        let catalog = crate::inventory::display_policy(&config).actions;
        let row = wt_board::ActionSurface::Row { key: String::new() };
        assert_eq!(
            catalog.entry(&row, "deploy"),
            Some(&wt_board::ActionEntry {
                id: "deploy".into(),
                name: "Deploy".into(),
                group: Some("stage".into()),
                key: Some("p".into()),
                shell: true,
                target: wt_board::ActionDelivery::Headless,
                requires: vec![
                    wt_board::ActionRequirement::Pr,
                    wt_board::ActionRequirement::IssueTracker
                ],
                arg_prompt: Some("Stage".into()),
                direct: false,
                fleet: false,
            })
        );
        assert_eq!(
            catalog
                .entry(&row, "agent-continue")
                .map(|entry| entry.target),
            Some(wt_board::ActionDelivery::Session)
        );
        // Every surface ends with its freeform prompt, as the host lists them.
        for entries in [&catalog.row, &catalog.manager, &catalog.slot] {
            assert_eq!(
                entries.last().map(|entry| entry.id.as_str()),
                Some(wt_board::CUSTOM_ACTION_ID)
            );
        }
        let manager = wt_board::ActionSurface::Manager { key: None };
        assert!(catalog.entry(&manager, "manager-digest").unwrap().fleet);
        assert!(!catalog.entry(&manager, "manager-ask-row").unwrap().fleet);
        assert!(catalog.entry(&manager, "manager-compact").unwrap().direct);
        // A shell action for a row is not a manager command.
        assert!(catalog.entry(&manager, "deploy").is_none());
        assert_eq!(catalog.groups_last, ["stage"]);
        assert!(!catalog.dev_server);
    }

    fn running(id: &str, slug: &str, started: u64) -> ActionRun {
        serde_json::from_value(serde_json::json!({
            "meta": {"version":1,"slug":slug,"runId":id,"kind":"shell","actionId":"lint","actionName":"Lint\u{1b}[31m","prompt":"","affects":[],"startedAt":started,"status":"running"},
            "runDir":"/tmp/unused","command":[],"cwd":"/tmp/unused"
        })).unwrap()
    }

    /// The facts a palette is built from are the ones a dispatch would
    /// resolve: the confirmed GitHub read, the stored issue id, the probed
    /// checkout and the active run of each row's own action slot.
    #[test]
    fn palette_facts_are_what_a_dispatch_would_resolve_for_each_row() {
        let row = |key: &str, branch: &str| wt_board::BoardRow {
            key: key.into(),
            slug: key.into(),
            branch: branch.into(),
            issue_id: wt_app_core::issue_identity::resolve(key, None),
            ..Default::default()
        };
        let remote_key = wt_core::remote_worktree_ledger_key("studio", "far");
        let prepared_elsewhere = wt_board::ActionFacts {
            tracker_id: true,
            ..Default::default()
        };
        let board = Board {
            rows: vec![
                row("eng-12-one", "feature/one"),
                row("eng-13-two", "feature/two"),
                wt_board::BoardRow {
                    action_facts: prepared_elsewhere.clone(),
                    ..row(&remote_key, "feature/far")
                },
            ],
            ..Board::default()
        };
        let mut github = wt_github::GithubData::default();
        github.covered_branches.insert("feature/one".into());
        let mut pr = crate::github_actions::tests::pr("feature/one");
        pr.is_draft = true;
        github.prs.insert("feature/one".into(), pr);
        let github = Confirmed::for_test(github);
        // An explicit clear is a stored empty id: the slug's id no longer counts.
        let state = serde_json::json!({"slugs": {"eng-13-two": {"issueId": ""}}});
        let (_root, config) = config();
        let checkouts = CheckoutFacts {
            recent_args: BTreeMap::from([(
                "deploy".to_owned(),
                vec![wt_board::ArgValue {
                    value: "staging".into(),
                    shown: "staging".into(),
                    label: None,
                }],
            )]),
            slots_blocked: BTreeMap::from([(
                "wt".to_owned(),
                "paths.wt_source not set".to_owned(),
            )]),
        };
        let compose_with = |palettes| {
            compose(
                SourceSnapshot::test_live(Some(board.clone()), SourceState::Ready, Domain::Git),
                SourceSnapshot::test_live(
                    Some(ActionHistory {
                        // Newest first, as the service lists them.
                        runs: vec![
                            running("run-3", "main", 30),
                            running("run-2", "eng-12-one", 20),
                            running("run-1", "eng-12-one", 10),
                        ],
                    }),
                    SourceState::Ready,
                    Domain::Actions,
                ),
                SourceSnapshot::default(),
                &Tracker::new(0),
                &mut wt_app_core::feeds::FailureClock::default(),
                palettes,
            )
        };
        let output = compose_with(Some(PaletteInputs {
            config: &config,
            state: Some(&state),
            github: Some(&github),
            checkouts: SourceSnapshot::test_live(
                Some(checkouts),
                SourceState::Ready,
                Domain::Actions,
            ),
        }));
        let data = output.data().unwrap();
        let active = |slot: &str, id: &str| wt_board::ActiveRunView {
            action_key: slot.into(),
            run_id: id.into(),
            // Run names come from files; the terminal never sees their controls.
            action_name: wt_core::sanitize_terminal_text("Lint\u{1b}[31m"),
        };
        assert_eq!(
            data.rows[0].action_facts,
            wt_board::ActionFacts {
                pr: wt_board::PrFact::Present {
                    open: true,
                    draft: true,
                },
                tracker_id: true,
                active_run: Some(active("eng-12-one", "run-2")),
            }
        );
        assert_eq!(
            data.rows[1].action_facts,
            wt_board::ActionFacts {
                // The read did not cover this branch: unknown, not "no PR".
                pr: wt_board::PrFact::Unknown,
                tracker_id: false,
                active_run: None,
            }
        );
        // Another host's row keeps what that host prepared.
        assert_eq!(data.rows[2].action_facts, prepared_elsewhere);
        assert_eq!(
            data.actions.runs,
            BTreeMap::from([
                ("eng-12-one".to_owned(), active("eng-12-one", "run-2")),
                ("main".to_owned(), active("main", "run-3")),
            ])
        );
        assert_eq!(data.actions.recent_args["deploy"][0].value, "staging");
        assert_eq!(data.actions.slots_blocked["wt"], "paths.wt_source not set");

        // Without a live GitHub read nothing is known about any branch.
        let unread = compose_with(Some(PaletteInputs {
            config: &config,
            state: None,
            github: None,
            checkouts: SourceSnapshot::default(),
        }));
        let data = unread.data().unwrap();
        assert_eq!(data.rows[0].action_facts.pr, wt_board::PrFact::Unknown);
        assert!(data.rows[1].action_facts.tracker_id, "no stored clear");
        assert!(data.actions.recent_args.is_empty());
    }

    #[test]
    fn a_missing_slot_checkout_is_named_for_its_palette() {
        let (root, mut config) = config();
        config.paths.main_clone = root.path().join("main");
        config.paths.dotfiles = root.path().join("dotfiles");
        config.paths.wt_source = None;
        std::fs::create_dir_all(&config.paths.main_clone).unwrap();
        let reason = |target| slot_unavailable(&config, target);
        assert_eq!(
            reason(wt_board::SessionTarget::WtSource).as_deref(),
            Some("paths.wt_source not set")
        );
        assert_eq!(
            reason(wt_board::SessionTarget::Dotfiles).as_deref(),
            Some("dotfiles checkout missing")
        );
        assert_eq!(reason(wt_board::SessionTarget::Main), None);
        assert_eq!(reason(wt_board::SessionTarget::Manager), None);
        assert_eq!(reason(wt_board::SessionTarget::Harness), None);
        config.paths.wt_source = Some(root.path().join("gone"));
        assert_eq!(
            slot_unavailable(&config, wt_board::SessionTarget::WtSource).as_deref(),
            Some("wt source checkout missing")
        );
    }

    #[test]
    fn a_retrying_actions_failed_automation_run_stays_off_the_attention_feed() {
        let failed = |keys: &[&str]| {
            let mut run = run("new", "failed", 110);
            run.meta.exit_code = Some(1);
            run.meta.auto_fire_keys = keys.iter().map(|key| (*key).to_owned()).collect();
            run
        };
        let now = tokio::time::Instant::now();
        let mut tracker = Tracker::new(100);
        tracker.retrying.insert("move".into());
        assert_eq!(tracker.observe(&[failed(&["key"])], now).len(), 1);
        assert!(tracker.attention.is_empty());
        // A person's own run of the same action is reported as before.
        let mut manual = Tracker::new(100);
        manual.retrying.insert("move".into());
        manual.observe(&[failed(&[])], now);
        assert_eq!(manual.attention.len(), 1);
        let mut plain = Tracker::new(100);
        plain.observe(&[failed(&["key"])], now);
        assert_eq!(plain.attention.len(), 1);
    }

    #[test]
    fn a_restack_conflict_is_not_reported_as_a_failed_action() {
        let mut conflict = run("new", "failed", 110);
        conflict.meta.action_id = wt_ops::restack_action::ACTION_ID.into();
        conflict.meta.action_name = "Restack stack".into();
        conflict.meta.exit_code = Some(wt_ops::restack_action::CONFLICT_EXIT);
        let mut refused = conflict.clone();
        refused.meta.run_id = "refused".into();
        refused.meta.exit_code = Some(1);
        let mut tracker = Tracker::new(100);
        tracker.observe(&[conflict, refused], tokio::time::Instant::now());
        let lines: Vec<&str> = tracker
            .attention
            .iter()
            .map(|line| line.text.as_str())
            .collect();
        assert_eq!(
            lines,
            [
                "Action stopped on a conflict: row / Restack stack",
                "Action failed: row / Restack stack"
            ]
        );
    }

    /// A restack that says how it stopped reads that way, with its detail,
    /// rather than as a failed action.
    #[test]
    fn a_restack_stop_reads_as_what_stopped_it() {
        let mut stopped = run("new", "failed", 110);
        stopped.meta.action_id = wt_ops::restack_action::ACTION_ID.into();
        stopped.meta.action_name = "Restack stack".into();
        stopped.meta.exit_code = Some(wt_ops::restack_action::CONFLICT_EXIT);
        stopped
            .meta
            .extra
            .insert("label".into(), "stopped on uncommitted changes".into());
        stopped.meta.extra.insert(
            "error".into(),
            "it has uncommitted or untracked changes; d2: handed to its agent".into(),
        );
        let mut tracker = Tracker::new(100);
        tracker.observe(&[stopped], tokio::time::Instant::now());
        assert_eq!(
            tracker.attention[0].text,
            "Action stopped on uncommitted changes: row / Restack stack: it has uncommitted or untracked changes; d2: handed to its agent"
        );
    }

    fn expected_runs(tracker: &Tracker) -> Vec<String> {
        tracker
            .pending
            .mutations()
            .map(|mutation| mutation.run_id.clone())
            .collect()
    }

    fn batch(status: &str) -> StatusBatch {
        StatusBatch {
            ids: vec!["ENG-1".into()],
            statuses: [("ENG-1".into(), status.into())].into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn completion_refreshes_once_and_newer_failure_cannot_revive_older_guard() {
        let now = tokio::time::Instant::now();
        let mut tracker = Tracker::new(100);
        assert!(
            tracker
                .observe(&[run("old", "succeeded", 90)], now)
                .is_empty()
        );
        assert!(tracker.pending.is_empty());
        assert!(
            tracker
                .observe(&[run("new", "running", 110)], now)
                .is_empty()
        );
        assert_eq!(expected_runs(&tracker), ["new"]);
        assert_eq!(
            tracker.observe(&[run("new", "succeeded", 110)], now).len(),
            1
        );
        assert!(
            tracker
                .observe(&[run("new", "succeeded", 110)], now)
                .is_empty()
        );
        tracker.observe(
            &[run("later", "failed", 120), run("new", "succeeded", 110)],
            now,
        );
        assert!(tracker.pending.is_empty());
        tracker.observe(&[run("new", "succeeded", 110)], now);
        assert!(
            tracker.pending.is_empty(),
            "a dropped expectation never revives"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn expectation_waits_for_fresh_reader_or_deadline_and_never_reappears() {
        let mut tracker = Tracker::new(100);
        tracker.observe(&[run("new", "running", 110)], tokio::time::Instant::now());
        // A tracker read that started before the run completed.
        let stale = Confirmed::for_test(batch("Review"));
        tokio::time::advance(Duration::from_secs(1)).await;
        tracker.observe(&[run("new", "succeeded", 110)], tokio::time::Instant::now());
        tracker.settle(Some(&stale), tokio::time::Instant::now());
        assert_eq!(expected_runs(&tracker), ["new"]);
        assert_eq!(
            tracker.pending.views()[0].phase,
            wt_runtime::PendingPhase::Accepted
        );
        tokio::time::advance(Duration::from_millis(10)).await;
        let fresh = Confirmed::for_test(batch("Review"));
        tracker.settle(Some(&fresh), tokio::time::Instant::now());
        assert!(tracker.pending.is_empty());
        tracker.observe(&[run("new", "succeeded", 110)], tokio::time::Instant::now());
        assert!(tracker.pending.is_empty());
        // Without a confirming read the accepted deadline drops it.
        tracker.observe(
            &[run("second", "succeeded", 120)],
            tokio::time::Instant::now(),
        );
        assert_eq!(expected_runs(&tracker), ["second"]);
        tokio::time::advance(Duration::from_secs(29)).await;
        tracker.settle(None, tokio::time::Instant::now());
        assert_eq!(expected_runs(&tracker), ["second"]);
        tokio::time::advance(Duration::from_secs(1)).await;
        tracker.settle(None, tokio::time::Instant::now());
        assert!(tracker.pending.is_empty());
        tracker.observe(
            &[run("second", "succeeded", 120)],
            tokio::time::Instant::now(),
        );
        assert!(tracker.pending.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_running_action_stays_in_flight_while_it_runs() {
        let mut tracker = Tracker::new(100);
        tracker.observe(&[run("slow", "running", 110)], tokio::time::Instant::now());
        for _ in 0..5 {
            tokio::time::advance(Duration::from_secs(50)).await;
            let now = tokio::time::Instant::now();
            tracker.renew_running(now);
            tracker.settle(Some(&Confirmed::for_test(batch("Review"))), now);
            assert_eq!(expected_runs(&tracker), ["slow"]);
            assert_eq!(
                tracker.pending.views()[0].phase,
                wt_runtime::PendingPhase::InFlight
            );
        }
        // An uncertain start drops it at once.
        tracker.observe(
            &[run("slow", "ambiguous", 110)],
            tokio::time::Instant::now(),
        );
        assert!(tracker.pending.is_empty());
    }

    #[test]
    fn a_running_create_install_marks_the_row_installing_until_it_ends() {
        let install = |id: &str, status: &str, started: u64| {
            let mut run = run(id, status, started);
            run.meta.action_id = CREATE_INSTALL_ACTION_ID.into();
            run.meta.issue_status = None;
            run
        };
        let compose_with = |runs: Vec<ActionRun>| {
            let board = Board {
                rows: vec![
                    wt_board::BoardRow {
                        key: "row".into(),
                        ..Default::default()
                    },
                    wt_board::BoardRow {
                        key: "other".into(),
                        ..Default::default()
                    },
                ],
                ..Board::default()
            };
            let output = compose(
                SourceSnapshot::test_live(Some(board), SourceState::Ready, Domain::Git),
                SourceSnapshot::test_live(
                    Some(ActionHistory { runs }),
                    SourceState::Ready,
                    Domain::Git,
                ),
                SourceSnapshot::default(),
                &Tracker::new(0),
                &mut wt_app_core::feeds::FailureClock::default(),
                None,
            );
            let data = output.data().unwrap();
            (data.rows[0].installing, data.rows[1].installing)
        };
        // A newer action on the row does not hide the running install.
        let mut newer = run("newer", "running", 120);
        newer.meta.issue_status = None;
        assert_eq!(
            compose_with(vec![newer, install("install", "running", 110)]),
            (true, false)
        );
        for ended in ["succeeded", "failed", "killed", "ambiguous"] {
            assert_eq!(
                compose_with(vec![install("install", ended, 110)]),
                (false, false),
                "{ended}"
            );
        }
        assert_eq!(compose_with(Vec::new()), (false, false));
    }

    /// An install that has not been given an install slot is not installing
    /// yet, and the row says so for exactly as long as that lasts.
    #[tokio::test]
    async fn a_creation_install_queued_for_a_slot_marks_its_row_as_waiting() {
        let locks = tempfile::tempdir().unwrap();
        let pool = wt_lifecycle::slots::DEPENDENCY_INSTALLS;
        let mut held = Vec::new();
        for _ in 0..pool.slots() {
            held.push(pool.try_acquire(locks.path()).await.unwrap().unwrap());
        }
        let mut install = run("install", "running", 110);
        install.meta.action_id = CREATE_INSTALL_ACTION_ID.into();
        install.meta.issue_status = None;
        let slug = install.meta.slug.clone();
        let key = row_key(&install.meta);
        let mut other = run("other", "running", 120);
        other.meta.issue_status = None;
        let history = ActionHistory {
            runs: vec![other, install],
        };
        assert!(
            install_waiting(locks.path(), Some(&history))
                .await
                .is_empty()
        );

        let cancel = tokio_util::sync::CancellationToken::new();
        let waiter = tokio::spawn({
            let (path, slug, cancel) = (locks.path().to_path_buf(), slug.clone(), cancel.clone());
            async move { pool.acquire(&path, Some(&slug), &cancel, || {}).await }
        });
        let waiting = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting = install_waiting(locks.path(), Some(&history)).await;
                if !waiting.is_empty() {
                    break waiting;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the queued install is seen");
        assert_eq!(waiting, BTreeSet::from([key.clone()]));

        let queued = |install_waiting: BTreeSet<String>, runs: Vec<ActionRun>| {
            let board = Board {
                rows: vec![wt_board::BoardRow {
                    key: key.clone(),
                    ..Default::default()
                }],
                ..Board::default()
            };
            let output = compose(
                SourceSnapshot::test_live(Some(board), SourceState::Ready, Domain::Git),
                SourceSnapshot::test_live(
                    Some(ActionHistory { runs }),
                    SourceState::Ready,
                    Domain::Git,
                ),
                SourceSnapshot::test_live(
                    Some(ActionLogs {
                        logs: BTreeMap::new(),
                        install_waiting,
                    }),
                    SourceState::Ready,
                    Domain::Git,
                ),
                &Tracker::new(0),
                &mut wt_app_core::feeds::FailureClock::default(),
                None,
            );
            let row = &output.data().unwrap().rows[0];
            (row.installing, row.install_queued)
        };
        assert_eq!(queued(waiting.clone(), history.runs.clone()), (true, true));
        assert_eq!(queued(BTreeSet::new(), history.runs.clone()), (true, false));
        // A stale answer about an install that has ended says nothing.
        assert_eq!(queued(waiting, Vec::new()), (false, false));

        held.pop();
        tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            install_waiting(locks.path(), Some(&history))
                .await
                .is_empty()
        );
    }

    /// A record rewritten in a run the pane holds and a run appearing are
    /// both reported, and a saved run the pane does not hold costs nothing:
    /// its files are not watched.
    #[test]
    fn the_watcher_follows_the_runs_shown_and_the_runs_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (shown, saved) = (root.join("shown"), root.join("saved"));
        for dir in [&shown, &saved] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("meta.json"), "{}").unwrap();
            std::fs::write(dir.join("stream.log"), "one\n").unwrap();
        }
        let mut shown_run = run("shown", "running", 110);
        shown_run.run_dir = shown.clone();
        // An ended run stays in the pane and is not followed.
        let mut ended_run = run("ended", "succeeded", 100);
        ended_run.run_dir = root.join("ended");
        let history = ActionHistory {
            runs: vec![shown_run, ended_run],
        };
        // The runs directory is in the watcher's set only where a watch of
        // it is cheap; the watcher itself is tried with it on every backend.
        let followed = BTreeSet::from([root.clone(), shown.clone()]);
        let by_events = |dirs: BTreeSet<PathBuf>| {
            dirs.into_iter()
                .filter(|dir| ROOT_BY_EVENTS || *dir != root)
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(
            watched_dirs(&root, Some(&history), &BTreeSet::new()),
            by_events(followed.clone())
        );
        assert_eq!(
            watched_dirs(&root, None, &BTreeSet::new()),
            by_events(BTreeSet::from([root.clone()]))
        );

        let (send, receive) = std::sync::mpsc::channel::<PathBuf>();
        let watcher = wt_app_core::watcher::new(move |event: notify::Result<notify::Event>| {
            for path in event.map(|event| event.paths).unwrap_or_default() {
                let _ = send.send(path);
            }
        })
        .unwrap();
        let watches = RunWatches {
            watcher,
            dirs: BTreeSet::new(),
        };
        let (watches, added) = watches.follow(followed.clone());
        assert!(added);
        assert_eq!(watches.dirs, followed);

        // The saved run's log grows first: a watcher that covered it would
        // report it no later than what follows.
        std::fs::write(saved.join("stream.log"), "one\ntwo\n").unwrap();
        std::fs::write(shown.join("meta.tmp-1"), "{\"status\":\"succeeded\"}").unwrap();
        std::fs::rename(shown.join("meta.tmp-1"), shown.join("meta.json")).unwrap();
        let appeared = root.join("appeared");
        std::fs::create_dir(&appeared).unwrap();

        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let reported = |seen: &[PathBuf], want: &Path| seen.iter().any(|path| path == want);
        while !(reported(&seen, &shown.join("meta.json")) && reported(&seen, &appeared)) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            seen.push(
                receive
                    .recv_timeout(left)
                    .unwrap_or_else(|_| panic!("the changes are reported; saw {seen:?}")),
            );
        }
        assert_eq!(
            touched(&root, &shown.join("meta.json")),
            Some(Touched::Record)
        );
        assert_eq!(touched(&root, &appeared), Some(Touched::Entry));
        assert_eq!(
            touched(&root, &shown.join("stream.log")),
            Some(Touched::Log)
        );
        assert_eq!(touched(&root, &shown.join("job.json")), None);
        assert!(
            !seen
                .iter()
                .any(|path| path.starts_with(&saved) && path != &saved),
            "a saved run's files are not watched: {seen:?}"
        );

        // A run that left the pane is let go.
        let (watches, added) = watches.follow(BTreeSet::from([root.clone()]));
        assert!(!added);
        assert_eq!(watches.dirs, BTreeSet::from([root.clone()]));
        std::fs::write(shown.join("done.json"), "{}").unwrap();
        std::fs::create_dir(root.join("later")).unwrap();
        let mut after = Vec::new();
        while !reported(&after, &root.join("later")) {
            after.push(
                receive
                    .recv_timeout(Duration::from_secs(10))
                    .expect("the runs directory is still followed"),
            );
        }
        assert!(!reported(&after, &shown.join("done.json")), "{after:?}");
    }

    /// A start makes its directory before it writes its record, and the
    /// runs directory says nothing more about that run afterwards. The
    /// directory is followed from when it appears, so the record landing in
    /// it is reported; a start that died long ago is not followed.
    #[test]
    fn a_run_directory_without_its_record_is_followed_until_it_lands() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (recorded, starting) = (root.join("recorded"), root.join("starting"));
        for dir in [&recorded, &starting] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(recorded.join("meta.json"), "{}").unwrap();
        std::fs::write(root.join("stray.txt"), "").unwrap();
        let name = |name: &str| std::ffi::OsString::from(name);
        let now = SystemTime::now();

        let (known, waiting) = unrecorded_runs(&root, BTreeSet::new(), now);
        assert_eq!(known, BTreeSet::from([name("recorded")]));
        assert_eq!(waiting, BTreeSet::from([starting.clone()]));
        assert!(watched_dirs(&root, None, &waiting).contains(&starting));
        // A start that never wrote its record is given up on.
        let later = now + UNRECORDED_AGE + Duration::from_secs(1);
        assert_eq!(
            unrecorded_runs(&root, known.clone(), later).1,
            BTreeSet::new()
        );
        assert_eq!(
            unrecorded_runs(&root.join("absent"), known.clone(), now),
            (known.clone(), BTreeSet::new())
        );

        let (send, receive) = std::sync::mpsc::channel::<PathBuf>();
        let watcher = wt_app_core::watcher::new(move |event: notify::Result<notify::Event>| {
            for path in event.map(|event| event.paths).unwrap_or_default() {
                let _ = send.send(path);
            }
        })
        .unwrap();
        let watches = RunWatches {
            watcher,
            dirs: BTreeSet::new(),
        };
        let (_watches, added) = watches.follow(waiting);
        assert!(added);
        std::fs::write(starting.join("job.json"), "{}").unwrap();
        std::fs::write(starting.join("meta.tmp-1"), "{}").unwrap();
        std::fs::rename(starting.join("meta.tmp-1"), starting.join("meta.json")).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let path = receive
                .recv_timeout(left)
                .expect("the record landing is reported");
            if touched(&root, &path) == Some(Touched::Record) {
                assert_eq!(path, starting.join("meta.json"));
                break;
            }
        }

        // With its record the run is known, and a known run is not read again.
        std::fs::remove_file(recorded.join("meta.json")).unwrap();
        let (known, waiting) = unrecorded_runs(&root, known, now);
        assert_eq!(known, BTreeSet::from([name("recorded"), name("starting")]));
        assert_eq!(waiting, BTreeSet::new());
    }

    /// The loop end to end, on a runs directory another process writes: a
    /// run whose directory appears a while before its record is shown when
    /// the record lands, and its end is shown too.
    #[tokio::test]
    async fn a_run_started_elsewhere_is_shown_when_its_record_lands_and_when_it_ends() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("actions");
        std::fs::create_dir(&root).unwrap();
        let scope = TaskScope::new();
        let listed = root.clone();
        // Lists what the action service lists: directories with a record.
        let runs = start_source(
            &scope,
            SourceSpec {
                name: "action-runs",
                domain: Domain::Actions,
                persistence: Persistence::Never("test"),
                policy: RefreshPolicy {
                    debounce: Duration::from_millis(10),
                    minimum_interval: Duration::from_millis(10),
                },
            },
            move |_| {
                let root = listed.clone();
                async move {
                    let mut runs = Vec::new();
                    for entry in std::fs::read_dir(&root)?.flatten() {
                        let Ok(status) = std::fs::read_to_string(entry.path().join("meta.json"))
                        else {
                            continue;
                        };
                        let mut listed = run(&entry.file_name().to_string_lossy(), &status, 110);
                        listed.run_dir = entry.path();
                        runs.push(listed);
                    }
                    Ok::<_, anyhow::Error>(ActionHistory { runs })
                }
            },
        );
        watch(
            &scope,
            root.clone(),
            runs.view(),
            SourceHandle::constant(SourceSnapshot::default()),
        );
        let mut updates = runs.view().subscribe();
        let status_of = |history: &ActionHistory| {
            history
                .runs
                .iter()
                .find(|run| run.meta.run_id == "late")
                .map(|run| run.meta.status)
        };
        async fn shown(
            updates: &mut tokio::sync::watch::Receiver<SourceSnapshot<ActionHistory>>,
            want: impl Fn(&ActionHistory) -> bool,
            what: &str,
        ) {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    if updates
                        .borrow_and_update()
                        .data()
                        .is_some_and(|history| want(history))
                    {
                        return;
                    }
                    updates.changed().await.unwrap();
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{what}"));
        }
        shown(&mut updates, |_| true, "the first read").await;

        let late = root.join("late");
        let record = |status: &str| {
            std::fs::write(late.join("meta.tmp-1"), status).unwrap();
            std::fs::rename(late.join("meta.tmp-1"), late.join("meta.json")).unwrap();
        };
        std::fs::create_dir(&late).unwrap();
        // Long enough for the directory's appearance to be read and found
        // to hold no run yet.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        record("running");
        shown(
            &mut updates,
            |history| status_of(history) == Some(ActionRunStatus::Running),
            "a record that lands after its directory is shown",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        record("succeeded");
        shown(
            &mut updates,
            |history| status_of(history) == Some(ActionRunStatus::Succeeded),
            "the run's end is shown",
        )
        .await;
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A run appearing or leaving changes the runs directory's mark, also
    /// when both happen faster than its timestamp can tell apart. Only
    /// macOS reads the mark, and the link count is its file system's.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn the_runs_directory_mark_changes_with_its_runs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert_eq!(runs_mark(&root.join("absent")).await, None);
        let mut marks = vec![runs_mark(root).await.unwrap()];
        for name in ["one", "two", "three"] {
            std::fs::create_dir(root.join(name)).unwrap();
            marks.push(runs_mark(root).await.unwrap());
        }
        std::fs::remove_dir(root.join("two")).unwrap();
        marks.push(runs_mark(root).await.unwrap());
        for pair in marks.windows(2) {
            assert_ne!(pair[0], pair[1], "{marks:?}");
        }
        // A file written into a run leaves it alone.
        std::fs::write(root.join("one").join("meta.json"), "{}").unwrap();
        assert_eq!(runs_mark(root).await.unwrap(), *marks.last().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn pending_status_is_projected_onto_the_row_and_marked() {
        let mut tracker = Tracker::new(100);
        tracker.observe(&[run("new", "running", 110)], tokio::time::Instant::now());
        let board = Board {
            rows: vec![wt_board::BoardRow {
                key: "row".into(),
                issue_id: Some("ENG-1".into()),
                issue_status: Some("Todo".into()),
                ..wt_board::BoardRow::default()
            }],
            ..Board::default()
        };
        let output = compose(
            SourceSnapshot::test_live(Some(board), SourceState::Ready, Domain::Git),
            SourceSnapshot::default(),
            SourceSnapshot::default(),
            &tracker,
            &mut wt_app_core::feeds::FailureClock::default(),
            None,
        );
        let data = output.data().unwrap();
        assert_eq!(data.rows[0].issue_status.as_deref(), Some("Review"));
        assert_eq!(
            data.pending_views,
            vec![wt_runtime::PendingView {
                target: Target::row(None, "row"),
                label: "moving ENG-1 to Review".into(),
                phase: wt_runtime::PendingPhase::InFlight,
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn issue_status_expectation_meets_the_mutation_contract() {
        wt_runtime::conformance::mutation(
            IssueExpectation {
                run_id: "run-1".into(),
                row_key: "row".into(),
                issue_id: "ENG-1".into(),
                status: "Review".into(),
            },
            batch("Todo"),
            batch("Review"),
        )
        .await;
    }
}
