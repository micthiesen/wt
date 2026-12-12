//! Bounded host-local activity polling for live harness sessions.
//!
//! This source never invalidates Git. It publishes only when a session's latest
//! transcript time, an event, or a usage value changes; an empty poll is intentionally invisible to the TUI.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use wt_core::Domain;
use wt_core::HarnessId;
use wt_harness::{
    ClaudeActivityClock, ClaudePaths, HarnessOutputTarget, OpenCodeActivityTracker,
    OpenCodeEventLevel, OpenCodeHarness, OpenCodeOutputTracker, OpenCodePaths, session_jsonl_path,
};
use wt_runtime::{
    Persistence, SourceHandle, SourceSnapshot, SourceSpec, SourceState, Stamp, TaskScope,
    leaf_channel,
};
use wt_tmux::{TmuxClient, TmuxServer};

use crate::session_source::{SessionDiscoveries, SessionInventory, SessionKey, SessionSources};
use wt_app_core::{
    context::AppContext,
    harness::{AgentTarget, AppHarness},
};

const ACTIVITY_INTERVAL: Duration = Duration::from_millis(2_500);
const USAGE_INTERVAL: Duration = Duration::from_secs(60);
const MAX_READ_PER_TICK: usize = 32 * 1024;
const MAX_PENDING_LINE: usize = 256 * 1024;
const MAX_SEED_BYTES: u64 = 64 * 1024;
const MAX_DELTA_BYTES: u64 = 8 * 1024 * 1024;
const MAX_EVENT_LINES: usize = 500;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActivityKindDto {
    Info,
    Dim,
    Ok,
    Warn,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEvent {
    pub id: u64,
    pub timestamp_ms: i64,
    pub slug: String,
    pub harness: HarnessId,
    pub level: ActivityKindDto,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
/// When a live session's transcript last said something: automations read
/// it to tell a working worktree from a quiet one.
pub struct SessionTailSnapshot {
    pub key: SessionKey,
    pub latest_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsagePeriodDto {
    pub utilization: f64,
    pub resets_at: Option<String>,
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSnapshot {
    pub claude_five_hour: Option<UsagePeriodDto>,
    pub claude_seven_day: Option<UsagePeriodDto>,
    pub claude_seven_day_scoped: Vec<UsagePeriodDto>,
    pub opencode_five_hour: Option<f64>,
    pub opencode_seven_day: Option<f64>,
    pub cached_at_ms: i64,
    /// When Claude's usage file was last written. Something outside wt
    /// fetches it, so an old file means that fetch is failing or idle.
    #[serde(default)]
    pub claude_observed_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActivitySnapshot {
    pub tails: Vec<SessionTailSnapshot>,
    pub events: VecDeque<SessionEvent>,
    pub usage: Option<UsageSnapshot>,
    /// The persisted primary harness name, read with each activity pass.
    #[serde(default)]
    pub primary: Option<String>,
    /// Exact live V2 identities; None means the pending-input read failed.
    #[serde(default)]
    pub opencode_inputs: Vec<OpenCodeInputSnapshot>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCodeInputSnapshot {
    pub key: SessionKey,
    pub pending: Option<bool>,
}

pub struct SessionActivitySources {
    pub activity: SourceHandle<SessionActivitySnapshot>,
}

#[derive(Default)]
struct ActivityCursors {
    claude: BTreeMap<SessionKey, ClaudeTailCursor>,
    opencode: OpenCodeActivityTracker,
    opencode_inputs_checked: Option<std::time::Instant>,
    opencode_inputs_error: Option<String>,
    opencode_output: OpenCodeOutputTracker,
    next_event_id: u64,
}

pub fn start(
    scope: &TaskScope,
    context: &AppContext,
    sessions: &SessionSources,
) -> SessionActivitySources {
    let (activity, mut publisher) = leaf_channel(
        scope,
        SourceSpec {
            name: "session-activity",
            domain: Domain::Sessions,
            persistence: Persistence::Never("live harness transcripts"),
            policy: Default::default(),
        },
    );
    let app = AppHarness::new(context);
    let paths = ClaudePaths::new(&context.home, &context.config.paths.cache_root);
    let tmux = TmuxClient::new(
        context.processes.clone(),
        TmuxServer::named(context.config.tmux.socket.clone()).with_cwd(context.home.clone()),
    );
    let opencode = OpenCodeHarness::new(
        OpenCodePaths::new(&context.home, &context.config.paths.cache_root),
        context.processes.clone(),
        tmux,
    );
    let opencode_usage = usage_reader(&context.config.harness, &opencode);
    let primary_path = context.config.paths.cache_root.join("harness.json");
    let primary_fallback = context.config.harness.primary;
    let cancellation = scope.token();
    let scope_cancel = scope.token();
    let inventory = sessions.inventory.view();
    let discoveries = sessions.discoveries.view();
    let git = sessions.git.clone();
    let commands = sessions.commands.clone();
    scope.spawn(async move {
        let mut inventory_updates = inventory.subscribe();
        let mut discovery_updates = discoveries.subscribe();
        let mut git_updates = git.subscribe();
        let mut snapshot = SessionActivitySnapshot::default();
        let mut cursors = ActivityCursors {
            next_event_id: 1,
            ..Default::default()
        };
        let mut next_activity = tokio::time::interval(ACTIVITY_INTERVAL);
        next_activity.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next_usage = tokio::time::Instant::now();
        let mut last_published = snapshot.clone();
        let mut usage_error = None;
        let mut last_published_error = None;

        let mut undelivered_discoveries = std::collections::BTreeSet::new();
        loop {
            let active = active_from_sources(
                &app,
                git_updates.borrow().clone(),
                inventory_updates.borrow().clone(),
                discovery_updates.borrow().clone(),
            );
            // A pass someone asked for is published even when nothing
            // changed: its newer stamp is what settles a pending change that
            // names the sessions.
            let mut asked = false;
            tokio::select! {
                biased;
                _ = scope_cancel.cancelled() => break,
                _ = cancellation.cancelled() => break,
                changed = inventory_updates.changed() => if changed.is_err() { break; },
                changed = discovery_updates.changed() => if changed.is_err() { break; },
                changed = git_updates.changed() => if changed.is_err() { break; },
                // An explicit refresh (e.g. after the primary harness changed)
                // runs a pass even when no session input changed.
                request = publisher.requested() => if request.is_none() { break; } else { asked = true; },
                _ = next_activity.tick(), if !active.is_empty() => {},
                _ = tokio::time::sleep_until(next_usage) => {
                    next_usage = tokio::time::Instant::now() + USAGE_INTERVAL;
                    let (usage, errors) = fetch_usage(
                        &paths, opencode_usage.as_ref(), snapshot.usage.as_ref(), &cancellation,
                    ).await;
                    snapshot.usage = Some(usage);
                    usage_error = (!errors.is_empty()).then(|| errors.join("; "));
                }
            }
            if scope_cancel.is_cancelled() || cancellation.is_cancelled() {
                break;
            }
            // The pass observes transcripts from here on.
            let observed = Stamp::now();
            let active = active_from_sources(
                &app,
                git_updates.borrow().clone(),
                inventory_updates.borrow().clone(),
                discovery_updates.borrow().clone(),
            );
            let (_changed, discovery_changed, poll_errors) = poll_active(
                &paths,
                &opencode,
                &mut cursors,
                &mut snapshot,
                &active,
                &cancellation,
            )
            .await;
            // A request the full queue refused is asked again next pass;
            // otherwise a slug's last change before it went idle would wait
            // for the discovery backstop.
            let requests = std::mem::take(&mut undelivered_discoveries)
                .into_iter()
                .chain(discovery_changed)
                .collect::<std::collections::BTreeSet<_>>();
            for (slug, harness) in requests {
                if !commands.discover(slug.clone(), harness) {
                    undelivered_discoveries.insert((slug, harness));
                }
            }
            snapshot.primary =
                Some(wt_app_core::harness::read_primary(&primary_path, primary_fallback).await.as_str().to_owned());
            let errors = usage_error
                .iter()
                .cloned()
                .chain(poll_errors)
                .collect::<Vec<_>>();
            let last_error = (!errors.is_empty()).then(|| errors.join("; "));
            if scope_cancel.is_cancelled() || cancellation.is_cancelled() {
                continue;
            }
            if snapshot != last_published || last_error != last_published_error || asked {
                last_published_error = last_error.clone();
                last_published = snapshot.clone();
                // Partial failures still carry the tails that did update.
                publisher.publish_live_with_state(
                    snapshot.clone(),
                    observed,
                    last_error.as_ref().map_or(SourceState::Ready, |error| {
                        SourceState::Failed(error.clone().into())
                    }),
                );
            }
        }
    });
    SessionActivitySources {
        activity: activity.view(),
    }
}

#[derive(Clone)]
struct ActiveSession {
    key: SessionKey,
    target: AgentTarget,
}

fn current_active(
    app: &AppHarness,
    worktrees: Option<&Vec<wt_vcs::WorktreeSnapshot>>,
    inventory: Option<&SessionInventory>,
    discoveries: Option<&SessionDiscoveries>,
) -> Vec<ActiveSession> {
    let (Some(inventory), Some(discoveries), Some(worktrees)) = (inventory, discoveries, worktrees)
    else {
        return Vec::new();
    };
    let targets = app.targets(worktrees);
    let by_slug = targets
        .into_iter()
        .map(|target| (target.slug.clone(), target))
        .collect::<BTreeMap<_, _>>();
    discoveries
        .iter()
        .filter(|entry| {
            entry.session.is_live
                && !app.harness_config().hidden.contains(&entry.key.harness)
                && crate::session_source::is_session_live(
                    inventory,
                    entry.key.harness,
                    &entry.session,
                )
        })
        .filter_map(|entry| {
            by_slug
                .get(&entry.key.slug)
                .filter(|target| !target.remote)
                .cloned()
                .map(|target| ActiveSession {
                    key: entry.key.clone(),
                    target,
                })
        })
        .collect()
}

fn active_from_sources(
    app: &AppHarness,
    git: SourceSnapshot<Vec<wt_vcs::WorktreeSnapshot>>,
    inventory: SourceSnapshot<SessionInventory>,
    discoveries: SourceSnapshot<SessionDiscoveries>,
) -> Vec<ActiveSession> {
    // A failed discovery pass names only the targets that failed; it keeps
    // every other session's discovery, so it must not retire their tails.
    if matches!(git.state(), SourceState::Failed(_))
        || matches!(inventory.state(), SourceState::Failed(_))
    {
        return Vec::new();
    }
    current_active(
        app,
        git.data().map(Arc::as_ref),
        inventory.data().map(Arc::as_ref),
        discoveries.data().map(Arc::as_ref),
    )
}

async fn poll_active(
    paths: &ClaudePaths,
    opencode: &OpenCodeHarness,
    cursors: &mut ActivityCursors,
    snapshot: &mut SessionActivitySnapshot,
    active: &[ActiveSession],
    cancel: &CancellationToken,
) -> (
    bool,
    std::collections::BTreeSet<(String, HarnessId)>,
    Vec<String>,
) {
    let (input_changed, input_error) =
        poll_opencode_inputs(opencode, cursors, snapshot, active, cancel).await;
    let ActivityCursors {
        claude: claude_cursors,
        opencode: opencode_tracker,
        opencode_output: opencode_output_tracker,
        next_event_id,
        ..
    } = cursors;
    let mut changed = input_changed;
    let mut discovery_changed = std::collections::BTreeSet::new();
    let mut errors = input_error.into_iter().collect::<Vec<_>>();
    let opencode_active = active
        .iter()
        .filter(|entry| entry.key.harness == HarnessId::Opencode)
        .map(|entry| (entry.key.slug.clone(), entry.target.cwd.clone()))
        .collect::<Vec<_>>();
    if !opencode_active.is_empty() {
        match opencode
            .poll_activity_async(opencode_tracker.clone(), opencode_active, cancel)
            .await
        {
            Ok((tracker, batch)) => {
                *opencode_tracker = tracker;
                for event in batch.events {
                    changed |= push_event(
                        snapshot,
                        next_event_id,
                        event.slug,
                        HarnessId::Opencode,
                        opencode_level(event.level),
                        event.text,
                    );
                }
                changed |= batch.changed;
                if batch.changed {
                    discovery_changed.extend(
                        active
                            .iter()
                            .filter(|entry| entry.key.harness == HarnessId::Opencode)
                            .map(|entry| (entry.key.slug.clone(), HarnessId::Opencode)),
                    );
                }
            }
            Err(error) => errors.push(format!("OpenCode activity: {error}")),
        }
    }
    let opencode_output_targets = output_targets(active, HarnessId::Opencode);
    let (tracker, result) = if opencode_output_targets.is_empty() {
        (OpenCodeOutputTracker::default(), Ok(Vec::new()))
    } else {
        opencode
            .poll_output_async(
                opencode_output_tracker.clone(),
                opencode_output_targets,
                cancel,
            )
            .await
    };
    *opencode_output_tracker = tracker;
    match result {
        Ok(updates) => {
            for update in updates {
                let slug = update.slug.clone();
                let output_changed = apply_output_update(snapshot, HarnessId::Opencode, update);
                changed |= output_changed;
                if output_changed {
                    discovery_changed.insert((slug, HarnessId::Opencode));
                }
            }
        }
        Err(error) => errors.push(format!("OpenCode output: {error}")),
    }
    let claude_active = active
        .iter()
        .filter(|entry| entry.key.harness == HarnessId::Claude)
        .map(|entry| {
            (
                entry.key.clone(),
                session_jsonl_path(&paths.home, &entry.target.cwd, &entry.key.session_id),
            )
        })
        .collect::<Vec<_>>();
    let mut cursors = claude_cursors.clone();
    let mut tails = snapshot.tails.clone();
    let fallback_cursors = cursors.clone();
    let fallback_tails = tails.clone();
    let claude_cancel = cancel.clone();
    let read = tokio::task::spawn_blocking(move || {
        let (changed, moved, errors) =
            poll_claude(&claude_active, &mut cursors, &mut tails, &claude_cancel);
        (cursors, tails, changed, moved, errors)
    })
    .await;
    match read {
        Ok((cursors, tails, updated, moved, read_errors)) => {
            *claude_cursors = cursors;
            snapshot.tails = tails;
            changed |= !updated.is_empty();
            discovery_changed.extend(claude_rediscoveries(moved));
            errors.extend(read_errors);
        }
        Err(error) => {
            *claude_cursors = fallback_cursors;
            snapshot.tails = fallback_tails;
            errors.push(format!("Claude output worker: {error}"));
        }
    }
    let active_keys = active
        .iter()
        .map(|entry| entry.key.clone())
        .collect::<std::collections::BTreeSet<_>>();
    claude_cursors.retain(|key, _| active_keys.contains(key));
    // Retire closed sessions so a controller held open for weeks cannot retain
    // every transcript it has ever displayed.
    snapshot
        .tails
        .retain(|tail| active_keys.contains(&tail.key));
    (changed, discovery_changed, errors)
}

async fn poll_opencode_inputs(
    opencode: &OpenCodeHarness,
    cursors: &mut ActivityCursors,
    snapshot: &mut SessionActivitySnapshot,
    active: &[ActiveSession],
    cancel: &CancellationToken,
) -> (bool, Option<String>) {
    let active = active
        .iter()
        .filter(|entry| entry.key.harness == HarnessId::Opencode)
        .collect::<Vec<_>>();
    if active.is_empty() {
        cursors.opencode_inputs_checked = None;
        cursors.opencode_inputs_error = None;
        let changed = !snapshot.opencode_inputs.is_empty();
        snapshot.opencode_inputs.clear();
        return (changed, None);
    }
    let old = snapshot.opencode_inputs.clone();
    snapshot.opencode_inputs = active
        .iter()
        .map(|entry| OpenCodeInputSnapshot {
            key: entry.key.clone(),
            pending: old
                .iter()
                .find(|input| input.key == entry.key)
                .and_then(|input| input.pending),
        })
        .collect();
    if cursors
        .opencode_inputs_checked
        .is_none_or(|at| at.elapsed() >= Duration::from_secs(5))
    {
        cursors.opencode_inputs_checked = Some(std::time::Instant::now());
        // V2 scopes these endpoints by location. Coalesce shared checkouts and
        // bound concurrency rather than requesting once per live slot.
        let locations = active
            .iter()
            .map(|entry| entry.target.cwd.clone())
            .collect::<BTreeSet<_>>();
        let requests = stream::iter(locations)
            .map(|cwd| async move {
                let result = opencode.pending_inputs(&cwd, cancel).await;
                (cwd, result)
            })
            .buffer_unordered(2)
            .collect::<Vec<_>>();
        // This optional provider read must not hold every harness's activity
        // behind OpenCode's service timeout. The entire batch has one budget.
        let results = match tokio::time::timeout(Duration::from_secs(2), requests).await {
            Ok(results) => results,
            Err(_) => {
                for input in &mut snapshot.opencode_inputs {
                    input.pending = None;
                }
                cursors.opencode_inputs_error =
                    Some("OpenCode pending input exceeded the 2s activity budget".into());
                return (
                    snapshot.opencode_inputs != old,
                    cursors.opencode_inputs_error.clone(),
                );
            }
        };
        let mut errors = Vec::new();
        for (cwd, result) in results {
            if let Err(error) = &result {
                errors.push(format!(
                    "OpenCode pending input at {}: {error}",
                    cwd.display()
                ));
            }
            for entry in active.iter().filter(|entry| entry.target.cwd == cwd) {
                if let Some(input) = snapshot
                    .opencode_inputs
                    .iter_mut()
                    .find(|input| input.key == entry.key)
                {
                    input.pending = result
                        .as_ref()
                        .ok()
                        .map(|ids| ids.contains(&entry.key.session_id));
                }
            }
        }
        cursors.opencode_inputs_error = (!errors.is_empty()).then(|| errors.join("; "));
    }
    (
        snapshot.opencode_inputs != old,
        cursors.opencode_inputs_error.clone(),
    )
}

fn output_targets(active: &[ActiveSession], harness: HarnessId) -> Vec<HarnessOutputTarget> {
    active
        .iter()
        .filter(|entry| entry.key.harness == harness)
        .map(|entry| HarnessOutputTarget {
            slug: entry.key.slug.clone(),
            cwd: entry.target.cwd.clone(),
            session_id: entry.key.session_id.clone(),
        })
        .collect()
}

fn apply_output_update(
    snapshot: &mut SessionActivitySnapshot,
    harness: HarnessId,
    update: wt_harness::HarnessOutputUpdate,
) -> bool {
    let key = SessionKey {
        slug: update.slug,
        harness,
        session_id: update.session_id,
    };
    if update.reset {
        if let Some(tail) = snapshot.tails.iter_mut().find(|tail| tail.key == key) {
            tail.latest_ms = None;
        } else {
            snapshot.tails.push(SessionTailSnapshot {
                key: key.clone(),
                latest_ms: None,
            });
            snapshot
                .tails
                .sort_by(|left, right| left.key.cmp(&right.key));
        }
    }
    if update.latest_ms.is_none() && !update.reset {
        return false;
    }
    let Some(tail) = snapshot.tails.iter_mut().find(|tail| tail.key == key) else {
        return false;
    };
    tail.latest_ms = tail.latest_ms.max(update.latest_ms);
    true
}

/// Discovery re-reads every transcript of a slug, so only the slugs whose own
/// tail moved are asked for; the discovery backstop covers the rest.
fn claude_rediscoveries(updated: BTreeSet<SessionKey>) -> BTreeSet<(String, HarnessId)> {
    updated
        .into_iter()
        .map(|key| (key.slug, HarnessId::Claude))
        .collect()
}

/// Advances each active tail and returns the sessions whose displayed tail
/// changed, then those whose transcript moved at all.
fn poll_claude(
    active: &[(SessionKey, PathBuf)],
    claude_cursors: &mut BTreeMap<SessionKey, ClaudeTailCursor>,
    tails: &mut Vec<SessionTailSnapshot>,
    cancel: &CancellationToken,
) -> (BTreeSet<SessionKey>, BTreeSet<SessionKey>, Vec<String>) {
    let mut changed = BTreeSet::new();
    let mut moved = BTreeSet::new();
    let mut errors = Vec::new();
    for (key, path) in active {
        if cancel.is_cancelled() {
            break;
        }
        let cursor = claude_cursors
            .entry(key.clone())
            .or_insert_with(|| ClaudeTailCursor::new(path.clone()));
        match cursor.read_delta(path) {
            Ok(read) => {
                if read.reset || read.grew {
                    moved.insert(key.clone());
                }
                if read.reset {
                    if let Some(tail) = tails.iter_mut().find(|tail| tail.key == *key) {
                        tail.latest_ms = None;
                    } else {
                        tails.push(SessionTailSnapshot {
                            key: key.clone(),
                            latest_ms: None,
                        });
                        tails.sort_by(|left, right| left.key.cmp(&right.key));
                    }
                    changed.insert(key.clone());
                }
                if let Some(latest_ms) = read.latest_ms {
                    if let Some(tail) = tails.iter_mut().find(|tail| tail.key == *key) {
                        tail.latest_ms = tail.latest_ms.max(Some(latest_ms));
                    } else {
                        tails.push(SessionTailSnapshot {
                            key: key.clone(),
                            latest_ms: Some(latest_ms),
                        });
                        tails.sort_by(|a, b| a.key.cmp(&b.key));
                    }
                    changed.insert(key.clone());
                }
            }
            Err(error) => {
                errors.push(format!("Claude output {}: {error}", path.display()));
            }
        }
    }
    (changed, moved, errors)
}

fn push_event(
    snapshot: &mut SessionActivitySnapshot,
    next: &mut u64,
    slug: String,
    harness: HarnessId,
    level: ActivityKindDto,
    text: String,
) -> bool {
    if text.is_empty() {
        return false;
    }
    let id = *next;
    *next = next.saturating_add(1);
    snapshot.events.push_back(SessionEvent {
        id,
        timestamp_ms: epoch_ms(),
        slug,
        harness,
        level,
        text,
    });
    while snapshot.events.len() > MAX_EVENT_LINES {
        snapshot.events.pop_front();
    }
    true
}

fn opencode_level(level: OpenCodeEventLevel) -> ActivityKindDto {
    match level {
        OpenCodeEventLevel::Info => ActivityKindDto::Info,
        OpenCodeEventLevel::Dim => ActivityKindDto::Dim,
        OpenCodeEventLevel::Ok => ActivityKindDto::Ok,
        OpenCodeEventLevel::Warn => ActivityKindDto::Warn,
    }
}

fn epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// A hidden harness's database is not read for usage: its owner chose not
/// to run it, and the read is a SQLite scan every minute.
fn usage_reader(
    config: &wt_config::HarnessConfig,
    opencode: &OpenCodeHarness,
) -> Option<OpenCodeHarness> {
    (!config.hidden.contains(&HarnessId::Opencode)).then(|| opencode.clone())
}

async fn fetch_usage(
    claude_paths: &ClaudePaths,
    opencode: Option<&OpenCodeHarness>,
    previous: Option<&UsageSnapshot>,
    cancel: &CancellationToken,
) -> (UsageSnapshot, Vec<String>) {
    let claude = claude_paths.usage_file();
    let (claude, opencode_cost) = tokio::join!(
        tokio::task::spawn_blocking(move || wt_harness::read_claude_usage(&claude)),
        async {
            match opencode {
                Some(opencode) => opencode.cost_async(epoch_ms(), cancel).await,
                None => Ok(None),
            }
        },
    );
    merge_usage(
        previous,
        claude.map_err(|error| error.to_string()),
        opencode_cost.map_err(|error| error.to_string()),
    )
}

/// Independent providers update independently. A broken optional adapter must
/// neither hide healthy usage nor erase its own last good observation.
fn merge_usage(
    previous: Option<&UsageSnapshot>,
    claude: Result<Option<wt_harness::ClaudeUsage>, String>,
    opencode: Result<Option<wt_harness::OpenCodeCost>, String>,
) -> (UsageSnapshot, Vec<String>) {
    // Fetch time is not a display change. Preserve it across equal readings
    // so an idle board is not republished just because the timer fired.
    let mut usage = previous.cloned().unwrap_or_else(|| UsageSnapshot {
        cached_at_ms: epoch_ms(),
        ..Default::default()
    });
    let mut errors = Vec::new();
    match claude {
        Ok(value) => {
            usage.claude_observed_at_ms = value.as_ref().map(|value| value.cached_at_ms);
            usage.claude_five_hour = value
                .as_ref()
                .and_then(|value| value.five_hour.clone())
                .map(usage_period);
            usage.claude_seven_day = value
                .as_ref()
                .and_then(|value| value.seven_day.clone())
                .map(usage_period);
            usage.claude_seven_day_scoped = value
                .map(|value| {
                    value
                        .seven_day_scoped
                        .into_iter()
                        .map(usage_period)
                        .collect()
                })
                .unwrap_or_default();
        }
        Err(error) => errors.push(format!("Claude usage: {error}")),
    }
    match opencode {
        Ok(value) => {
            usage.opencode_five_hour = value.as_ref().map(|value| value.five_hour);
            usage.opencode_seven_day = value.map(|value| value.seven_day);
        }
        Err(error) => errors.push(format!("OpenCode usage: {error}")),
    }
    (usage, errors)
}

fn usage_period(value: wt_harness::UsagePeriod) -> UsagePeriodDto {
    UsagePeriodDto {
        utilization: value.utilization,
        resets_at: value.resets_at,
        label: value.label,
    }
}

#[derive(Clone, Default)]
struct ClaudeTailCursor {
    path: PathBuf,
    offset: u64,
    pending: Vec<u8>,
    drop_first_fragment: bool,
    initialized: bool,
    clock: ClaudeActivityClock,
}

impl ClaudeTailCursor {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            ..Self::default()
        }
    }

    fn read_delta(&mut self, path: &Path) -> std::io::Result<ClaudeTailRead> {
        let mut reset = false;
        if self.path != path {
            *self = Self::new(path.to_owned());
            reset = true;
        }
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ClaudeTailRead {
                    latest_ms: None,
                    reset,
                    grew: false,
                });
            }
            Err(error) => return Err(error),
        };
        if metadata.len() < self.offset {
            *self = Self::new(path.to_owned());
            reset = true;
        }
        if !self.initialized {
            self.offset = metadata.len().saturating_sub(MAX_SEED_BYTES);
            self.drop_first_fragment = self.offset > 0;
            self.initialized = true;
        }
        if metadata.len().saturating_sub(self.offset) > MAX_DELTA_BYTES {
            self.offset = metadata.len().saturating_sub(MAX_SEED_BYTES);
            self.pending.clear();
            self.drop_first_fragment = self.offset > 0;
            self.clock = ClaudeActivityClock::default();
            reset = true;
        }
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes =
            vec![0; (metadata.len().saturating_sub(self.offset) as usize).min(MAX_READ_PER_TICK)];
        let count = file.read(&mut bytes)?;
        bytes.truncate(count);
        self.offset = self.offset.saturating_add(count as u64);
        let mut latest_ms = None;
        for byte in bytes {
            if byte == b'\n' {
                if !self.drop_first_fragment
                    && let Ok(line) = std::str::from_utf8(&self.pending)
                {
                    latest_ms = latest_ms.max(self.clock.observe_line(line));
                }
                self.pending.clear();
                self.drop_first_fragment = false;
            } else if self.pending.len() < MAX_PENDING_LINE {
                self.pending.push(byte);
            } else {
                self.pending.clear();
                self.drop_first_fragment = true;
            }
        }
        Ok(ClaudeTailRead {
            latest_ms,
            reset,
            grew: count > 0,
        })
    }
}

struct ClaudeTailRead {
    /// The newest time among the entries read that count as activity.
    latest_ms: Option<i64>,
    reset: bool,
    /// Bytes were read, whether or not they count as activity. A title or
    /// last-prompt row is not activity but changes what discovery reports.
    grew: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;
    use wt_platform::process::ProcessRunner;
    use wt_tmux::{TmuxClient, TmuxServer};

    #[test]
    fn usage_failure_is_scoped_to_its_provider_and_recovers() {
        let previous = UsageSnapshot {
            opencode_five_hour: Some(1.0),
            opencode_seven_day: Some(4.0),
            cached_at_ms: 123,
            ..Default::default()
        };
        let claude = wt_harness::ClaudeUsage {
            five_hour: Some(wt_harness::UsagePeriod {
                utilization: 42.0,
                resets_at: None,
                label: None,
            }),
            seven_day: None,
            seven_day_scoped: Vec::new(),
            cached_at_ms: 456,
        };
        let (updated, errors) = merge_usage(
            Some(&previous),
            Ok(Some(claude)),
            Err("no such table: message".into()),
        );
        assert_eq!(updated.claude_five_hour.as_ref().unwrap().utilization, 42.0);
        assert_eq!(updated.opencode_five_hour, Some(1.0));
        assert_eq!(updated.opencode_seven_day, Some(4.0));
        assert_eq!(updated.cached_at_ms, 123);
        assert_eq!(errors, ["OpenCode usage: no such table: message"]);

        let (recovered, errors) = merge_usage(
            Some(&updated),
            Err("temporarily unavailable".into()),
            Ok(Some(wt_harness::OpenCodeCost {
                five_hour: 2.0,
                seven_day: 5.0,
            })),
        );
        assert_eq!(recovered.claude_five_hour, updated.claude_five_hour);
        assert_eq!(recovered.opencode_five_hour, Some(2.0));
        assert_eq!(errors, ["Claude usage: temporarily unavailable"]);
        let (empty, errors) = merge_usage(Some(&recovered), Ok(None), Ok(None));
        assert!(empty.claude_five_hour.is_none());
        assert!(empty.opencode_five_hour.is_none());
        assert!(errors.is_empty());
    }

    /// Hiding OpenCode stops the minutely read of its database: a database
    /// that fails to open is reported while it is shown and never touched
    /// once it is hidden.
    #[tokio::test]
    async fn a_hidden_opencode_is_not_read_for_usage() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let database = temp.path().join("opencode.db");
        std::fs::write(&database, "not a database").unwrap();
        let paths = OpenCodePaths::new(&home, temp.path().join("cache")).with_database(database);
        let runner = ProcessRunner::new(NonZeroUsize::new(1).unwrap());
        let opencode = OpenCodeHarness::new(
            paths,
            runner.clone(),
            TmuxClient::new(runner, TmuxServer::named("test-hidden-usage")),
        );
        let claude = ClaudePaths::new(&home, temp.path().join("cache"));
        let cancel = CancellationToken::new();
        let mut config = wt_config::HarnessConfig::default();
        let (_, shown) = fetch_usage(
            &claude,
            usage_reader(&config, &opencode).as_ref(),
            None,
            &cancel,
        )
        .await;
        assert!(
            shown
                .iter()
                .any(|error| error.starts_with("OpenCode usage")),
            "{shown:?}"
        );
        config.hidden.insert(HarnessId::Opencode);
        let (usage, hidden) = fetch_usage(
            &claude,
            usage_reader(&config, &opencode).as_ref(),
            None,
            &cancel,
        )
        .await;
        assert!(hidden.is_empty(), "{hidden:?}");
        assert_eq!(usage.opencode_five_hour, None);
    }

    #[tokio::test]
    async fn active_polling_rechecks_exact_identity_even_if_discovery_claims_live() {
        use crate::session_source::{DiscoveredSession, SessionDescriptor};
        use wt_app_core::test_support::CommandFixture;
        let fixture = CommandFixture::new().await.unwrap();
        let app = AppHarness::new(&fixture.ctx);
        let worktrees = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let mut inventory = SessionInventory::default();
        inventory.all.insert(
            "one-opencode".into(),
            SessionDescriptor {
                name: "one-opencode".into(),
                id: "$1".into(),
                created_at: 1,
                attached_clients: 0,
                window_count: 1,
                harness_session_id: None,
                close_requested_at: None,
            },
        );
        let histories = ["old", "current"]
            .map(|id| DiscoveredSession {
                key: SessionKey {
                    slug: "one".into(),
                    harness: HarnessId::Opencode,
                    session_id: id.into(),
                },
                session: wt_harness::HarnessSession {
                    display_name: id.into(),
                    session_id: id.into(),
                    tmux_session_name: "one-opencode".into(),
                    last_active_ms: None,
                    is_live: true,
                    extras: Default::default(),
                },
            })
            .to_vec();
        assert!(
            current_active(&app, Some(&worktrees), Some(&inventory), Some(&histories)).is_empty()
        );
        inventory
            .harness_session_ids
            .insert("one-opencode".into(), "current".into());
        let active = current_active(&app, Some(&worktrees), Some(&inventory), Some(&histories));
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].key.session_id, "current");
        fixture.close().await.unwrap();
    }

    #[test]
    fn claude_tail_truncation_forgets_the_old_transcripts_time() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session.jsonl");
        std::fs::write(
            &path,
            r#"{"type":"user","timestamp":"2026-01-01T00:00:00Z","message":{"content":"old prompt"}}"#.to_owned() + "\n",
        )
        .unwrap();
        let key = SessionKey {
            slug: "fixture".into(),
            harness: HarnessId::Claude,
            session_id: "session-id".into(),
        };
        let mut cursors = BTreeMap::new();
        let mut tails = Vec::new();
        let cancel = CancellationToken::new();
        let (changed, _, errors) = poll_claude(
            &[(key.clone(), path.clone())],
            &mut cursors,
            &mut tails,
            &cancel,
        );
        assert_eq!(changed, BTreeSet::from([key.clone()]));
        assert!(errors.is_empty());
        assert!(tails[0].latest_ms.is_some());

        std::fs::write(&path, "").unwrap();
        let (changed, _, errors) =
            poll_claude(&[(key.clone(), path)], &mut cursors, &mut tails, &cancel);
        assert_eq!(changed, BTreeSet::from([key]));
        assert!(errors.is_empty());
        assert_eq!(tails[0].latest_ms, None);
    }

    #[test]
    fn only_the_slug_whose_claude_tail_changed_is_rediscovered() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let row = |text: &str| {
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "user", "timestamp": "2026-01-01T00:00:00Z",
                    "message": { "content": text }
                })
            )
        };
        let active = ["busy", "quiet"].map(|slug| {
            let path = temp.path().join(format!("{slug}.jsonl"));
            std::fs::write(&path, row("seed")).unwrap();
            (
                SessionKey {
                    slug: slug.into(),
                    harness: HarnessId::Claude,
                    session_id: format!("{slug}-id"),
                },
                path,
            )
        });
        let mut cursors = BTreeMap::new();
        let mut tails = Vec::new();
        let cancel = CancellationToken::new();
        let (seeded, _, _) = poll_claude(&active, &mut cursors, &mut tails, &cancel);
        assert_eq!(seeded.len(), 2);
        let (idle, still, _) = poll_claude(&active, &mut cursors, &mut tails, &cancel);
        assert!(idle.is_empty() && still.is_empty());

        write!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&active[0].1)
                .unwrap(),
            "{}",
            row("more work")
        )
        .unwrap();
        let (_, moved, errors) = poll_claude(&active, &mut cursors, &mut tails, &cancel);
        assert!(errors.is_empty());
        assert_eq!(
            claude_rediscoveries(moved),
            BTreeSet::from([("busy".to_owned(), HarnessId::Claude)])
        );
        // A row that draws nothing in the tail still moves the transcript:
        // a new title must reach discovery without waiting for the backstop.
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&active[1].1)
                .unwrap(),
            "{}",
            serde_json::json!({ "type": "ai-title", "aiTitle": "Renamed" })
        )
        .unwrap();
        let (shown, moved, _) = poll_claude(&active, &mut cursors, &mut tails, &cancel);
        assert!(shown.is_empty());
        assert_eq!(moved.len(), 1);
    }
}
