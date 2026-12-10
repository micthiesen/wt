use anyhow::Result;
use clap::Args;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::task::JoinSet;
use wt_dev::{DevStatusSnapshot, DevWorktree};
use wt_github::{GithubClient, GithubOptions, MergeQueueEntry};
use wt_harness::ClaudePaths;
use wt_tmux::{TmuxClient, TmuxServer};
use wt_vcs::WorktreeRecord;

use wt_app_core::context::AppContext;

#[derive(Debug, Clone, Args, Default)]
pub struct FleetArgs {
    /// Report only these worktrees, by slug, branch or number (default: every
    /// worktree, plus recently removed ones). The output is still a table or
    /// an array, and an unknown name exits 1.
    #[arg(value_name = "SLUG")]
    pub slugs: Vec<String>,
    /// Print one object per worktree: kind (live, merged, removed), slug,
    /// number, branch, path, base, section, work (state, risk, note, blocked_on,
    /// verify_after_merge, verify_in), watches (id, by, when, then, met_at),
    /// edges, dirty, session, merge_queue, and pr (number,
    /// state, draft, checks, auto_merge, mergeable, merge_state, review_bot {state, unresolved,
    /// stale}, unresolved_threads, unresolved_human_threads). pr is null with
    /// pr_note set when GitHub is unreachable. pr_snapshot_age_seconds is the
    /// age of the events daemon snapshot the PR data came from, or of a newer
    /// shared wt wait read that covers the row's branch; null when GitHub was
    /// read live.
    #[arg(long)]
    pub json: bool,
    /// Read every checkout's Git status now instead of taking a running
    /// host's recent reads where its scanner vouches for them.
    #[arg(long)]
    pub fresh: bool,
}

type Heads = BTreeMap<String, Option<String>>;

/// The worktrees to report and every live worktree's head. Edges name
/// worktrees outside a selection, so their staleness needs all heads. Only
/// the listing: the statuses are read alongside the report's other reads.
async fn select_rows(
    ctx: &AppContext,
    wanted: &[String],
) -> Result<Result<(Vec<WorktreeRecord>, Heads), Vec<String>>> {
    let heads = |records: &mut dyn Iterator<Item = &WorktreeRecord>| {
        records
            .map(|record| (record.target.slug().to_owned(), record.head_sha.clone()))
            .collect::<Heads>()
    };
    let mut records = ctx.repository.inventory(&ctx.cancellation).await?;
    // Issued from the whole listing, before the state is read, so every
    // row carries its number.
    let numbers = wt_ops::commands::resolve::worktree_ids(ctx, &records).await?;
    records.retain(|record| !record.is_main);
    let heads = heads(&mut records.iter());
    if wanted.is_empty() {
        return Ok(Ok((records, heads)));
    }
    // A name is a slug first: a branch another worktree carries under a
    // different slug must not answer for the worktree actually named.
    let slugs = records
        .iter()
        .map(|record| record.target.slug().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    let names = |record: &WorktreeRecord, name: &String| {
        record.target.slug() == name
            || (!slugs.contains(name)
                && (record.target.branch == *name
                    || wt_core::parse_worktree_id(name)
                        .is_some_and(|number| numbers.get(record.target.slug()) == Some(&number))))
    };
    let unknown = wanted
        .iter()
        .filter(|name| !records.iter().any(|record| names(record, name)))
        .cloned()
        .collect::<Vec<_>>();
    if !unknown.is_empty() {
        return Ok(Err(unknown));
    }
    records.retain(|record| wanted.iter().any(|name| names(record, name)));
    Ok(Ok((records, heads)))
}

async fn dev_status(
    ctx: &AppContext,
    rows: &[WorktreeRecord],
) -> (Option<DevStatusSnapshot>, Option<String>) {
    if ctx.config.dev_server.is_none() {
        return (None, Some("dev server is not configured".to_owned()));
    }
    let service = match wt_app_core::dev::service(ctx) {
        Ok(service) => service,
        Err(error) => return (None, Some(error.to_string())),
    };
    let inventory = rows.iter().map(DevWorktree::from).collect::<Vec<_>>();
    match service.status_all(&inventory, &ctx.cancellation).await {
        Ok(snapshot) => (Some(snapshot), None),
        Err(error) => (None, Some(error.to_string())),
    }
}

/// Each row's operation lock, or why it could not be read.
async fn operation_locks(
    ctx: &AppContext,
    rows: &[WorktreeRecord],
) -> BTreeMap<String, (Option<Value>, Option<String>)> {
    let mut tasks = JoinSet::new();
    for row in rows {
        let slug = row.target.slug().to_owned();
        let context = ctx.clone();
        tasks.spawn(async move {
            let lock = wt_ops::commands::diagnostics::operation_lock(&context, &slug).await;
            (slug, lock)
        });
    }
    let mut locks = BTreeMap::new();
    while let Some(Ok((slug, lock))) = tasks.join_next().await {
        locks.insert(
            slug,
            match lock {
                Ok(lock) => (
                    lock.map(|lock| serde_json::to_value(lock).unwrap_or(Value::Null)),
                    None,
                ),
                Err(error) => (None, Some(error.to_string())),
            },
        );
    }
    locks
}

/// `wt status --all --json` spells these keys in snake_case while the stored
/// record nested here is camelCase, and a key read in the wrong spelling is
/// `null`, which means "no gate". Both spellings are present so neither
/// reader is told a gated branch is mergeable.
fn add_snake_case_aliases(work: &mut serde_json::Map<String, Value>) {
    let present = |work: &serde_json::Map<String, Value>, key: &str| {
        work.get(key).filter(|value| !value.is_null()).cloned()
    };
    let steps = present(work, "verifyAfterMerge");
    let stage = steps
        .as_ref()
        .filter(|steps| steps.as_str().is_some_and(|steps| !steps.is_empty()))
        .map(|_| present(work, "verifyIn").unwrap_or_else(|| json!("staging")));
    work.insert(
        "blocked_on".into(),
        present(work, "blockedOn").unwrap_or(Value::Null),
    );
    work.insert("verify_after_merge".into(), steps.unwrap_or(Value::Null));
    work.insert("verify_in".into(), stage.unwrap_or(Value::Null));
}

/// What `wt fleet` reports: one object per worktree, and why a source
/// that failed for all of them did.
struct Fleet {
    reports: Vec<Value>,
    pr_note: Option<String>,
    /// The events daemon snapshot the PR data came from, when it did.
    pr_snapshot: Option<PrSnapshot>,
    session_note: Option<String>,
}

/// What the report says of a snapshot it showed in place of a GitHub read.
#[derive(Clone, Debug)]
pub(super) struct PrSnapshot {
    age_ms: u64,
    /// Not the events daemon's snapshot but a read a wt process just made
    /// and saved: the board's, a wait's or another display command's.
    saved_read: bool,
    /// Branches shown from a newer read than the snapshot's, with its age.
    newer: BTreeMap<String, u64>,
    /// Those of them whose read held the whole merge queue: for these, no
    /// entry means not queued. The snapshot itself never says.
    queue_read: BTreeSet<String>,
    /// Why data older than the board would use was shown.
    pub(super) held: Option<String>,
}

/// PR data for a report that only displays it: the events daemon's
/// snapshot while it covers every branch and is fresh or held back by
/// GitHub's budget (the rule `wt ls` follows), else one batched GitHub read.
pub(super) async fn pull_requests(
    ctx: &AppContext,
    branches: &[String],
) -> (
    Result<wt_github::GithubData, wt_github::GithubError>,
    Option<PrSnapshot>,
) {
    if let Some(shown) = wt_sources::github_events_source::load_for_display(ctx, branches).await {
        let mut snapshot = PrSnapshot {
            age_ms: shown.age_ms,
            saved_read: false,
            newer: BTreeMap::new(),
            queue_read: BTreeSet::new(),
            held: shown.note(),
        };
        let mut data = shown.read.data;
        let now = u64::try_from(now_ms()).unwrap_or(0);
        if let Some((read, started_ms)) = wt_sources::wait_facts::latest_shared_read(ctx).await {
            // A branch the daemon read again on its own is as old as that.
            let clock = tokio::time::Instant::now();
            let daemon_ms = |branch: &str| match shown.read.scoped.get(branch) {
                Some(at) => now.saturating_sub(
                    u64::try_from(clock.saturating_duration_since(*at).as_millis())
                        .unwrap_or(u64::MAX),
                ),
                None => now.saturating_sub(shown.age_ms),
            };
            for branch in overlay_newer(&mut data, branches, daemon_ms, &read, started_ms, now) {
                if read.merge_queue_complete {
                    snapshot.queue_read.insert(branch.clone());
                }
                snapshot
                    .newer
                    .insert(branch, now.saturating_sub(started_ms));
            }
        }
        return (Ok(data), Some(snapshot));
    }
    let now = u64::try_from(now_ms()).unwrap_or(0);
    // What some wt process read within the bound the snapshot itself is
    // fresh for is as good an answer, and costs GitHub nothing.
    if let Some((data, started_ms)) = wt_sources::wait_facts::recent_read(ctx, branches).await {
        let snapshot = PrSnapshot {
            age_ms: now.saturating_sub(started_ms),
            saved_read: true,
            newer: BTreeMap::new(),
            queue_read: BTreeSet::new(),
            held: None,
        };
        return (Ok(data), Some(snapshot));
    }
    let github = GithubClient::new(
        ctx.processes.clone(),
        ctx.config.paths.main_clone.clone(),
        GithubOptions::from_config(&ctx.config, true),
    );
    let fetched = github.fetch_worktrees(branches, &ctx.cancellation).await;
    if let Ok(data) = &fetched {
        wt_sources::wait_facts::record_read(ctx, data, now).await;
    }
    (fetched, None)
}

const GITHUB_OFF: &str = "GitHub is switched off (WT_GITHUB=off)";

/// The fleet's PR data, or why there is none. With GitHub switched off
/// nothing is read from it, not even the events daemon's snapshot, as
/// `wt ls` does.
async fn fleet_pull_requests(
    ctx: &AppContext,
    branches: &[String],
    github_off: bool,
) -> (Result<wt_github::GithubData, String>, Option<PrSnapshot>) {
    if github_off {
        return (Err(GITHUB_OFF.into()), None);
    }
    let (fetched, snapshot) = pull_requests(ctx, branches).await;
    (fetched.map_err(|error| error.to_string()), snapshot)
}

/// The fleet report, or the exit code after saying why there is none.
async fn fleet(ctx: &AppContext, args: &FleetArgs) -> Result<Result<Fleet, i32>> {
    let (records, head_by_slug) = match select_rows(ctx, &args.slugs).await? {
        Ok(selected) => selected,
        Err(unknown) => {
            eprintln!(
                "no such worktree: {}; `wt fleet` lists them",
                unknown.join(", ")
            );
            return Ok(Err(1));
        }
    };
    let selected = !args.slugs.is_empty();
    let branches = records
        .iter()
        .map(|record| record.target.branch.clone())
        .collect::<Vec<_>>();
    let tmux = TmuxClient::new(
        ctx.processes.clone(),
        TmuxServer::named(ctx.config.tmux.socket.clone()).with_cwd(ctx.home.clone()),
    );
    let claude_paths = ClaudePaths::new(ctx.home.clone(), ctx.config.paths.cache_root.clone());
    let registry_dir = claude_paths.sessions_dir();
    let live_slugs = head_by_slug.keys().cloned().collect::<BTreeSet<_>>();
    let (mut state, reports_removed) = ctx
        .database
        .call(move |store| {
            let removed = if selected {
                Vec::new()
            } else {
                store.recently_removed_worktrees(&live_slugs, now_ms())?
            };
            Ok((store.read_wt_state()?, removed))
        })
        .await?;
    // One batched GitHub read for exactly the reported branches. The Git
    // statuses, the Git half of the landings and the other probes do not
    // depend on it or on each other, so none waits behind the slowest.
    let (
        (rows, sources),
        (fetched, pr_snapshot),
        local_landings,
        sessions,
        registry,
        (dev, dev_note),
        locks,
    ) = tokio::join!(
        wt_ops::worktree_facts::display_statuses(ctx, records.clone(), args.fresh),
        fleet_pull_requests(
            ctx,
            &branches,
            std::env::var("WT_GITHUB").as_deref() == Ok("off")
        ),
        super::landing::read_local(ctx, &records, &state),
        // A slot whose pane is dead runs nothing, as the board reads it.
        wt_app_core::session_overrides::list_running_sessions(&tmux, &ctx.cancellation),
        tokio::task::spawn_blocking(move || read_claude_registry(&registry_dir)),
        dev_status(ctx, &records),
        operation_locks(ctx, &records),
    );
    let registry = registry?;
    // This command's own GitHub read, when it succeeded, proves PR landings.
    // A snapshot the budget is holding is shown but recorded nowhere.
    let held = pr_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.held.is_some());
    wt_ops::other_branches::refresh(
        ctx,
        &records,
        &mut state,
        fetched.as_ref().ok().filter(|_| !held),
        wt_ops::other_branches::Ask::Nothing,
    )
    .await;
    let landings =
        super::landing::finish_with(ctx, &state, local_landings, fetched.as_ref().ok()).await;
    let separate_production = ctx.config.branch.separate_production();
    let (prs, queue, queue_complete, pr_note) = match fetched {
        Ok(data) => (
            Some(data.prs),
            Some(data.merge_queue),
            data.merge_queue_complete,
            None,
        ),
        Err(error) => (None, None, false, Some(error)),
    };
    let (live_sessions, session_note) = match sessions {
        Ok(sessions) => (
            Some(
                sessions
                    .into_iter()
                    .map(|session| session.name)
                    .collect::<std::collections::HashSet<_>>(),
            ),
            None,
        ),
        Err(error) => (None, Some(error.to_string())),
    };
    let dev_by_slug = dev
        .as_ref()
        .map(|snapshot| {
            snapshot
                .worktrees
                .iter()
                .map(|row| (row.slug.as_str(), row))
                .collect::<std::collections::HashMap<_, _>>()
        })
        .unwrap_or_default();
    let session_names = live_sessions.as_ref();
    // The live Claude primaries' typed states, from the same classifier the
    // board and the automations read. Each is a discovery of its own
    // checkout, so they run side by side.
    let stored = wt_app_core::harness::read_target_sessions(ctx).await?;
    let mut session_states = primary_session_states(
        &claude_paths,
        rows.iter()
            .map(|row| row.worktree.target.slug().to_owned())
            .zip(rows.iter().map(|row| row.worktree.target.path.clone()))
            .filter(|(slug, _)| session_names.is_some_and(|names| has_live_primary(names, slug)))
            .map(|(slug, path)| {
                let generations = stored
                    .get(&slug)
                    .map(wt_app_core::harness::claude_generations)
                    .unwrap_or_default();
                (slug, path, generations)
            })
            .collect(),
        session_names,
    )
    .await;
    let mut reports = Vec::new();
    let watches = wt_store::stored_watches(&state);
    let clock = super::watch::clock();
    for row in rows {
        let slug = row.worktree.target.slug().to_owned();
        let worktree_state = state
            .get("slugs")
            .and_then(Value::as_object)
            .and_then(|slugs| slugs.get(&slug));
        let mut work = worktree_state
            .and_then(|record| record.get("work"))
            .cloned();
        if let Some(work) = work.as_mut().and_then(Value::as_object_mut) {
            // Attribution is explicitly nullable in the fleet JSON contract,
            // even when legacy durable records omitted the optional field.
            work.entry("by").or_insert(Value::Null);
            let stale = work
                .get("sha")
                .and_then(Value::as_str)
                .zip(row.worktree.head_sha.as_deref())
                .is_some_and(|(old, current)| old != current);
            work.insert("stale".into(), Value::Bool(stale));
            add_snake_case_aliases(work);
        }
        let section = worktree_state
            .and_then(|record| record.get("section"))
            .cloned()
            .unwrap_or(Value::Null);
        let pr = prs
            .as_ref()
            .and_then(|prs| prs.get(&row.worktree.target.branch));
        let alive = session_names.map(|sessions| {
            sessions.iter().any(|name| {
                name == &slug
                    || name.starts_with(&format!("{slug}~"))
                    || name == &format!("{slug}-codex")
                    || name == &format!("{slug}-opencode")
                    || name == &format!("{slug}-pi")
            })
        });
        let claude_activity = registry
            .iter()
            .filter(|entry| {
                entry.cwd == row.worktree.target.path
                    && (entry.name.as_deref() == Some(slug.as_str())
                        || entry.name.as_deref() == Some("primary")
                        || entry.name.is_none())
            })
            .max_by_key(|entry| entry.updated_at);
        let (busy, state_word, pending) = session_fields(session_states.remove(&slug).as_ref());
        let last_activity = claude_activity.and_then(|entry| format_timestamp_ms(entry.updated_at));
        let removal =
            wt_ops::commands::_destroy::removal_display(ctx, &state, &row.worktree.target).await;
        let (operation, operation_note) = locks.get(&slug).cloned().unwrap_or_else(|| {
            (
                None,
                Some("operation lock could not be inspected".to_owned()),
            )
        });
        let dev_row = dev_by_slug.get(slug.as_str());
        let dev_status = dev_row
            .and_then(|row| row.status.as_ref())
            .map(|status| serde_json::to_value(status).unwrap_or(Value::Null));
        let dev_error = dev_row.and_then(|row| row.error.as_deref());
        let edges = state
            .get("edges")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|edge| {
                edge.get("from").and_then(Value::as_str) == Some(&slug)
                    || edge.get("to").and_then(Value::as_str) == Some(&slug)
            })
            .map(|edge| {
                let from = edge.get("from").and_then(Value::as_str).unwrap_or_default();
                let to = edge.get("to").and_then(Value::as_str).unwrap_or_default();
                let from_sha = edge.get("fromSha").and_then(Value::as_str);
                let to_sha = edge.get("toSha").and_then(Value::as_str);
                let stale = from_sha
                    .zip(head_by_slug.get(from).and_then(Option::as_deref))
                    .is_some_and(|(expected, actual)| expected != actual)
                    || to_sha
                        .zip(head_by_slug.get(to).and_then(Option::as_deref))
                        .is_some_and(|(expected, actual)| expected != actual)
                    || from_sha.is_none()
                    || to_sha.is_none();
                let mut edge = edge.clone();
                if let Some(object) = edge.as_object_mut() {
                    object.insert("stale".into(), Value::Bool(stale));
                }
                edge
            })
            .collect::<Vec<_>>();
        let pr_json = pr.map(|pr| json!({
            "number":pr.number,"url":pr.url,"title":pr.title,"state":pr.state,"isDraft":pr.is_draft,
            "draft":pr.is_draft,
            "checks":pr.checks,"failedChecks":pr.failed_checks,
            "auto_merge":pr.auto_merge.is_some(),
            "mergeStateStatus":merge_field(pr.merge_state_status.as_deref(), &pr.state),
            "merge_state":merge_field(pr.merge_state_status.as_deref(), &pr.state),
            "mergeable":merge_field(pr.mergeable.as_deref(), &pr.state),
            "unresolved_threads":pr.unresolved_threads_total,"unresolved_human_threads":pr.unresolved_threads,
            "unresolved_threads_more":pr.unresolved_threads_more,
            "review_bot":pr.review_bot.as_ref().map(|status| json!({"state":status.state,"unresolved":status.unresolved,"stale":status.stale.unwrap_or(false)})),
        }));
        let pr_queue = queue
            .as_ref()
            .and_then(|entries| entries.get(&row.worktree.target.branch))
            .map(queue_json);
        // Why the merge wt armed is no longer queued, where GitHub says.
        let arm = worktree_state.and_then(|record| {
            serde_json::from_value::<wt_core::MergeArm>(record["mergeArm"].clone()).ok()
        });
        let branch = &row.worktree.target.branch;
        let queue_read = queue_complete
            || pr_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.queue_read.contains(branch));
        let queued = pr_queue
            .as_ref()
            .map(|_| true)
            .or(queue_read.then_some(false));
        let queue_removal = pr.and_then(|pr| queue_removal_json(pr, arm.as_ref(), queued));
        let owed = super::owed::derive(
            &state,
            &slug,
            landings
                .get(&slug)
                .copied()
                .unwrap_or(super::landing::RowLanding::known(wt_core::Landing::NONE)),
            clock.now_ms,
        );
        let report = json!({
            "kind":"live", "slug":slug, "id":wt_store::stored_worktree_id(&state, &slug),
            "branch":row.worktree.target.branch,
            "path":row.worktree.target.path, "head":row.worktree.head_sha,
            "base":worktree_state.and_then(|record| record.get("baseBranch")).and_then(Value::as_str).unwrap_or(&ctx.config.branch.base),
            "section":section, "work":work, "edges":edges,
            "other_prs":wt_core::other_prs_json(worktree_state.unwrap_or(&Value::Null)),
            "watches":super::watch::watches_json(&watches, &slug, clock),
            "owes":super::owed::owes_json(&owed.items, clock),
            "owed_phase":super::owed::phase_json(owed.phase),
            "landing":owed.landing.word(),
            "dirty":row.status.as_ref().map(|status| status.dirty),
            "facts":sources.get(&row.worktree.target.path),
            "session":{"alive":alive,"busy":busy,"state":state_word,"pending":pending,"last_activity":last_activity}, "session_note":session_note,
            "operation":operation,"operation_note":operation_note,
            "removing":removal == Some("removing"),"removal":removal,
            "dev":{"status":dev_status,"error":dev_error,"note":dev_note,"slots":dev.as_ref().map(|snapshot| &snapshot.slots)},
            "pr":pr_json, "pr_note":pr_note,"merge_queue":pr_queue,"queue_removal":queue_removal,
            "pr_snapshot_age_seconds":pr_snapshot.as_ref().map(|snapshot| snapshot.newer.get(&row.worktree.target.branch).copied().unwrap_or(snapshot.age_ms) / 1000),
            "inventory_error":row.error
        });
        reports.push(report);
    }
    // A removal that failed after Git let go of its checkout keeps its
    // record; it is listed from that (`wt rm <slug>` finishes it).
    if !selected {
        for removal in wt_ops::commands::_destroy::left_removals(&state, &records) {
            let shown = wt_ops::commands::_destroy::removal_display(ctx, &state, &removal.target())
                .await
                .unwrap_or("failed");
            reports.push(json!({
                "kind": "removal", "slug": removal.key,
                "id":wt_store::last_worktree_id(&state, &removal.key),
                "branch": removal.branch,
                "path": removal.path, "removal": shown, "removing": shown == "removing",
                "removal_error": removal.error, "work": Value::Null, "dirty": Value::Null,
                "session": Value::Null, "pr": Value::Null,
            }));
        }
    }
    for entry in reports_removed {
        let merged = wt_store::is_merged_removal(&entry);
        let mut work = entry.work.as_ref().map(serde_json::to_value).transpose()?;
        if let Some(work) = work.as_mut().and_then(Value::as_object_mut) {
            add_snake_case_aliases(work);
        }
        let verification_owed = wt_store::verification_owed_at_removal(&entry);
        let owed = super::owed::derive_removed(&entry, separate_production, clock.now_ms);
        reports.push(json!({"kind":if merged {"merged"} else {"removed"},"slug":entry.slug,"id":wt_store::last_worktree_id(&state, &entry.slug),"branch":entry.branch,"path":Value::Null,"head":Value::Null,"base":Value::Null,"section":Value::Null,"work":work,"dirty":Value::Null,"session":Value::Null,"session_note":Value::Null,"pr":entry.extra.get("prNumber").filter(|number| !number.is_null()).map(|number| json!({"number":number,"url":entry.extra.get("prUrl"),"title":entry.extra.get("title")})),"pr_note":Value::Null,"archived_at":entry.removed_at,"verify_in":entry.work.as_ref().and_then(|work| work.verify_after_merge.as_ref().map(|_| wt_core::VerifyStage::of_stored(work.verify_in.as_deref()).as_str())),"verify_after_merge":entry.work.as_ref().and_then(|work| work.verify_after_merge.as_deref()),"verification_owed":verification_owed,"owes":super::owed::owes_json(&owed.items, clock),"owed_phase":super::owed::phase_json(owed.phase),"landing":owed.landing.word()}));
    }
    Ok(Ok(Fleet {
        reports,
        pr_note,
        pr_snapshot,
        session_note,
    }))
}

pub async fn run(ctx: &AppContext, args: &FleetArgs) -> Result<i32> {
    let Fleet {
        reports,
        pr_note,
        pr_snapshot,
        session_note,
    } = match fleet(ctx, args).await? {
        Ok(fleet) => fleet,
        Err(code) => return Ok(code),
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else {
        if reports.is_empty() {
            println!("no live worktrees");
        } else {
            let mut table = vec![
                ["ID", "SLUG", "BRANCH", "WORK", "AGENT", "DIRTY", "PR"]
                    .map(str::to_owned)
                    .to_vec(),
            ];
            for row in &reports {
                table.push(vec![
                    row["id"].as_str().unwrap_or_default().to_owned(),
                    row["slug"].as_str().unwrap_or("?").to_owned(),
                    row["branch"].as_str().unwrap_or("?").to_owned(),
                    work_label(row),
                    row["session"]["alive"]
                        .as_bool()
                        .map(|v| if v { "live" } else { "—" })
                        .unwrap_or("unknown")
                        .to_owned(),
                    row["dirty"]
                        .as_bool()
                        .map(|v| if v { "dirty" } else { "clean" })
                        .unwrap_or("unknown")
                        .to_owned(),
                    pr_cell(row),
                ]);
            }
            for line in super::table::lines(&table) {
                println!("{line}");
            }
        }
        // Report failed sources even when no live row carries them.
        if let Some(note) = &pr_note {
            println!("PR data unavailable: {note}");
        }
        match pr_snapshot {
            Some(PrSnapshot {
                held: Some(held), ..
            }) => println!("{held}"),
            Some(PrSnapshot {
                age_ms,
                held: None,
                saved_read: true,
                ..
            }) => println!("PR data from wt's last GitHub read, {}s old", age_ms / 1000),
            Some(PrSnapshot {
                age_ms, held: None, ..
            }) => println!(
                "PR data from the events daemon snapshot, {}s old",
                age_ms / 1000
            ),
            None => {}
        }
        if let Some(note) = &session_note {
            println!("Session data unavailable: {note}");
        }
    }
    Ok(0)
}

/// The human PR column: the row's own pull request, then how many of its
/// other branches hold, or may hold, one with no row (`other_prs` entries
/// that are `open` or `unknown`; the JSON names them). A merge GitHub took
/// out of the queue is said with its reason.
fn pr_cell(row: &Value) -> String {
    let mut own = row["pr"]["number"]
        .as_u64()
        .map_or_else(|| "—".to_owned(), |number| format!("#{number}"));
    if let Some(removal) = row["queue_removal"].as_object() {
        own.push_str(" removed from the merge queue");
        if let Some(reason) = removal["reason"]
            .as_str()
            .filter(|reason| !reason.is_empty())
        {
            own.push_str(&format!(": {reason}"));
        }
    }
    let others = row["other_prs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|other| matches!(other["state"].as_str(), Some("open" | "unknown")))
        .count();
    match others {
        0 => own,
        1 => format!("{own} +1 PR"),
        count => format!("{own} +{count} PRs"),
    }
}

/// The human WORK column. A merge gate overrides the state (`blocked/ready`
/// must never read as mergeable). A landed row stands where what it owes
/// puts it: `due/<state>` or `waiting/<state>` until nothing is left, read
/// from the same `owed_phase` the JSON reports.
fn work_label(row: &Value) -> String {
    if row["removing"] == true {
        return "removing".into();
    }
    if row["removal"] == "failed" {
        return "removal failed".into();
    }
    let work = &row["work"];
    let Some(state) = work["state"].as_str() else {
        return "—".into();
    };
    match row["owed_phase"].as_str() {
        Some(phase @ ("due" | "waiting")) => format!("{phase}/{state}"),
        // Landed with nothing left: its gate held back a merge that happened.
        Some(_) => state.to_owned(),
        None if work["blockedOn"].is_string() => format!("blocked/{state}"),
        None => state.to_owned(),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn format_timestamp_ms(timestamp_ms: i64) -> Option<String> {
    if timestamp_ms <= 0 {
        return None;
    }
    OffsetDateTime::from_unix_timestamp_nanos(timestamp_ms as i128 * 1_000_000)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

fn merge_field(value: Option<&str>, state: &str) -> Option<String> {
    if state != "OPEN" {
        return None;
    }
    value.map(|value| {
        if value == "UNKNOWN" {
            "computing".to_owned()
        } else {
            value.to_ascii_lowercase()
        }
    })
}

/// Show `branches` from `newer`, a GitHub read begun at `newer_ms`, where
/// it covers them and the daemon's snapshot read them earlier
/// (`daemon_ms`): a row must not contradict what a wait just reported from
/// that read. A queue entry is dropped only when the read holds the whole
/// queue. Returns the branches replaced.
fn overlay_newer(
    data: &mut wt_github::GithubData,
    branches: &[String],
    daemon_ms: impl Fn(&str) -> u64,
    newer: &wt_github::GithubData,
    newer_ms: u64,
    now_ms: u64,
) -> Vec<String> {
    let mut replaced = Vec::new();
    // A start in the future is a clock that moved, not a newer answer.
    if newer_ms > now_ms {
        return replaced;
    }
    for branch in branches {
        if !newer.covered_branches.contains(branch) || newer_ms <= daemon_ms(branch) {
            continue;
        }
        match newer.prs.get(branch) {
            Some(pr) => data.prs.insert(branch.clone(), pr.clone()),
            None => data.prs.remove(branch),
        };
        match newer.merge_queue.get(branch) {
            Some(entry) => {
                data.merge_queue.insert(branch.clone(), entry.clone());
            }
            None if newer.merge_queue_complete => {
                data.merge_queue.remove(branch);
            }
            None => {}
        }
        replaced.push(branch.clone());
    }
    replaced
}

/// The row's `queue_removal`, under the rule `wt wait` reports an eviction's
/// reason by.
fn queue_removal_json(
    pr: &wt_github::PullRequest,
    arm: Option<&wt_core::MergeArm>,
    queued: Option<bool>,
) -> Option<Value> {
    wt_sources::wait_facts::queue_removal(pr, arm, queued)?;
    let removal = pr.queue_removal.as_ref()?;
    Some(json!({
        "reason":wt_core::sanitize_terminal_text(removal.reason.trim()),
        "at":i64::try_from(removal.at_ms).ok().and_then(format_timestamp_ms),
    }))
}

fn queue_json(entry: &MergeQueueEntry) -> Value {
    serde_json::to_value(entry).unwrap_or(Value::Null)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeActivity {
    pid: u32,
    cwd: String,
    name: Option<String>,
    updated_at: i64,
}

/// `session.busy`, `session.state` and `session.pending` of a fleet row:
/// the busy predicate, the list state's word (`working`, `awaiting-user`,
/// `pending`, `finished`, `errored`, `starting`, `unknown`,
/// `exited`) and the pending work as typed. All `null` when the state is
/// not known.
fn session_fields(state: Option<&wt_core::SessionState>) -> (Option<bool>, Value, Value) {
    let Some(state) = state else {
        return (None, Value::Null, Value::Null);
    };
    let word = serde_json::to_value(state.list_state())
        .ok()
        .and_then(|value| value.get("state").cloned())
        .unwrap_or(Value::Null);
    let pending = serde_json::to_value(&state.pending).unwrap_or(Value::Null);
    (Some(state.busy()), word, pending)
}

fn has_live_primary(live: &std::collections::HashSet<String>, slug: &str) -> bool {
    live.iter()
        .any(|name| name == slug || name.starts_with(&format!("{slug}~")))
}

/// How many Claude discoveries `wt fleet` runs at once.
const FLEET_DISCOVERY_WORKERS: usize = 8;

/// The typed state of each worktree's live Claude primary (the tmux session
/// named for the slug), as Claude discovery classifies it, by slug. A row
/// whose discovery fails or finds no live primary is absent.
async fn primary_session_states(
    paths: &ClaudePaths,
    rows: Vec<(String, String, std::collections::BTreeMap<String, u32>)>,
    live: Option<&std::collections::HashSet<String>>,
) -> std::collections::HashMap<String, wt_core::SessionState> {
    use futures_util::StreamExt;
    let Some(live) = live else {
        return Default::default();
    };
    let live = std::sync::Arc::new(live.iter().cloned().collect::<Vec<_>>());
    futures_util::stream::iter(rows)
        .map(|(slug, worktree_path, claude_generations)| {
            let harness = wt_harness::ClaudeHarness::new(paths.clone());
            let live = live.clone();
            tokio::task::spawn_blocking(move || {
                let request = wt_harness::DiscoveryRequest {
                    claude_generations,
                    slug: slug.clone(),
                    worktree_path: worktree_path.into(),
                    live_session_id: None,
                };
                let sessions = harness.discover(&request, &live).ok()?;
                let state = sessions
                    .into_iter()
                    .find(|session| session.tmux_session_name == slug && live.contains(&slug))
                    .map(|session| wt_harness::session_state_of(&session.extras))?;
                Some((slug, state))
            })
        })
        .buffer_unordered(FLEET_DISCOVERY_WORKERS)
        .filter_map(|joined| std::future::ready(joined.ok().flatten()))
        .collect()
        .await
}

fn read_claude_registry(directory: &Path) -> Vec<ClaudeActivity> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            if entry
                .path()
                .extension()
                .is_none_or(|extension| extension != "json")
            {
                return None;
            }
            let value: ClaudeActivity =
                serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()?;
            process_is_alive(value.pid).then_some(value)
        })
        .collect()
}

fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: signal zero only checks whether a positive pid exists.
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        result == 0
            || std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How long the session column takes on 40 rows whose idle, hookless
    /// primaries each have a 1 MB transcript to scan, one row at a time and
    /// all at once. A measurement, not a check: run with
    /// `--ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "measurement"]
    async fn fleet_session_states_on_forty_rows() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let paths = ClaudePaths::new(home.clone(), dir.path().join("cache"));
        std::fs::create_dir_all(paths.sessions_dir()).unwrap();
        let line = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "x".repeat(400)}]},
        })
        .to_string();
        let transcript = format!("{line}\n").repeat(1_000_000 / line.len());
        let mut rows = Vec::new();
        for n in 0..40 {
            let slug = format!("row-{n}");
            let path = dir.path().join("w").join(&slug);
            std::fs::create_dir_all(&path).unwrap();
            let id = wt_harness::claude_session_id(&path, None);
            let jsonl = wt_harness::session_jsonl_path(&home, &path, &id);
            std::fs::create_dir_all(jsonl.parent().unwrap()).unwrap();
            std::fs::write(&jsonl, &transcript).unwrap();
            std::fs::write(
                paths.sessions_dir().join(format!("{}.json", 100_000 + n)),
                serde_json::json!({
                    "pid": std::process::id(), "sessionId": id, "cwd": path,
                    "status": "idle", "updatedAt": 1,
                })
                .to_string(),
            )
            .unwrap();
            rows.push((
                slug,
                path.to_string_lossy().into_owned(),
                Default::default(),
            ));
        }
        let live = rows
            .iter()
            .map(|(slug, _, _)| slug.clone())
            .collect::<std::collections::HashSet<_>>();
        // Concurrent first: the first read of each transcript is the cold one.
        let started = std::time::Instant::now();
        let together = primary_session_states(&paths, rows.clone(), Some(&live)).await;
        let concurrent = started.elapsed();
        let started = std::time::Instant::now();
        let mut one_by_one = 0;
        for row in &rows {
            one_by_one += primary_session_states(&paths, vec![row.clone()], Some(&live))
                .await
                .len();
        }
        let sequential = started.elapsed();
        assert_eq!((one_by_one, together.len()), (40, 40));
        println!(
            "40 rows: {FLEET_DISCOVERY_WORKERS} at once {concurrent:?}, then one at a time {sequential:?}"
        );
    }

    #[test]
    fn a_rows_session_says_busy_state_and_pending_from_the_typed_state() {
        use wt_core::session_state::{
            Activity, Pending, PendingUnknown, PendingWork, StateSource, Wake,
        };
        let state = |activity, pending| wt_core::SessionState {
            activity,
            pending,
            attention: Default::default(),
            source: StateSource::Live,
            as_of: None,
        };
        assert_eq!(session_fields(None), (None, Value::Null, Value::Null));
        let (busy, word, pending) = session_fields(Some(&state(Activity::Finished, Pending::NONE)));
        assert_eq!((busy, word), (Some(false), json!("finished")));
        assert_eq!(
            pending,
            json!({"state": "known", "shells": 0, "agents": 0, "monitors": 0})
        );
        // A scheduled wake: its turn is over, yet it is busy and teal.
        let (busy, word, pending) = session_fields(Some(&state(
            Activity::Finished,
            Pending::Known(PendingWork {
                wakes: vec![Wake {
                    next_at: Some(5),
                    recurring: true,
                }],
                ..PendingWork::NONE
            }),
        )));
        assert_eq!((busy, word), (Some(true), json!("pending")));
        assert_eq!(pending["wakes"][0]["recurring"], json!(true));
        // Launched without wt's hooks: may have a wake, so busy.
        let (busy, word, pending) = session_fields(Some(&state(
            Activity::Finished,
            Pending::Unknown {
                why: PendingUnknown::NoHooks,
            },
        )));
        assert_eq!((busy, word), (Some(true), json!("finished")));
        assert_eq!(pending, json!({"state": "unknown", "why": "no-hooks"}));
        let (busy, word, _) = session_fields(Some(&state(
            Activity::AwaitingUser {
                ask: wt_core::session_state::AskKind::Question,
            },
            Pending::NONE,
        )));
        assert_eq!((busy, word), (Some(true), json!("awaiting-user")));
    }

    #[test]
    fn a_removal_is_shown_only_while_nothing_holds_the_merge() {
        let pr = |auto_merge: Value| -> wt_github::PullRequest {
            serde_json::from_value(json!({
                "number": 7, "url": "https://example.invalid/pull/7",
                "headRefName": "b", "baseRefName": "main", "mergeCommitOid": null,
                "title": "T", "isDraft": false, "state": "OPEN",
                "checks": "pass", "failedChecks": [], "review": "none",
                "reviewRequests": 0, "requestedReviewers": [], "suggestedReviewers": [],
                "comments": [], "unresolvedThreads": 0, "unresolvedThreadsTotal": 0,
                "autoMerge": auto_merge,
                "queueRemoval": {"reason": "merge_conflict", "atMs": 2_000},
            }))
            .unwrap()
        };
        let arm: wt_core::MergeArm =
            serde_json::from_value(json!({"pr": 7, "armedAtMs": 1_000, "mechanism": "queue"}))
                .unwrap();
        let evicted = pr(Value::Null);
        assert_eq!(
            queue_removal_json(&evicted, Some(&arm), Some(false)).unwrap()["reason"],
            "merge_conflict"
        );
        // No entry in a read that held part of the queue proves nothing.
        assert_eq!(queue_removal_json(&evicted, Some(&arm), None), None);
        assert_eq!(queue_removal_json(&evicted, Some(&arm), Some(true)), None);
        // A person armed it again on GitHub: wt has no newer arm record,
        // and the removal is still the pull request's latest.
        let rearmed = pr(json!({"enabledAt": "2026-11-27T00:00:00Z", "mergeMethod": "SQUASH"}));
        assert_eq!(queue_removal_json(&rearmed, Some(&arm), Some(false)), None);
    }

    #[test]
    fn a_row_dropped_from_the_merge_queue_says_why() {
        let row = json!({"pr":{"number":7},"queue_removal":{"reason":"merge_conflict","at":null}});
        assert_eq!(
            pr_cell(&row),
            "#7 removed from the merge queue: merge_conflict"
        );
        let silent = json!({"pr":{"number":7},"queue_removal":{"reason":"","at":null}});
        assert_eq!(pr_cell(&silent), "#7 removed from the merge queue");
        assert_eq!(
            pr_cell(&json!({"pr":{"number":7},"queue_removal":null})),
            "#7"
        );
    }

    #[test]
    fn a_newer_read_replaces_what_the_snapshot_shows_of_a_branch() {
        let entry = |branch: &str| {
            serde_json::from_value::<MergeQueueEntry>(json!({
                "headRefName": branch, "position": 3, "state": "QUEUED",
                "enqueuedAt": "2026-11-27T17:00:00Z", "estimatedTimeToMerge": null,
            }))
            .unwrap()
        };
        let snapshot = || {
            let mut data = wt_github::GithubData::default();
            for branch in ["one", "two"] {
                data.merge_queue.insert(branch.into(), entry(branch));
            }
            data
        };
        let branches = ["one".to_owned(), "two".to_owned()];
        // A wait read "one" after the snapshot and found it out of the queue.
        let mut read = wt_github::GithubData {
            merge_queue_complete: true,
            ..Default::default()
        };
        read.covered_branches.insert("one".into());
        let mut data = snapshot();
        let replaced = overlay_newer(&mut data, &branches, |_| 1_000, &read, 2_000, 3_000);
        assert_eq!(replaced, ["one"]);
        assert_eq!(data.merge_queue.keys().collect::<Vec<_>>(), ["two"]);

        // Not when the snapshot is the newer one, the read is from a clock
        // ahead of this one, or it holds only part of the queue.
        let mut data = snapshot();
        assert!(overlay_newer(&mut data, &branches, |_| 2_000, &read, 2_000, 3_000).is_empty());
        assert!(overlay_newer(&mut data, &branches, |_| 1_000, &read, 4_000, 3_000).is_empty());
        read.merge_queue_complete = false;
        assert_eq!(
            overlay_newer(&mut data, &branches, |_| 1_000, &read, 2_000, 3_000),
            ["one"]
        );
        assert_eq!(data.merge_queue.len(), 2);
    }

    #[test]
    fn work_block_answers_in_both_key_spellings() {
        let mut gated =
            json!({"state":"ready","blockedOn":"mobile release","verifyAfterMerge":"1. check"});
        add_snake_case_aliases(gated.as_object_mut().unwrap());
        assert_eq!(gated["blocked_on"], "mobile release");
        assert_eq!(gated["blockedOn"], "mobile release");
        assert_eq!(gated["verify_after_merge"], "1. check");
        // A record written before stages existed comes due in staging.
        assert_eq!(gated["verify_in"], "staging");
        let mut production =
            json!({"state":"ready","verifyAfterMerge":"1. check","verifyIn":"production"});
        add_snake_case_aliases(production.as_object_mut().unwrap());
        assert_eq!(production["verify_in"], "production");
        let mut plain = json!({"state":"working"});
        add_snake_case_aliases(plain.as_object_mut().unwrap());
        for key in ["blocked_on", "verify_after_merge", "verify_in"] {
            assert!(plain.as_object().unwrap().contains_key(key), "{key}");
            assert!(plain[key].is_null(), "{key}");
        }
    }

    /// The report shows PRs from the events daemon's snapshot while that is
    /// fresh and covers the branches, and says how old it is; only otherwise
    /// does it read GitHub.
    #[tokio::test]
    async fn pr_data_comes_from_a_fresh_events_snapshot_with_its_age() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let mut ctx = fixture.ctx.clone();
        let mut config = (*ctx.config).clone();
        config.github.events = Some(Default::default());
        ctx.config = std::sync::Arc::new(config);
        let events = ctx.config.paths.cache_root.join("events");
        fs::create_dir_all(&events).unwrap();
        let write_paced = |age_ms: i64, next_in_ms: i64, remaining: u64| {
            let written = now_ms() - age_ms;
            let snapshot = json!({
                "updatedAt": written, "fetchStartedAtMs": written - 1_000,
                "nextFetchAtMs": now_ms() + next_in_ms,
                "rateLimit": {"limit": 5000, "remaining": remaining, "cost": 5,
                    "resetAtMs": now_ms() + 30 * 60_000},
                "branches": ["feature/a", "feature/b"],
                "prs": {"feature/a": {
                    "number": 7, "url": "https://github.com/acme/app/pull/7",
                    "headRefName": "feature/a", "baseRefName": "main", "title": "A",
                    "isDraft": false, "state": "OPEN", "checks": "pass", "failedChecks": [],
                    "review": "none", "reviewRequests": 0, "requestedReviewers": [],
                    "suggestedReviewers": [], "autoMerge": null, "comments": [],
                    "unresolvedThreads": 0, "unresolvedThreadsTotal": 0,
                    "mergedAt": null, "closedAt": null
                }},
                "mergeQueue": {},
                "writerSha": wt_app_core::build_info::build_id(),
                // wt_events::SNAPSHOT_SCHEMA, bound to its writer.
                "schema": 1,
                "schemaWriterSha": wt_app_core::build_info::build_id(),
                "repository": wt_ops::events::repository_identity(&ctx.config),
            });
            fs::write(events.join("github.json"), snapshot.to_string()).unwrap();
        };
        // A daemon on its ordinary floor planned its next read long ago.
        let write = |age_ms: i64| write_paced(age_ms, 9_000 - age_ms, 4_000);
        write(12_000);
        // Switched off, even a fresh snapshot is not read, and nothing asks `gh`.
        let (read, shown) = fleet_pull_requests(&ctx, &["feature/a".into()], true).await;
        assert_eq!(
            (read.unwrap_err().as_str(), shown.is_none()),
            (GITHUB_OFF, true)
        );
        let (read, shown) = pull_requests(&ctx, &["feature/a".into()]).await;
        assert_eq!(read.unwrap().prs["feature/a"].number, 7);
        let shown = shown.unwrap();
        assert!(matches!(shown.age_ms, 12_000..14_000), "{shown:?}");
        assert_eq!(shown.held, None);
        // A branch the snapshot does not cover, or a snapshot gone stale,
        // is a live read with no age. `gh` has nothing to answer here.
        let (_, shown) = pull_requests(&ctx, &["feature/new".into()]).await;
        assert!(shown.is_none());
        write(10 * 60_000);
        let (_, shown) = pull_requests(&ctx, &["feature/a".into()]).await;
        assert!(shown.is_none());
        // The same age while the daemon's budget holds its next read, or
        // once that read is overdue with only the reserve left, is shown
        // with the reason instead of spending the budget on a table.
        write_paced(10 * 60_000, 4 * 60_000, 1_400);
        let (read, shown) = pull_requests(&ctx, &["feature/a".into()]).await;
        assert_eq!(read.unwrap().prs["feature/a"].number, 7);
        assert_eq!(
            shown.unwrap().held.as_deref(),
            Some("GitHub reads are paced, using data 10 min old")
        );
        write_paced(10 * 60_000, -5 * 60_000, 900);
        let (_, shown) = pull_requests(&ctx, &["feature/a".into()]).await;
        assert_eq!(
            shown.unwrap().held.as_deref(),
            Some("GitHub budget low, using data 10 min old")
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn named_rows_are_selected_before_any_status_is_read() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let (rows, heads) = select_rows(&fixture.ctx, &["one".into()])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target.slug(), "one");
        // Edges to unselected worktrees still need their heads.
        assert!(heads.contains_key("two"), "{heads:?}");
        let by_branch = select_rows(&fixture.ctx, &[rows[0].target.branch.clone()])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_branch.0.len(), 1);
        let number = wt_ops::commands::resolve::Inventory::read(&fixture.ctx)
            .await
            .unwrap()
            .number("one")
            .unwrap();
        let (by_number, _) = select_rows(&fixture.ctx, &[number.to_string()])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_number[0].target.slug(), "one");
        let (all, _) = select_rows(&fixture.ctx, &[]).await.unwrap().unwrap();
        assert!(all.len() >= 2 && all.iter().all(|row| !row.is_main));
        assert_eq!(
            select_rows(&fixture.ctx, &["one".into(), "absent".into()])
                .await
                .unwrap()
                .unwrap_err(),
            vec!["absent".to_owned()]
        );
        assert_eq!(
            run(
                &fixture.ctx,
                &FleetArgs {
                    slugs: vec!["absent".into()],
                    json: true,
                    fresh: false,
                }
            )
            .await
            .unwrap(),
            1
        );
        fixture.close().await.unwrap();
    }

    #[test]
    fn the_pr_column_counts_other_prs_that_are_open_or_unanswered() {
        let other =
            |state: &str| json!({"branch": "b", "number": null, "state": state, "draft": false});
        assert_eq!(
            pr_cell(&json!({"pr": {"number": 7}, "other_prs": []})),
            "#7"
        );
        assert_eq!(pr_cell(&json!({"pr": null})), "—");
        assert_eq!(
            pr_cell(&json!({"pr": {"number": 7}, "other_prs": [other("open"), other("merged")]})),
            "#7 +1 PR"
        );
        assert_eq!(
            pr_cell(&json!({"pr": null, "other_prs": [
                other("open"), other("unknown"), other("closed"), other("none")
            ]})),
            "— +2 PRs"
        );
    }

    #[test]
    fn work_column_never_shows_a_gated_or_owing_row_as_plain_state() {
        let row = |work: Value, phase: Value| json!({"work":work,"owed_phase":phase});
        let ready = json!({"state":"ready"});
        assert_eq!(work_label(&row(ready.clone(), Value::Null)), "ready");
        let gated = json!({"state":"ready","blockedOn":"mobile release"});
        assert_eq!(
            work_label(&row(gated.clone(), Value::Null)),
            "blocked/ready"
        );
        // Landed: the phase says where the row stands, and a gate is moot.
        assert_eq!(work_label(&row(ready.clone(), json!("due"))), "due/ready");
        assert_eq!(
            work_label(&row(ready.clone(), json!("waiting"))),
            "waiting/ready"
        );
        assert_eq!(work_label(&row(gated, json!("done"))), "ready");
        assert_eq!(work_label(&row(ready, json!("done"))), "ready");
        assert_eq!(work_label(&json!({"work":null})), "—");
    }

    #[tokio::test]
    async fn every_row_reports_what_it_owes_and_its_phase() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let git = |args: Vec<String>| async move {
            let output = wt_ops::commands::resolve::run_git(ctx, &ctx.cwd, args)
                .await
                .unwrap();
            assert!(output.status.success());
            output.stdout_text().trim().to_owned()
        };
        // Land "one" where Git alone proves it: its commit is on the base
        // branch the origin advertises.
        let origin = fixture._root.path().join("origin.git");
        let origin = origin.to_str().unwrap().to_owned();
        git(vec!["init".into(), "--bare".into(), origin.clone()]).await;
        git(vec!["remote".into(), "add".into(), "origin".into(), origin]).await;
        let anchor = git(vec!["rev-parse".into(), "HEAD".into()]).await;
        std::fs::write(ctx.cwd.join("work.txt"), "landed work\n").unwrap();
        git(vec!["add".into(), "work.txt".into()]).await;
        git(vec!["commit".into(), "-m".into(), "feature work".into()]).await;
        git(vec![
            "push".into(),
            "origin".into(),
            "HEAD:refs/heads/main".into(),
        ])
        .await;
        let clock = super::super::watch::clock();
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                // Asserted now: a fixed date would be overdue two days on.
                let owing = wt_core::WorkStatusRecord::new(
                    wt_core::WorkState::Ready,
                    time::OffsetDateTime::now_utc()
                        .format(&time::format_description::well_known::Rfc3339)?,
                )
                .with_check(wt_core::VerifyStage::Staging, "1. open the page");
                let stored: wt_store::WorkStatusRecord =
                    serde_json::from_value(serde_json::to_value(&owing)?)?;
                store.set_slug_work_status("one", Some(&stored))?;
                store
                    .add_watch(
                        wt_store::NewWatch {
                            slug: "one".into(),
                            by: "one".into(),
                            utc_offset_minutes: 0,
                            when: vec![wt_core::watch::parse("production", clock).unwrap()],
                            then: wt_core::watch::WatchActions {
                                wake: Some("retire the flag".into()),
                                ..Default::default()
                            },
                            before_release: true,
                        },
                        clock.now_ms,
                    )?
                    .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        let args = FleetArgs {
            slugs: vec!["one".into(), "two".into()],
            json: true,
            fresh: false,
        };
        let reports = fleet(ctx, &args).await.unwrap().unwrap().reports;
        let report = |slug: &str| {
            reports
                .iter()
                .find(|row| row["slug"] == slug)
                .unwrap_or_else(|| panic!("{slug} is reported"))
        };
        let one = report("one");
        assert!(one["id"].as_str().is_some_and(|id| id.len() == 2), "{one}");
        assert_eq!(one["landing"], "landed");
        assert_eq!(one["owed_phase"], "due");
        let owes = one["owes"].as_array().unwrap();
        assert_eq!(owes.len(), 2, "{owes:?}");
        // Every item has every key, whatever its kind.
        for item in owes {
            let mut keys = item
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            keys.sort();
            assert_eq!(
                keys,
                [
                    "before_release",
                    "due_at",
                    "id",
                    "kind",
                    "overdue",
                    "stage",
                    "state",
                    "what",
                    "when"
                ]
            );
        }
        assert_eq!(
            owes[0],
            json!({
                "id": null, "kind": "check", "state": "due", "stage": "staging",
                "when": "due in staging", "what": "1. open the page",
                "before_release": false, "overdue": false, "due_at": null,
            })
        );
        assert_eq!(owes[1]["kind"], "step");
        assert_eq!(owes[1]["state"], "waiting");
        assert_eq!(owes[1]["stage"], "production");
        assert_eq!(owes[1]["what"], "retire the flag");
        assert_eq!(owes[1]["before_release"], true);
        assert!(owes[1]["id"].is_string());
        // The legacy keys still mirror the first check.
        assert_eq!(one["work"]["verify_in"], "staging");
        // A row that owes nothing reports an empty list. Its GitHub read
        // failed here, so its landing is unknown and it has no phase.
        let two = report("two");
        assert_eq!(two["owes"], json!([]));
        assert_eq!(two["landing"], "unknown");
        assert!(two["owed_phase"].is_null());
        fixture.close().await.unwrap();
    }
}
