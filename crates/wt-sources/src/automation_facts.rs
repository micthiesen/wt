//! Join host-local source snapshots into the pure automation evaluator input.

use std::collections::{BTreeMap, BTreeSet};
use wt_ops::lifecycle_ops::LifecycleFacts;

use anyhow::{Context, Result};
use serde_json::Value;
use time::OffsetDateTime;
use wt_automations::{
    ActionAudience, ActionTraits, AutomationConflict, AutomationEvalContext, AutomationFire,
    AutomationPr, AutomationRow, AutomationStack, BranchTip, PauseSnapshot, StackParent, evaluate,
    fire_identity,
};
use wt_config::{ActionKind, ActionTarget, AutomationDef};
use wt_core::{ChainMember, WorkStatusRecord, build_stack_index};
use wt_github::{GithubData, PrChecks, PrReview};
use wt_platform::lock::FileLock;
use wt_runtime::Confirmed;
use wt_vcs::{WorktreeRecord, WorktreeSnapshot};

use crate::{
    local_source::Metadata,
    session_activity::SessionActivitySnapshot,
    session_source::{SessionDiscoveries, SessionInventory},
};
use wt_app_core::{automation_engine::RequirementState, context::AppContext};

#[derive(Clone, Debug, Default)]
pub struct PreparedAutomationFacts {
    pub rows: Vec<AutomationRow>,
    pub context: AutomationEvalContext,
    pub requirements: BTreeMap<String, RequirementState>,
    pub quiescence: BTreeMap<String, wt_app_core::automation_engine::WorktreeQuiescence>,
    pub activity: wt_app_core::automation_engine::RuntimeActivity,
    /// Successful live tips to persist only after a branch-advanced action starts.
    pub initial_branch_tips: BTreeMap<String, String>,
    /// Pull requests first seen, by slug: what was said on them by now is
    /// not news.
    pub comments_seen: BTreeMap<String, wt_store::CommentsSeen>,
    pub state_ready: bool,
    /// The global pause holds everything (`PauseSnapshot::global`).
    pub globally_paused: bool,
    /// The global pause holds anything, for the queue report.
    pub pause_active: bool,
    /// The PR facts above came from this process's confirmed, fresh GitHub
    /// leaf. Without this witness, absent row PR values remain unknown.
    pub github_fresh: bool,
    /// Exact branch set covered by that GitHub read.
    pub github_covered_branches: BTreeSet<String>,
    /// What watches may ask of each live worktree. An unknown answer is
    /// `None`, never `false`.
    pub watch_rows: BTreeMap<String, wt_core::watch::RowFacts>,
    /// The fleet's own pull requests by number, from the fresh GitHub read.
    pub watch_prs: BTreeMap<u64, wt_core::watch::PrFacts>,
    /// Each live worktree's branch, for a check's `{{branch}}`.
    pub branches: BTreeMap<String, String>,
}

/// GitHub evidence older than this cannot prove a merge or drive a fire.
pub const GITHUB_FRESH_WITHIN: std::time::Duration = std::time::Duration::from_secs(90);

/// Confirmed GitHub data recent enough for automation decisions. Restored,
/// failed-first or stale data is never evidence.
pub fn fresh_github(github: Option<Confirmed<GithubData>>) -> Option<Confirmed<GithubData>> {
    github.filter(|github| github.fresh_within(GITHUB_FRESH_WITHIN))
}

/// What confirmed GitHub evidence still proves once it is no longer fresh:
/// a merge is final, so a merged pull request stays one, with its number,
/// head and merge time. Everything else it says may have changed since and
/// is left out, and no branch counts as read: an absent pull request is
/// not an answer.
pub fn settled_only(data: &GithubData) -> GithubData {
    GithubData {
        prs: data
            .prs
            .iter()
            .filter(|(_, pr)| pr.state == "MERGED")
            .map(|(branch, pr)| (branch.clone(), pr.clone()))
            .collect(),
        observed_at_ms: data.observed_at_ms,
        ..GithubData::default()
    }
}

/// Facts that drive actions come only from confirmed leaves: data this
/// process fetched live, never restored cache or optimistic projections.
pub struct AutomationInputs<'a> {
    pub git: Option<&'a Confirmed<Vec<WorktreeSnapshot>>>,
    pub metadata: Option<&'a Confirmed<Metadata>>,
    /// Both the Git and metadata lanes report Ready (not mid-refresh or failed).
    pub lanes_ready: bool,
    /// Already filtered by `fresh_github`.
    pub github: Option<&'a Confirmed<GithubData>>,
    /// Confirmed evidence of any age reduced by [`settled_only`], read
    /// when `github` is absent.
    pub settled: Option<&'a Confirmed<GithubData>>,
    pub discoveries: Option<&'a Confirmed<SessionDiscoveries>>,
    pub inventory: Option<&'a Confirmed<SessionInventory>>,
    pub activity: Option<&'a SessionActivitySnapshot>,
    pub last_edit_at_ms: &'a BTreeMap<String, i64>,
    pub rules: &'a [AutomationDef],
    pub lifecycle: &'a BTreeMap<String, LifecycleFacts>,
}

#[derive(Default)]
pub struct PreparedLifecycleFacts {
    pub rows: BTreeMap<String, LifecycleFacts>,
    pub errors: BTreeMap<String, String>,
    /// A live lifecycle operation owns some evidence; retry once it settles.
    pub deferred: bool,
}

pub async fn lifecycle_facts(
    ctx: &AppContext,
    git: Option<&Confirmed<Vec<WorktreeSnapshot>>>,
    metadata: Option<&Confirmed<Metadata>>,
    github: Option<&Confirmed<GithubData>>,
    rules: &[AutomationDef],
) -> Result<PreparedLifecycleFacts> {
    let required = rules.iter().any(|rule| {
        matches!(
            rule.on,
            wt_config::AutomationTrigger::WtMerged
                | wt_config::AutomationTrigger::StackParentMerged
                | wt_config::AutomationTrigger::StatusVerificationDue
                | wt_config::AutomationTrigger::StatusVerificationOverdue
                | wt_config::AutomationTrigger::WtCreated
        )
    });
    let (Some(snapshots), Some(metadata)) = (git, metadata) else {
        return Ok(PreparedLifecycleFacts::default());
    };
    let state = &**metadata;
    // Without such a rule, only the worktrees a pending watch depends on
    // are worth the Git calls.
    let watched = wt_ops::lifecycle_ops::watch_wants(state);
    // wt wakes the session of a worktree whose owed check came due, with or
    // without a rule: that takes the row's landing.
    let checked = wt_ops::lifecycle_ops::check_wants(state);
    if !required && watched.is_empty() && checked.is_empty() {
        return Ok(PreparedLifecycleFacts::default());
    }
    let mut result = PreparedLifecycleFacts::default();
    let mut rows = Vec::new();
    for snapshot in snapshots.iter().filter(|snapshot| {
        let slug = snapshot.worktree.target.slug();
        !snapshot.worktree.is_main
            && (required || watched.contains_key(slug) || checked.contains_key(slug))
    }) {
        let slug = snapshot.worktree.target.slug();
        // An accepted removal owns this checkout; its files may disappear at
        // any moment. A retired target contributes no facts and no error.
        if removal_recorded(state, &snapshot.worktree) || checkout_missing(&snapshot.worktree).await
        {
            continue;
        }
        match wt_ops::commands::diagnostics::operation_lock(ctx, slug).await {
            Ok(Some(_)) => result.deferred = true,
            Ok(None) => rows.push(snapshot.worktree.clone()),
            Err(error) => {
                result.errors.insert(
                    slug.to_owned(),
                    format!("inspect lifecycle operation: {error:#}"),
                );
            }
        }
    }
    let paths: BTreeMap<String, WorktreeRecord> = rows
        .iter()
        .map(|row| (row.target.slug().to_owned(), row.clone()))
        .collect();
    let plans = wt_ops::lifecycle_ops::plan_automation_facts(ctx, rows, state, github)
        .await
        .context("prepare automation lifecycle evidence")?;
    let mut fresh_state = None;
    for (slug, error) in plans.row_errors {
        // An operation can start after the initial probe. Its changing checkout
        // contributes no facts, but an expected race is not a failed Git install.
        if let Ok(Some(_)) = wt_ops::commands::diagnostics::operation_lock(ctx, &slug).await {
            result.deferred = true;
            continue;
        }
        // A removal accepted or completed during the pass retires the target.
        if let Some(row) = paths.get(&slug) {
            if checkout_missing(row).await {
                continue;
            }
            if fresh_state.is_none() {
                fresh_state = ctx
                    .database
                    .call(|store| Ok(store.read_wt_state()?))
                    .await
                    .ok();
            }
            if fresh_state
                .as_ref()
                .is_some_and(|state| removal_recorded(state, row))
            {
                continue;
            }
        }
        result.errors.insert(slug, error);
    }
    result.rows = plans.rows;
    Ok(result)
}

/// An accepted removal of this exact checkout. A reused key at another path
/// is a different checkout.
fn removal_recorded(state: &Value, row: &WorktreeRecord) -> bool {
    state["removals"][wt_core::worktree_target_key(&row.target)]["path"].as_str()
        == Some(row.target.path.as_str())
}

/// Only a confirmed absence counts; an unreadable path stays a live row.
async fn checkout_missing(row: &WorktreeRecord) -> bool {
    matches!(tokio::fs::try_exists(&row.target.path).await, Ok(false))
}

pub async fn prepare(
    ctx: &AppContext,
    input: AutomationInputs<'_>,
) -> Result<PreparedAutomationFacts> {
    let now_ms = epoch_ms();
    let Some(git) = input.git else {
        return Ok(PreparedAutomationFacts::default());
    };
    let Some(metadata) = input.metadata else {
        return Ok(PreparedAutomationFacts::default());
    };
    let state = &**metadata;
    // A failed, stale or restored GitHub source is never allowed to prove a
    // PR merge.
    let github_fresh = input.github.is_some();
    let github_covered_branches = input
        .github
        .map(|github| github.covered_branches.clone())
        .unwrap_or_default();
    let empty = GithubData::default();
    let github = input
        .github
        .or(input.settled)
        .map_or(&empty, |github| &**github);
    let records = git
        .iter()
        .map(|snapshot| snapshot.worktree.clone())
        .collect::<Vec<_>>();
    let members = records
        .iter()
        .filter(|row| !row.is_main && !row.target.branch.is_empty())
        .map(|row| {
            ChainMember::new(
                row.target.slug(),
                row.target.branch.clone(),
                state["slugs"][row.target.slug()]["baseBranch"]
                    .as_str()
                    .map(str::to_owned),
            )
        })
        .collect::<Vec<_>>();
    let stacks = build_stack_index(&members, &ctx.config.branch.base);
    let mut rows = Vec::with_capacity(records.len());
    let mut watch_rows = BTreeMap::new();
    let head_askers = wt_core::watch::head_askers(&wt_store::stored_watches(state));
    let tells_comments = input
        .rules
        .iter()
        .any(|rule| rule.on == wt_config::AutomationTrigger::PrCommented);
    let mut comments_seen = BTreeMap::new();
    let mut quiescence = BTreeMap::new();
    let global_pause = wt_store::stored_global_pause(state);
    let mut paused_slugs = BTreeSet::new();
    for (slug, record) in state["slugs"].as_object().into_iter().flatten() {
        if record["automationsPaused"] == true {
            paused_slugs.insert(slug.clone());
        }
    }
    for removed in state["removed"].as_array().into_iter().flatten() {
        if removed["automationsPaused"] == true
            && let Some(slug) = removed["slug"].as_str()
        {
            paused_slugs.insert(slug.to_owned());
        }
    }
    let paused_stack_ids = state["pausedStacks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    for record in records.iter().filter(|record| !record.is_main) {
        let slug = record.target.slug().to_owned();
        let branch = record.target.branch.clone();
        let stack_entry = stacks.by_branch.get(&branch);
        let stack = stack_entry.and_then(|entry| {
            let layout = stacks.layouts.get(entry.layout_index)?;
            let parent = entry.node.parent_branch.as_ref().map(|branch| StackParent {
                branch: branch.clone(),
                slug: members
                    .iter()
                    .find(|member| member.branch == *branch)
                    .map(|member| member.slug.clone()),
            });
            Some(AutomationStack {
                id: layout.stack_id.clone(),
                parent,
            })
        });
        if stack
            .as_ref()
            .is_some_and(|stack| paused_stack_ids.contains(&stack.id))
        {
            paused_slugs.insert(slug.clone());
        }
        let stored = &state["slugs"][&slug];
        let work = serde_json::from_value::<WorkStatusRecord>(stored["work"].clone()).ok();
        // Evidence that is not fresh carries merges alone, and a merge
        // proves only the work it merged: the pull request's head must be
        // this checkout's, unless the lifecycle evidence shows the landing
        // itself. Commits and a new pull request made since that read are
        // not the work the old one merged.
        let landed = input
            .lifecycle
            .get(&slug)
            .is_some_and(|lifecycle| lifecycle.local_merged == Some(true));
        let known_pr = github.prs.get(&branch).filter(|pr| {
            github_fresh
                || landed
                || (pr.head_ref_oid.is_some() && pr.head_ref_oid == record.head_sha)
        });
        let comments =
            if tells_comments && github_fresh && github_covered_branches.contains(&branch) {
                let seen = wt_store::stored_comments_seen(state, &slug);
                let mut comments = new_comments(&branch, seen, known_pr);
                if let Some(look) = comments.look.take() {
                    comments_seen.insert(slug.clone(), look);
                }
                comments
            } else {
                NewComments::default()
            };
        let pr = known_pr.map(|pr| AutomationPr {
            number: pr.number,
            id: pr.id.clone(),
            state: pr.state.clone(),
            base: pr.base_ref_name.clone(),
            head_sha: pr.head_ref_oid.clone(),
            is_draft: pr.is_draft,
            checks_failed: pr.checks == PrChecks::Fail,
            failed_checks: pr.failed_checks.clone(),
            review_bot_unresolved: pr.review_bot.as_ref().map_or(0, |bot| bot.unresolved),
            changes_requested: pr.review == PrReview::ChangesRequested,
            auto_merge: pr.auto_merge.is_some(),
            // A missing entry proves nothing unless the read held the
            // whole queue.
            merge_queued: if github.merge_queue.contains_key(&branch) {
                Some(true)
            } else {
                github.merge_queue_complete.then_some(false)
            },
            merged_at_ms: pr.merged_at.as_deref().and_then(wt_core::parse_iso_millis),
        });
        // GitHub says `UNKNOWN` for a while after a push to either branch.
        let conflict = known_pr.and_then(|pr| {
            let conflicted = match pr.mergeable.as_deref()? {
                "CONFLICTING" => true,
                "MERGEABLE" => false,
                _ => return None,
            };
            Some(AutomationConflict {
                base: pr.base_ref_name.clone(),
                conflicted,
            })
        });
        let issue_override = stored["issueId"].as_str();
        let issue_id = wt_app_core::issue_identity::resolve(&slug, issue_override);
        let github_issue = stored["githubIssue"].as_u64();
        // A row with no landing evidence yet has no deploy answer either,
        // which a probed stage must not read as "no probe".
        let probed = |stage| ctx.config.environments.get(stage).is_some();
        let gathered = input.lifecycle.get(&slug).copied().map(|mut lifecycle| {
            lifecycle.deploys = lifecycle.deploys.for_probes(probed);
            lifecycle
        });
        let lifecycle = gathered.unwrap_or_default();
        let clean_candidate = lifecycle.clean_candidate;
        let local_merged = lifecycle.local_merged;
        let in_production = lifecycle.in_production;
        let deploys = lifecycle.deploys.for_probes(probed);
        let locked = match FileLock::try_acquire(
            &ctx.config.paths.lock_dir,
            &slug,
            "automation probe",
        )
        .await
        {
            Ok(Some(lock)) => {
                drop(lock);
                record.locked
            }
            Ok(None) => true,
            Err(error) => {
                tracing::warn!(slug, %error, "cannot probe worktree lock for automation");
                true
            }
        };
        let session_holds = session_holds(input.discoveries, input.inventory, &slug);
        let action_running = action_running(input.inventory, &slug);
        watch_rows.insert(
            slug.clone(),
            watch_row(WatchRowInput {
                created_at: stored["createdAt"].as_str(),
                work: work.as_ref(),
                pr: known_pr,
                // GitHub read this branch just now: no PR is an answer.
                pr_read: github_fresh && github_covered_branches.contains(&branch),
                queue: github.merge_queue.get(&branch),
                queue_complete: github.merge_queue_complete,
                merge_arm: serde_json::from_value(stored["mergeArm"].clone()).ok(),
                read_before_push: head_askers.contains(&slug)
                    && read_before_push(ctx, record, known_pr).await,
                now_ms,
                lifecycle: gathered,
                separate_production: ctx.config.branch.separate_production(),
            }),
        );
        let row = AutomationRow {
            slug: slug.clone(),
            branch: branch.clone(),
            removing: state["removals"]
                .get(wt_core::worktree_target_key(&record.target))
                .is_some(),
            busy: locked,
            created_at: stored["createdAt"].as_str().map(str::to_owned),
            unfiled: stored["unfiled"] == true
                && stored["section"].as_str().is_none_or(str::is_empty),
            local_merged,
            gone: None,
            in_production,
            deploys,
            clean_candidate,
            merge_arm: serde_json::from_value(stored["mergeArm"].clone()).ok(),
            pr,
            said: comments.said,
            changes_sent: comments.changes_sent,
            conflict,
            work,
            github_issue,
            issue_id,
            stack,
        };
        let last_edit_at_ms = input
            .last_edit_at_ms
            .get(&slug)
            .copied()
            .into_iter()
            .chain(latest_session_activity_ms(input.activity, &slug))
            .max();
        quiescence.insert(
            slug.clone(),
            wt_app_core::automation_engine::WorktreeQuiescence {
                locked,
                action_running,
                session_busy: session_holds.quiet.is_some(),
                session_hold: session_holds.quiet,
                input_hold: session_holds.input,
                restack_hold: session_holds.restack,
                last_edit_at_ms,
            },
        );
        rows.push(row);
    }
    let branch_tips = branch_tips(ctx, state, input.rules).await?;
    let active_slug_set = rows
        .iter()
        .map(|row| row.slug.as_str())
        .collect::<BTreeSet<_>>();
    let busy_sessions = busy_sessions(input.discoveries, &active_slug_set);
    let headless_running = headless_running(input.inventory, &active_slug_set);
    let actions = ctx
        .config
        .actions
        .iter()
        .map(|definition| {
            let audience = if definition.kind == ActionKind::Claude {
                match definition.target {
                    ActionTarget::Session => ActionAudience::Session,
                    ActionTarget::Manager => ActionAudience::Manager,
                    _ => ActionAudience::None,
                }
            } else {
                ActionAudience::None
            };
            (
                definition.id.clone(),
                ActionTraits {
                    shell: definition.kind == ActionKind::Shell,
                    external: definition.external,
                    audience,
                    retry_on_failure: definition.retry_on_failure,
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut actions = actions;
    if ctx.config.manager.organize_new {
        // wt's own prompt to the manager: by this the engine sends it like
        // any manager prompt, one at a time and held by no worktree.
        actions.insert(
            wt_automations::ORGANIZE_RUN.to_owned(),
            ActionTraits {
                audience: ActionAudience::Manager,
                ..ActionTraits::default()
            },
        );
    }
    let check_settle_seconds = wt_config::verification_due_settle_seconds(&ctx.config.environments);
    let unmet_requirements = unmet_requirements(
        &ctx.config.automations,
        &ctx.config.actions,
        ctx.config.issue_tracker.as_ref(),
        &rows,
        github_fresh,
        &github_covered_branches,
    );
    let row_vars = rows
        .iter()
        .filter_map(|row| {
            let rule = ctx.config.actions.iter().find(|action| action.external);
            rule.map(|definition| {
                let base = row
                    .stack
                    .as_ref()
                    .and_then(|stack| stack.parent.as_ref())
                    .map(|parent| parent.branch.as_str())
                    .unwrap_or(&ctx.config.branch.base);
                let branch = row.branch.as_str();
                let path = records
                    .iter()
                    .find(|record| record.target.slug() == row.slug)
                    .map(|record| record.target.path.clone())
                    .unwrap_or_default();
                let vars = BTreeMap::from([
                    ("base".into(), base.to_owned()),
                    ("base_branch".into(), base.to_owned()),
                    ("branch".into(), branch.to_owned()),
                    ("slug".into(), row.slug.clone()),
                    ("cwd".into(), path),
                    ("issue_id".into(), row.issue_id.clone().unwrap_or_default()),
                    ("skill_prefix".into(), primary_skill_prefix(ctx)),
                    (
                        "pr".into(),
                        row.pr
                            .as_ref()
                            .map_or_else(String::new, |pr| pr.number.to_string()),
                    ),
                ]);
                let _ = definition;
                (row.slug.clone(), vars)
            })
        })
        .collect();
    let mut context = AutomationEvalContext {
        github_fresh,
        github_read_at_ms: None,
        now_ms,
        local_day: OffsetDateTime::now_utc().date().to_string(),
        base_branch: ctx.config.branch.base.clone(),
        separate_production: ctx.config.branch.separate_production(),
        reviewers_enabled: ctx.config.github.reviewers,
        actions,
        pauses: PauseSnapshot {
            slugs: paused_slugs,
            stack_ids: paused_stack_ids,
            ..PauseSnapshot::default()
        },
        branch_tips: branch_tips.tips,
        row_vars,
        mcp_events: wt_automations::pending_mcp_events(
            &ctx.config.automations,
            &ctx.config.mcp_servers,
            state,
        ),
        guides: rows
            .iter()
            .filter_map(|row| {
                let url = state["slugs"][&row.slug]["guide"]["url"].as_str()?;
                Some(wt_automations::GuideOwner {
                    slug: row.slug.clone(),
                    url: url.to_owned(),
                })
            })
            .collect(),
        // Set on every pass from the stored watches and routines.
        watches: Vec::new(),
        routines: Vec::new(),
        check_settle_seconds,
        unmet_requirements,
        organize_new: ctx.config.manager.organize_new,
        // Set on every pass from the stored mirror.
        provided_due: Vec::new(),
        provided_unlisted: BTreeSet::new(),
    };
    context.pauses.apply_global(&global_pause, now_ms);
    context.local_day = OffsetDateTime::now_utc().date().to_string();
    let fires = evaluate(&ctx.config.automations, &rows, &context);
    let requirements = fires
        .iter()
        .map(|fire| {
            let result = requirement_state(
                &ctx.config.actions,
                ctx.config.issue_tracker.as_ref(),
                fire,
                &rows,
                github_fresh,
                &github_covered_branches,
            );
            (fire_identity(fire), result)
        })
        .collect();
    let globally_paused = context.pauses.global;
    let pause_active = global_pause.active(now_ms);
    let initial_branch_tips = branch_tips.newly_observed;
    Ok(PreparedAutomationFacts {
        rows,
        context,
        requirements,
        quiescence,
        activity: wt_app_core::automation_engine::RuntimeActivity {
            headless_running,
            busy_sessions,
        },
        initial_branch_tips,
        comments_seen,
        state_ready: input.lanes_ready,
        globally_paused,
        pause_active,
        github_fresh,
        github_covered_branches,
        watch_rows,
        watch_prs: if github_fresh {
            github
                .prs
                .values()
                .map(|pr| {
                    (
                        pr.number,
                        wt_ops::watch_probe::pr_facts(&pr.state, pr.merge_commit_oid.clone()),
                    )
                })
                .collect()
        } else {
            BTreeMap::new()
        },
        branches: records
            .iter()
            .filter(|record| !record.is_main)
            .map(|record| {
                (
                    record.target.slug().to_owned(),
                    record.target.branch.clone(),
                )
            })
            .collect(),
    })
}

pub(crate) struct WatchRowInput<'a> {
    pub created_at: Option<&'a str>,
    pub work: Option<&'a WorkStatusRecord>,
    pub pr: Option<&'a wt_github::PullRequest>,
    pub pr_read: bool,
    /// The branch's merge-queue entry, and whether the read that looked for
    /// it held the whole queue.
    pub queue: Option<&'a wt_github::MergeQueueEntry>,
    pub queue_complete: bool,
    pub merge_arm: Option<wt_core::MergeArm>,
    /// The read of `pr` is from before the branch's last push
    /// ([`read_before_push`]), or, for a wait, of a draft from before the
    /// wait began: either way it says nothing of the head's checks now.
    pub read_before_push: bool,
    pub now_ms: i64,
    /// `None` when no landing evidence was gathered for the row.
    pub lifecycle: Option<LifecycleFacts>,
    pub separate_production: bool,
}

/// Whether `pr` was read before the branch was last pushed: its head is one
/// `origin/<branch>` has since moved on from in this clone. Checks and a
/// review on that head say nothing of the head that replaced it, which
/// GitHub may not have started on. Git is asked only when the pull
/// request's head is not the checkout's.
pub(crate) async fn read_before_push(
    ctx: &AppContext,
    record: &WorktreeRecord,
    pr: Option<&wt_github::PullRequest>,
) -> bool {
    let Some(seen) = pr
        .filter(|pr| pr.state == "OPEN")
        .and_then(|pr| pr.head_ref_oid.as_deref())
        .filter(|oid| !oid.is_empty())
    else {
        return false;
    };
    if record.head_sha.as_deref() == Some(seen) || record.target.branch.is_empty() {
        return false;
    }
    let path = std::path::Path::new(&record.target.path);
    wt_vcs::origin_moved_past(&record.target.branch, seen, |args| async move {
        let output = wt_ops::commands::resolve::run_git(ctx, path, args)
            .await
            .ok()?;
        Some(wt_vcs::GitRead {
            code: output.status.code(),
            stdout: output.stdout_text(),
        })
    })
    .await
}

#[derive(Default)]
struct NewComments {
    said: Vec<wt_automations::Said>,
    /// See `AutomationRow::changes_sent`.
    changes_sent: bool,
    /// The record to write: this look is the first at the pull request.
    look: Option<wt_store::CommentsSeen>,
}

/// What was said on the pull request of `branch` since `seen`. What is there
/// at the first look is old, unless wt knew the branch before the pull
/// request was opened.
fn new_comments(
    branch: &str,
    seen: Option<wt_store::CommentsSeen>,
    pr: Option<&wt_github::PullRequest>,
) -> NewComments {
    let seen = seen.filter(|seen| seen.branch == branch);
    let look = |pr, from: String| wt_store::CommentsSeen {
        branch: branch.to_owned(),
        pr,
        after: from.clone(),
        from,
    };
    let Some(pr) = pr else {
        return NewComments {
            look: seen.is_none().then(|| look(0, String::new())),
            ..NewComments::default()
        };
    };
    // Data from a build that did not read them says nothing.
    let Some(remarks) = &pr.remarks else {
        return NewComments::default();
    };
    let (seen, first) = match seen {
        Some(seen) if seen.pr == pr.number => (seen, false),
        Some(seen) if seen.pr < pr.number => (look(pr.number, String::new()), true),
        _ => {
            let latest = remarks.last().map(|remark| remark.at.clone());
            (look(pr.number, latest.unwrap_or_default()), true)
        }
    };
    NewComments {
        said: remarks
            .iter()
            .filter(|remark| remark.at > seen.after)
            .map(|remark| wt_automations::Said {
                id: remark.id.clone(),
                by: remark.author.clone(),
                at: remark.at.clone(),
            })
            .collect(),
        changes_sent: remarks
            .iter()
            .any(|remark| remark.changes_requested && remark.at > seen.from),
        look: first.then_some(seen),
    }
}

/// One live worktree as watches see it, from the same landing the
/// automations use. "Yes" needs proof; "no" needs both the local evidence
/// and a fresh GitHub read of the branch, and is otherwise unknown.
pub(crate) fn watch_row(input: WatchRowInput<'_>) -> wt_core::watch::RowFacts {
    let open = input.pr.filter(|pr| pr.state == "OPEN");
    // What the read says of the head: nothing, once that head was replaced.
    let head = open.filter(|_| !input.read_before_push);
    let evicted = match (open, &input.merge_arm) {
        (Some(_), _)
            if input
                .queue
                .is_some_and(|entry| entry.state == wt_github::MergeQueueState::Unmergeable) =>
        {
            Some(true)
        }
        (Some(pr), Some(arm)) => wt_automations::merge_dropped(
            arm,
            pr.number,
            pr.auto_merge.is_some(),
            input
                .queue
                .map(|_| true)
                .or(input.queue_complete.then_some(false)),
            input.now_ms,
        ),
        _ => Some(false),
    };
    // A merge is final: a merged pull request in confirmed evidence is one
    // at any age, whether or not this pass read its branch.
    let pr_merged = input.pr.is_some_and(|pr| pr.state == "MERGED");
    let lifecycle = input.lifecycle.unwrap_or_default();
    let base = lifecycle.local_merged == Some(true) || pr_merged;
    let landing = wt_core::Landing::new(base, lifecycle.in_production, input.separate_production)
        .with_deploys(lifecycle.deploys);
    let can_deny = input.lifecycle.is_some() && input.pr_read;
    let answer = |holds: bool| holds.then_some(true).or(can_deny.then_some(false));
    // Without landing evidence the deploy proof is missing too.
    let reached = |stage| input.lifecycle.and_then(|_| answer(landing.reached(stage)));
    wt_core::watch::RowFacts {
        exists: true,
        incarnation: input.created_at.map(str::to_owned),
        merged: answer(base),
        staging: reached(wt_core::VerifyStage::Staging),
        production: reached(wt_core::VerifyStage::Production),
        ready: Some(input.work.is_some_and(|work| {
            work.state == wt_core::WorkState::Ready && !wt_automations::status_is_gated(work)
        })),
        green: input
            .pr_read
            .then(|| head.is_some_and(|pr| pr.checks == PrChecks::Pass)),
        verified: Some(
            input
                .work
                .is_some_and(|work| work.state == wt_core::WorkState::Verified),
        ),
        closed: input
            .pr_read
            .then(|| input.pr.is_some_and(|pr| pr.state == "CLOSED")),
        settled: input
            .pr_read
            .then(|| head.is_some_and(|pr| matches!(pr.checks, PrChecks::Pass | PrChecks::Fail))),
        // A verdict on an older head is not a review of this one.
        reviewed: input.pr_read.then(|| {
            head.and_then(|pr| pr.review_bot.as_ref())
                .is_some_and(|bot| {
                    matches!(bot.state.as_str(), "clean" | "unresolved") && bot.stale != Some(true)
                })
        }),
        evicted: input.pr_read.then_some(evicted).flatten(),
        commented: input
            .pr_read
            .then(|| match open.map(|pr| pr.remarks.as_deref()) {
                Some(None) => None,
                Some(Some(remarks)) => Some(
                    remarks
                        .last()
                        .and_then(|remark| wt_core::parse_iso_millis(&remark.at)),
                ),
                None => Some(None),
            })
            .flatten(),
    }
}

fn latest_session_activity_ms(
    snapshot: Option<&SessionActivitySnapshot>,
    slug: &str,
) -> Option<i64> {
    let snapshot = snapshot?;
    snapshot
        .events
        .iter()
        .filter(|event| event.slug == slug)
        .map(|event| event.timestamp_ms)
        .chain(
            snapshot
                .tails
                .iter()
                .filter(|tail| tail.key.slug == slug)
                .filter_map(|tail| tail.latest_ms),
        )
        .max()
}

/// Decide the requirements of queued fires the last preparation did not
/// cover, without repeating its lifecycle Git and GitHub probes.
pub fn refresh_requirements(
    ctx: &AppContext,
    facts: &mut PreparedAutomationFacts,
    queued: &[AutomationFire],
) {
    let mut fires = evaluate(&ctx.config.automations, &facts.rows, &facts.context);
    // A queued fire the evaluation no longer produces (its worktree was
    // removed after a merge, or is busy being removed) still needs a decision,
    // or it would wait for one forever.
    let current = fires.iter().map(fire_identity).collect::<BTreeSet<_>>();
    fires.extend(
        queued
            .iter()
            .filter(|fire| !current.contains(&fire_identity(fire)))
            .cloned(),
    );
    facts.requirements = fires
        .iter()
        .map(|fire| {
            (
                fire_identity(fire),
                requirement_state(
                    &ctx.config.actions,
                    ctx.config.issue_tracker.as_ref(),
                    fire,
                    &facts.rows,
                    facts.github_fresh,
                    &facts.github_covered_branches,
                ),
            )
        })
        .collect();
}

/// Session facts come only from confirmed discoveries and inventory. Until
/// both are live (e.g. right after a restart that restored last session
/// states), every slug is busy so nothing is injected twice.
pub fn refresh_sessions(
    facts: &mut PreparedAutomationFacts,
    discoveries: Option<&Confirmed<SessionDiscoveries>>,
    inventory: Option<&Confirmed<SessionInventory>>,
) {
    for row in &facts.rows {
        let quiescence = facts.quiescence.entry(row.slug.clone()).or_default();
        let holds = session_holds(discoveries, inventory, &row.slug);
        quiescence.session_busy = holds.quiet.is_some();
        quiescence.session_hold = holds.quiet;
        quiescence.input_hold = holds.input;
        quiescence.restack_hold = holds.restack;
        quiescence.action_running = action_running(inventory, &row.slug);
    }
    let active_slugs = facts
        .rows
        .iter()
        .map(|row| row.slug.as_str())
        .collect::<BTreeSet<_>>();
    facts.activity.busy_sessions = busy_sessions(discoveries, &active_slugs);
    facts.activity.headless_running = headless_running(inventory, &active_slugs);
}

/// A prompt delivered into a session keeps its slot while the session's
/// turn is open (`SessionState::turn_open`), so agent turns stay within
/// the heavy budget. A finished turn frees it, even with a loop, a wake or
/// background work pending: those may never end, and the next prompt into
/// that session is taken.
fn session_working(discovered: &crate::session_source::DiscoveredSession) -> bool {
    discovered.session.is_live
        && wt_harness::session_state_of(&discovered.session.extras).turn_open()
}

/// Unknown session state keeps every delivery slot occupied.
fn busy_sessions(
    discoveries: Option<&Confirmed<SessionDiscoveries>>,
    active: &BTreeSet<&str>,
) -> BTreeSet<String> {
    let relevant = |slug: &str| active.contains(slug) || slug == "manager";
    match discoveries {
        Some(discoveries) => discoveries
            .iter()
            .filter(|discovered| session_working(discovered))
            .map(|discovered| discovered.key.slug.clone())
            .filter(|slug| relevant(slug))
            .collect(),
        None => active
            .iter()
            .map(|slug| (*slug).to_owned())
            .chain(std::iter::once("manager".to_owned()))
            .collect(),
    }
}

/// Unknown tmux inventory keeps every headless slot occupied.
fn headless_running(
    inventory: Option<&Confirmed<SessionInventory>>,
    active: &BTreeSet<&str>,
) -> BTreeSet<String> {
    match inventory {
        Some(inventory) => inventory.kinds.action.clone(),
        None => active.iter().map(|slug| (*slug).to_owned()).collect(),
    }
}

fn action_running(inventory: Option<&Confirmed<SessionInventory>>, slug: &str) -> bool {
    inventory.is_none_or(|inventory| inventory.kinds.action.contains(slug))
}

pub fn refresh_quiescence_edits(
    facts: &mut PreparedAutomationFacts,
    edits: &BTreeMap<String, i64>,
    activity: Option<&SessionActivitySnapshot>,
) {
    for (slug, state) in &mut facts.quiescence {
        state.last_edit_at_ms = edits
            .get(slug)
            .copied()
            .into_iter()
            .chain(latest_session_activity_ms(activity, slug))
            .max();
    }
}

struct BranchTipFacts {
    tips: BTreeMap<String, BranchTip>,
    newly_observed: BTreeMap<String, String>,
}

async fn branch_tips(
    ctx: &AppContext,
    state: &Value,
    rules: &[AutomationDef],
) -> Result<BranchTipFacts> {
    let watched = rules
        .iter()
        .filter(|rule| rule.on == wt_config::AutomationTrigger::BranchAdvanced)
        .filter_map(|rule| rule.branch.as_deref())
        .collect::<BTreeSet<_>>();
    let mut tips = BTreeMap::new();
    let mut newly_observed = BTreeMap::new();
    for branch in watched {
        let output = wt_ops::commands::resolve::run_git(
            ctx,
            &ctx.config.paths.main_clone,
            [
                "rev-parse",
                "--verify",
                &format!("refs/remotes/origin/{branch}"),
            ],
        )
        .await?;
        if !output.status.success() {
            continue;
        }
        let now = output.stdout_text().trim().to_owned();
        if now.is_empty() {
            continue;
        }
        let seen = state["branchTips"][branch].as_str().map(str::to_owned);
        if seen.is_none() {
            newly_observed.insert(branch.to_owned(), now.clone());
        }
        tips.insert(branch.to_owned(), BranchTip { now, seen });
    }
    // A stage's deployed ref is watched like a branch: its watermark is kept
    // with the branch tips, under the ref's name.
    let stages = [
        wt_core::VerifyStage::Staging,
        wt_core::VerifyStage::Production,
    ]
    .into_iter()
    .filter(|stage| {
        rules.iter().any(|rule| {
            rule.on == wt_config::AutomationTrigger::StageDeployed && rule.stage == Some(*stage)
        })
    });
    for stage in stages {
        let Some(now) = wt_ops::deploys::deployed_oid(ctx, stage, &ctx.cancellation).await else {
            continue;
        };
        let deployed_ref = stage.deployed_ref();
        let seen = state["branchTips"][&deployed_ref]
            .as_str()
            .map(str::to_owned);
        if seen.is_none() {
            newly_observed.insert(deployed_ref.clone(), now.clone());
        }
        tips.insert(deployed_ref, BranchTip { now, seen });
    }
    Ok(BranchTipFacts {
        tips,
        newly_observed,
    })
}

fn requirement_state(
    actions: &[wt_config::ActionDef],
    issue_tracker: Option<&wt_config::IssueTrackerConfig>,
    fire: &AutomationFire,
    rows: &[AutomationRow],
    github_confirmed: bool,
    github_covered_branches: &BTreeSet<String>,
) -> RequirementState {
    // Builtins are validated by configuration and own their safety checks at
    // execution. They are not configurable actions and must not consume their
    // fire as a permanent skip just because no [[actions]] entry exists.
    if fire.rule.run.starts_with("builtin:") {
        return RequirementState::Ready;
    }
    let Some(definition) = actions.iter().find(|action| action.id == fire.rule.run) else {
        return RequirementState::FrozenUnmet(format!(
            "action {:?} is not configured",
            fire.rule.run
        ));
    };
    // A branch advance, and an MCP event no worktree owns, target the fleet,
    // not a worktree row; dispatch runs them against an empty row, so judge
    // their requirements the same way.
    if fire.branch_range.is_some()
        || (fire.mcp_event.is_some() && fire.slug == wt_automations::FLEET_SLUG)
    {
        return match wt_actions::evaluate_requirements(
            &definition.requires,
            &wt_actions::ActionRow::default(),
        ) {
            Some(reason) => RequirementState::FrozenUnmet(reason),
            None => RequirementState::Ready,
        };
    }
    let Some(row) = rows.iter().find(|row| row.slug == fire.slug) else {
        return if let Some(vars) = &fire.frozen_vars {
            // Dispatch trusts the frozen variables, so a PR requirement needs
            // the PR number captured before the worktree went away.
            let needs_pr = definition.requires.iter().any(|tag| {
                matches!(
                    tag,
                    wt_config::RequireTag::Pr | wt_config::RequireTag::PrReady
                )
            });
            if needs_pr && vars.get("pr").is_none_or(String::is_empty) {
                RequirementState::FrozenUnmet("no PR was observed before removal".into())
            } else {
                RequirementState::Ready
            }
        } else {
            RequirementState::FrozenUnmet("worktree is no longer available".into())
        };
    };
    let (unmet, pr_unknown) = row_requirements(
        definition,
        issue_tracker,
        row,
        github_confirmed,
        github_covered_branches,
    );
    match unmet {
        Some(_) if pr_unknown => RequirementState::Waiting,
        Some(reason) if fire.frozen_vars.is_some() => RequirementState::FrozenUnmet(reason),
        Some(_) => RequirementState::Waiting,
        None => RequirementState::Ready,
    }
}

/// The (action, slug) pairs where a configured `status.verification_due`
/// rule's action refuses the row: there the rule does not own the delivery
/// and wt's own wake for a due check prompts the session instead. A PR
/// GitHub has not confirmed yet is not a refusal.
fn unmet_requirements(
    automations: &[wt_config::AutomationDef],
    actions: &[wt_config::ActionDef],
    issue_tracker: Option<&wt_config::IssueTrackerConfig>,
    rows: &[AutomationRow],
    github_fresh: bool,
    github_covered_branches: &BTreeSet<String>,
) -> BTreeSet<(String, String)> {
    automations
        .iter()
        .filter(|rule| rule.on == wt_config::AutomationTrigger::StatusVerificationDue)
        .filter_map(|rule| {
            actions
                .iter()
                .find(|action| action.id == rule.run && !action.requires.is_empty())
        })
        .flat_map(|definition| {
            rows.iter().filter_map(|row| {
                let (unmet, pr_unknown) = row_requirements(
                    definition,
                    issue_tracker,
                    row,
                    github_fresh,
                    github_covered_branches,
                );
                (unmet.is_some() && !pr_unknown).then(|| (definition.id.clone(), row.slug.clone()))
            })
        })
        .collect()
}

/// Why the row does not meet the action's `requires`, if it does not, and
/// whether that is only because GitHub has not confirmed the row's PR yet.
fn row_requirements(
    definition: &wt_config::ActionDef,
    issue_tracker: Option<&wt_config::IssueTrackerConfig>,
    row: &AutomationRow,
    github_confirmed: bool,
    github_covered_branches: &BTreeSet<String>,
) -> (Option<String>, bool) {
    let action_row = wt_actions::ActionRow {
        slug: row.slug.clone(),
        issue_id: row.issue_id.clone(),
        issue_prefix: issue_tracker.and_then(|issue| issue.prefix.clone()),
        pr: match (
            github_confirmed && github_covered_branches.contains(&row.branch),
            row.pr.as_ref(),
        ) {
            (false, _) => wt_actions::ActionPrObservation::Unknown,
            (true, None) => wt_actions::ActionPrObservation::ConfirmedAbsent,
            (true, Some(pr)) => wt_actions::ActionPrObservation::Present(wt_actions::ActionPr {
                state: pr.state.clone(),
                is_draft: pr.is_draft,
            }),
        },
        pr_number: row.pr.as_ref().map(|pr| pr.number.to_string()),
    };
    // GitHub not yet confirming this row says nothing about its PR, so a
    // PR requirement waits for the next fetch instead of skipping the fire.
    let pr_unknown = matches!(action_row.pr, wt_actions::ActionPrObservation::Unknown)
        && definition.requires.iter().any(|tag| {
            matches!(
                tag,
                wt_config::RequireTag::Pr | wt_config::RequireTag::PrReady
            )
        });
    (
        wt_actions::evaluate_requirements(&definition.requires, &action_row),
        pr_unknown,
    )
}

/// What a slug's live sessions hold: the automations that need them quiet
/// (`SessionState::automation_hold`) and the ones that only type into them
/// (`SessionState::input_hold`), with the first holding session's reason.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SessionHolds {
    quiet: Option<wt_core::session_state::AutomationHold>,
    input: Option<wt_core::session_state::AutomationHold>,
    restack: Option<wt_core::session_state::AutomationHold>,
}

/// Quiescence requires confirmed discoveries and inventory (judge E1):
/// restored or not-yet-fetched session state, or a live slot no discovery
/// has read, holds both kinds as unknown.
fn session_holds(
    discoveries: Option<&Confirmed<SessionDiscoveries>>,
    inventory: Option<&Confirmed<SessionInventory>>,
    slug: &str,
) -> SessionHolds {
    let unknown = Some(wt_core::session_state::AutomationHold {
        reason: wt_core::session_state::KeptReason::Unknown,
        unresolved: true,
    });
    let (Some(discoveries), Some(inventory)) = (discoveries, inventory) else {
        return SessionHolds {
            quiet: unknown,
            input: unknown,
            restack: unknown,
        };
    };
    let has_live = {
        inventory.kinds.claude.iter().any(|slot| slot.slug == slug)
            || inventory.kinds.opencode.contains(slug)
    };
    if !has_live {
        return SessionHolds::default();
    }
    let mut observed = false;
    let mut holds = SessionHolds::default();
    for discovered in discoveries
        .iter()
        .filter(|item| item.key.slug == slug && item.session.is_live)
    {
        observed = true;
        let state = wt_harness::session_state_of(&discovered.session.extras);
        holds.quiet = holds.quiet.or(state.automation_hold());
        holds.input = holds.input.or(state.input_hold());
        holds.restack = holds.restack.or(state.restack_hold());
    }
    if observed {
        holds
    } else {
        SessionHolds {
            quiet: unknown,
            input: unknown,
            restack: unknown,
        }
    }
}

fn primary_skill_prefix(ctx: &AppContext) -> String {
    match ctx.config.harness.primary {
        wt_config::HarnessId::Claude => "/".into(),
        wt_config::HarnessId::Opencode => "@".into(),
    }
}

fn epoch_ms() -> i64 {
    i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_source::{DiscoveredSession, SessionKey, SessionKinds};
    use wt_app_core::test_support::git;
    use wt_core::Domain;
    use wt_runtime::{
        Persistence, RefreshPolicy, SourceSnapshot, SourceSpec, TaskScope, leaf_channel,
    };

    fn pr_with(number: u64, remarks: serde_json::Value) -> wt_github::PullRequest {
        serde_json::from_value(serde_json::json!({
            "number": number, "url": "u", "headRefName": "feature/one", "headRefOid": "a",
            "baseRefName": "main", "title": "A PR", "isDraft": false, "state": "OPEN",
            "checks": "pass", "failedChecks": [], "review": "pending", "reviewRequests": 0,
            "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "remarks": remarks,
            "requestedReviewers": [], "comments": [], "unresolvedThreads": 0,
            "unresolvedThreadsTotal": 0,
        }))
        .unwrap()
    }

    /// `new_comments` as one pass after another sees it, with the record it
    /// writes on a first look kept, and moved on as a delivery does.
    #[test]
    fn only_what_is_said_after_the_first_look_is_new_however_late_it_is_seen() {
        let remark =
            |id: &str, at: &str| serde_json::json!({"id": id, "author": "alice", "at": at});
        let old = remark("old", "2027-01-01T00:00:00Z");
        let later = remark("later", "2027-01-03T00:00:00Z");
        let look = |seen: &mut Option<wt_store::CommentsSeen>,
                    pr: Option<&wt_github::PullRequest>| {
            let NewComments { said, look, .. } = new_comments("feature/one", seen.clone(), pr);
            if look.is_some() {
                *seen = look;
            }
            said.into_iter().map(|said| said.id).collect::<Vec<_>>()
        };
        let none: [&str; 0] = [];

        // First sight of a pull request that has been talked about.
        let mut seen = None;
        let first = pr_with(7, serde_json::json!([old]));
        assert_eq!(look(&mut seen, Some(&first)), none);
        assert_eq!(look(&mut seen, Some(&first)), none);
        // Said while nothing ran: new to whichever pass sees it, until told.
        let both = pr_with(7, serde_json::json!([old, later]));
        assert_eq!(look(&mut seen, Some(&both)), ["later"]);
        assert_eq!(look(&mut seen, Some(&both)), ["later"]);
        seen.as_mut().unwrap().after = "2027-01-03T00:00:00Z".into();
        assert_eq!(look(&mut seen, Some(&both)), none);

        // Data that says nothing of comments is not a first look.
        let mut seen = None;
        assert_eq!(
            look(&mut seen, Some(&pr_with(7, serde_json::Value::Null))),
            none
        );
        assert_eq!(seen, None);

        // A branch wt knew before its pull request: everything on it is new,
        // and likewise on the next pull request of the branch.
        assert_eq!(look(&mut seen, None), none);
        assert_eq!(look(&mut seen, Some(&first)), ["old"]);
        assert_eq!(look(&mut seen, Some(&first)), ["old"]);
        assert_eq!(
            look(&mut seen, Some(&pr_with(8, serde_json::json!([later])))),
            ["later"]
        );
        // Back to an older one: what is there was there before.
        assert_eq!(look(&mut seen, Some(&both)), none);
        // The worktree was on another branch, with an older pull request.
        let mut seen = Some(wt_store::CommentsSeen {
            branch: "feature/two".into(),
            pr: 3,
            ..Default::default()
        });
        assert_eq!(look(&mut seen, Some(&both)), none);
        // No comments yet at the first look.
        let mut seen = None;
        assert_eq!(
            look(&mut seen, Some(&pr_with(7, serde_json::json!([])))),
            none
        );
        assert_eq!(look(&mut seen, Some(&first)), ["old"]);
    }

    /// Before the comment is sent and long after, through every push; but one
    /// that was old at the first look was never sent.
    #[test]
    fn a_change_request_counts_as_sent_only_if_it_came_after_the_first_look() {
        let asked = serde_json::json!([{
            "id": "PRR", "author": "alice", "at": "2027-01-02T00:00:00Z", "changesRequested": true,
        }]);
        let pr = pr_with(7, asked);
        let first = new_comments("feature/one", None, Some(&pr));
        assert!(!first.changes_sent);
        let mut seen = wt_store::CommentsSeen {
            branch: "feature/one".into(),
            pr: 7,
            from: "2027-01-01T00:00:00Z".into(),
            after: "2027-01-01T00:00:00Z".into(),
        };
        assert!(new_comments("feature/one", Some(seen.clone()), Some(&pr)).changes_sent);
        seen.after = "2027-01-02T00:00:00Z".into();
        let told = new_comments("feature/one", Some(seen), Some(&pr));
        assert!(told.changes_sent && told.said.is_empty());
    }

    /// In a real clone: a read holding the head a push replaced, by new
    /// commits or by a rewritten branch, is from before that push.
    #[tokio::test]
    async fn a_read_of_the_head_a_push_replaced_is_from_before_the_push() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        fixture.add_empty_origin().await;
        let one = || async {
            ctx.repository
                .inventory(&ctx.cancellation)
                .await
                .unwrap()
                .into_iter()
                .find(|record| record.target.slug() == "one")
                .unwrap()
        };
        let path = std::path::PathBuf::from(&one().await.target.path);
        let at = |args: &[&str]| wt_app_core::test_support::git_at(&path, args);
        let push = || at(&["push", "-f", "origin", "HEAD:refs/heads/feature/one"]);
        let commit = |args: &[&str]| {
            at(&[&["commit", "--allow-empty"], args].concat());
            at(&["rev-parse", "HEAD"])
        };
        let read = |state: &str, head: &str| {
            serde_json::from_value::<wt_github::PullRequest>(serde_json::json!({
                "number": 7, "url": "https://github.com/o/r/pull/7",
                "headRefName": "feature/one", "headRefOid": head, "baseRefName": "main",
                "title": "A PR", "isDraft": false, "state": state, "checks": "pass",
                "failedChecks": [], "review": "pending", "reviewRequests": 0,
                "requestedReviewers": [], "comments": [], "unresolvedThreads": 0,
                "unresolvedThreadsTotal": 0, "reviewBot": null, "autoMerge": null,
            }))
            .unwrap()
        };
        let before = |state: &'static str, head: String| async move {
            read_before_push(ctx, &one().await, Some(&read(state, &head))).await
        };

        let first = commit(&["-m", "first"]);
        push();
        assert!(!before("OPEN", first.clone()).await);
        // Committed and not pushed: the read's head is still origin's.
        let second = commit(&["-m", "second"]);
        assert!(!before("OPEN", first.clone()).await);
        push();
        assert!(before("OPEN", first.clone()).await);
        assert!(!before("OPEN", second.clone()).await);
        // A rewritten branch leaves the head it replaced behind too.
        let third = commit(&["--amend", "-m", "third"]);
        push();
        assert!(before("OPEN", second.clone()).await);
        assert!(!before("OPEN", third).await);
        // A head this clone never had is origin ahead of it, and a pull
        // request that is not open has no head to wait on.
        assert!(!before("OPEN", "f".repeat(40)).await);
        assert!(!before("MERGED", second).await);
        assert!(!read_before_push(ctx, &one().await, None).await);
        fixture.close().await.unwrap();
    }

    #[test]
    fn a_rows_pull_request_says_whether_it_settled_was_reviewed_or_was_evicted() {
        const ARMED: i64 = 1_000_000;
        let pr = |state: &str, checks: &str, bot: serde_json::Value, auto_merge: bool| {
            serde_json::from_value::<wt_github::PullRequest>(serde_json::json!({
                "number": 7, "url": "https://github.com/o/r/pull/7",
                "headRefName": "feature/one", "baseRefName": "main", "title": "A PR",
                "isDraft": false, "state": state, "checks": checks, "failedChecks": [],
                "review": "pending", "reviewRequests": 0, "requestedReviewers": [],
                "comments": [], "unresolvedThreads": 0,
                "unresolvedThreadsTotal": 0, "reviewBot": bot,
                "autoMerge": if auto_merge {
                    serde_json::json!({"enabledAt": "2026-11-01T00:00:00Z", "mergeMethod": "SQUASH"})
                } else {
                    serde_json::Value::Null
                },
            }))
            .unwrap()
        };
        let bot = |state: &str, stale: Option<bool>| serde_json::json!({"state": state, "unresolved": 0, "stale": stale});
        let entry = |state: &str| {
            serde_json::from_value::<wt_github::MergeQueueEntry>(serde_json::json!({
                "headRefName": "feature/one", "position": 1, "state": state,
                "enqueuedAt": "2026-11-01T00:00:00Z", "estimatedTimeToMerge": null,
            }))
            .unwrap()
        };
        let arm = |seen: bool| wt_core::MergeArm {
            pr: 7,
            head: None,
            armed_at_ms: ARMED,
            mechanism: wt_core::MergeMechanism::Queue,
            seen_armed_at_ms: seen.then_some(ARMED + 1),
        };
        let row = |pr: Option<&wt_github::PullRequest>,
                   pr_read: bool,
                   queue: Option<&wt_github::MergeQueueEntry>,
                   queue_complete: bool,
                   merge_arm: Option<wt_core::MergeArm>| {
            let row = watch_row(WatchRowInput {
                created_at: None,
                work: None,
                pr,
                pr_read,
                queue,
                queue_complete,
                merge_arm,
                read_before_push: false,
                now_ms: ARMED + wt_automations::MERGE_ARM_GRACE_MS,
                lifecycle: None,
                separate_production: false,
            });
            (row.settled, row.reviewed, row.evicted)
        };

        // Checks settle either way; a verdict on an older head is no review.
        let running = pr("OPEN", "pending", bot("pending", None), false);
        assert_eq!(
            row(Some(&running), true, None, true, None),
            (Some(false), Some(false), Some(false))
        );
        let failed = pr("OPEN", "fail", bot("unresolved", Some(false)), false);
        assert_eq!(
            row(Some(&failed), true, None, true, None),
            (Some(true), Some(true), Some(false))
        );
        let stale = pr("OPEN", "pass", bot("clean", Some(true)), false);
        assert_eq!(
            row(Some(&stale), true, None, true, None),
            (Some(true), Some(false), Some(false))
        );
        // A read from before the last push is of the head it replaced.
        let passed = pr("OPEN", "pass", bot("clean", None), false);
        let before_push = watch_row(WatchRowInput {
            created_at: None,
            work: None,
            pr: Some(&passed),
            pr_read: true,
            queue: None,
            queue_complete: true,
            merge_arm: None,
            read_before_push: true,
            now_ms: ARMED,
            lifecycle: None,
            separate_production: false,
        });
        assert_eq!(
            (before_push.green, before_push.settled, before_push.reviewed),
            (Some(false), Some(false), Some(false))
        );

        // Evicted: armed and seen armed, now neither queued nor auto-merging.
        let clean = pr("OPEN", "pass", bot("clean", None), false);
        let evicted = |queue: Option<&wt_github::MergeQueueEntry>, complete, arm| {
            row(Some(&clean), true, queue, complete, arm).2
        };
        assert_eq!(evicted(None, true, Some(arm(true))), Some(true));
        assert_eq!(
            evicted(Some(&entry("QUEUED")), true, Some(arm(true))),
            Some(false)
        );
        assert_eq!(evicted(Some(&entry("UNMERGEABLE")), true, None), Some(true));
        // One page of the queue, or a record GitHub never held, cannot say.
        assert_eq!(evicted(None, false, Some(arm(true))), None);
        assert_eq!(evicted(None, true, Some(arm(false))), None);
        let auto = pr("OPEN", "pass", bot("clean", None), true);
        assert_eq!(
            row(Some(&auto), true, None, true, Some(arm(true))).2,
            Some(false)
        );

        // No fresh read is unknown; a read that found no open PR is "no".
        assert_eq!(
            row(Some(&clean), false, None, true, None),
            (None, None, None)
        );
        let merged = pr("MERGED", "pass", bot("none", None), false);
        for pr in [None, Some(&merged)] {
            assert_eq!(
                row(pr, true, None, true, Some(arm(true))),
                (Some(false), Some(false), Some(false))
            );
        }
    }

    #[test]
    fn builtins_do_not_require_configured_actions_or_a_surviving_checkout() {
        let mut fire = AutomationFire {
            rule: AutomationDef::default(),
            slug: "landed".into(),
            quiesce_slugs: vec![],
            fire_keys: vec![],
            stack_id: None,
            close_issue: None,
            verified_note: None,
            comments: None,
            routine: None,
            delete_branch: Some("feature".into()),
            delete_branch_pr: Some(2451),
            branch_range: None,
            frozen_vars: None,
            frozen_pr: None,
            mcp_event: None,
            mcp_more: Vec::new(),
            watch: None,
            detail: String::new(),
            check: None,
        };
        for run in [
            "builtin:clean",
            "builtin:restack",
            "builtin:notify",
            "builtin:close-issue",
            "builtin:delete-branch",
        ] {
            fire.rule.run = run.into();
            assert_eq!(
                requirement_state(&[], None, &fire, &[], false, &BTreeSet::new()),
                RequirementState::Ready,
                "{run} must reach its own execution-time safety checks",
            );
        }
        fire.rule.run = "unknown-custom-action".into();
        assert!(matches!(
            requirement_state(&[], None, &fire, &[], false, &BTreeSet::new()),
            RequirementState::FrozenUnmet(reason) if reason.contains("not configured")
        ));

        let actions = [wt_config::ActionDef {
            id: fire.rule.run.clone(),
            requires: vec![wt_config::RequireTag::IssueTracker],
            ..Default::default()
        }];
        let rows = [AutomationRow {
            slug: fire.slug.clone(),
            ..Default::default()
        }];
        assert_eq!(
            requirement_state(&actions, None, &fire, &rows, false, &BTreeSet::new(),),
            RequirementState::Waiting,
        );
        fire.frozen_vars = Some(BTreeMap::new());
        assert!(matches!(
            requirement_state(&actions, None, &fire, &rows, false, &BTreeSet::new(),),
            RequirementState::FrozenUnmet(_)
        ));
        // A merge seen before GitHub confirms the row's PR waits for it; the
        // same fire with GitHub confirming no PR is a final skip.
        let actions = [wt_config::ActionDef {
            id: fire.rule.run.clone(),
            requires: vec![wt_config::RequireTag::Pr],
            ..Default::default()
        }];
        assert_eq!(
            requirement_state(&actions, None, &fire, &rows, false, &BTreeSet::new()),
            RequirementState::Waiting,
        );
        let covered = BTreeSet::from([rows[0].branch.clone()]);
        assert!(matches!(
            requirement_state(&actions, None, &fire, &rows, true, &covered),
            RequirementState::FrozenUnmet(_)
        ));
        // Once the worktree is gone, only a captured PR number lets it run.
        assert!(matches!(
            requirement_state(&actions, None, &fire, &[], false, &BTreeSet::new()),
            RequirementState::FrozenUnmet(_)
        ));
        fire.frozen_vars = Some(BTreeMap::from([("pr".into(), "3056".into())]));
        assert_eq!(
            requirement_state(&actions, None, &fire, &[], false, &BTreeSet::new()),
            RequirementState::Ready,
        );
    }

    #[test]
    fn a_due_check_rule_owns_delivery_only_for_rows_its_action_accepts() {
        let rule = |id: &str, on, run: &str| wt_config::AutomationDef {
            id: id.into(),
            on,
            run: run.into(),
            ..Default::default()
        };
        let due = wt_config::AutomationTrigger::StatusVerificationDue;
        let automations = [
            rule("verify", due, "needs-pr"),
            rule("plain", due, "no-requirements"),
            rule("builtin", due, "builtin:notify"),
            // Another trigger's requirements say nothing about due checks.
            rule(
                "ready",
                wt_config::AutomationTrigger::StatusReady,
                "needs-tracker",
            ),
        ];
        let action = |id: &str, requires: Vec<wt_config::RequireTag>| wt_config::ActionDef {
            id: id.into(),
            requires,
            ..Default::default()
        };
        let actions = [
            action("needs-pr", vec![wt_config::RequireTag::Pr]),
            action("no-requirements", Vec::new()),
            action("needs-tracker", vec![wt_config::RequireTag::IssueTracker]),
        ];
        let row = |slug: &str, pr: bool| AutomationRow {
            slug: slug.into(),
            branch: format!("feature/{slug}"),
            pr: pr.then(|| wt_automations::AutomationPr {
                number: 7,
                state: "OPEN".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let rows = [row("with-pr", true), row("without-pr", false)];
        let covered: BTreeSet<String> = rows.iter().map(|row| row.branch.clone()).collect();
        let unmet = |fresh: bool, covered: &BTreeSet<String>| {
            unmet_requirements(&automations, &actions, None, &rows, fresh, covered)
        };
        // GitHub confirms one row has no PR: only there does the rule's
        // action refuse, so only there wt's own wake prompts the session.
        assert_eq!(
            unmet(true, &covered),
            BTreeSet::from([("needs-pr".to_owned(), "without-pr".to_owned())])
        );
        // A PR GitHub has not confirmed yet is not a refusal: stale data, or
        // a read that did not cover the branch.
        assert!(unmet(false, &covered).is_empty());
        assert!(unmet(true, &BTreeSet::new()).is_empty());
    }

    #[tokio::test]
    async fn a_queued_merge_whose_worktree_was_removed_still_gets_a_decision() {
        // COZ-3199: cleanup razed the worktree inside the settle window, so
        // the evaluation stopped producing the fire and it waited forever for
        // a requirement decision.
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config).actions = vec![wt_config::ActionDef {
            id: "record-merge".into(),
            requires: vec![wt_config::RequireTag::Pr],
            external: true,
            ..Default::default()
        }];
        let fire = AutomationFire {
            rule: AutomationDef {
                id: "in-review-on-merge".into(),
                on: wt_config::AutomationTrigger::WtMerged,
                run: "record-merge".into(),
                ..Default::default()
            },
            slug: "removed".into(),
            quiesce_slugs: vec![],
            fire_keys: vec!["in-review-on-merge:merged:removed:3092".into()],
            stack_id: None,
            close_issue: None,
            verified_note: None,
            comments: None,
            routine: None,
            delete_branch: None,
            delete_branch_pr: None,
            branch_range: None,
            frozen_vars: Some(BTreeMap::from([("pr".into(), "3092".into())])),
            frozen_pr: None,
            mcp_event: None,
            mcp_more: Vec::new(),
            watch: None,
            detail: String::new(),
            check: None,
        };
        let mut facts = PreparedAutomationFacts::default();
        refresh_requirements(&fixture.ctx, &mut facts, &[]);
        assert!(!facts.requirements.contains_key(&fire_identity(&fire)));
        refresh_requirements(&fixture.ctx, &mut facts, std::slice::from_ref(&fire));
        assert_eq!(
            facts.requirements.get(&fire_identity(&fire)),
            Some(&RequirementState::Ready)
        );
        fixture.close().await.unwrap();
    }

    #[test]
    fn a_branch_advance_runs_its_action_without_a_worktree_row() {
        let fire = AutomationFire {
            rule: AutomationDef {
                id: "complete-on-release".into(),
                on: wt_config::AutomationTrigger::BranchAdvanced,
                run: "release".into(),
                branch: Some("main".into()),
                ..Default::default()
            },
            slug: wt_automations::FLEET_SLUG.into(),
            quiesce_slugs: vec![],
            fire_keys: vec![],
            stack_id: None,
            close_issue: None,
            verified_note: None,
            comments: None,
            routine: None,
            delete_branch: None,
            delete_branch_pr: None,
            branch_range: Some(wt_automations::BranchRange {
                branch: "main".into(),
                from: "a".repeat(40),
                to: "b".repeat(40),
            }),
            frozen_vars: None,
            frozen_pr: None,
            mcp_event: None,
            mcp_more: Vec::new(),
            watch: None,
            detail: String::new(),
            check: None,
        };
        let mut actions = [wt_config::ActionDef {
            id: "release".into(),
            ..Default::default()
        }];
        assert_eq!(
            requirement_state(&actions, None, &fire, &[], false, &BTreeSet::new()),
            RequirementState::Ready,
        );
        // A row requirement can never hold for the fleet: skip, do not wait.
        actions[0].requires = vec![wt_config::RequireTag::IssueTracker];
        assert!(matches!(
            requirement_state(&actions, None, &fire, &[], false, &BTreeSet::new()),
            RequirementState::FrozenUnmet(_)
        ));
    }

    #[tokio::test]
    async fn one_broken_checkout_does_not_suppress_other_merged_automations() {
        use wt_app_core::test_support::CommandFixture;
        let mut fixture = CommandFixture::new().await.unwrap();
        let rule = AutomationDef {
            id: "delete-landed-branch".into(),
            on: wt_config::AutomationTrigger::WtMerged,
            run: "builtin:delete-branch".into(),
            ..Default::default()
        };
        std::sync::Arc::make_mut(&mut fixture.ctx.config).automations = vec![rule];
        let ctx = &fixture.ctx;
        fixture.add_empty_origin().await;
        let base = git(ctx, &["rev-parse", "HEAD"]).await;
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&base))))?;
                Ok(())
            })
            .await
            .unwrap();
        std::fs::write(ctx.cwd.join("tracked.txt"), "landed work\n").unwrap();
        git(ctx, &["commit", "-am", "landed"]).await;
        git(ctx, &["push", "origin", "HEAD:refs/heads/main"]).await;
        let mut snapshots = ctx
            .repository
            .inventory_status(&ctx.cancellation)
            .await
            .unwrap();
        // An existing directory that is not a checkout: a genuinely broken row,
        // unlike a deleted one, which is retired without an error.
        let broken = fixture._root.path().join("broken-checkout");
        std::fs::create_dir_all(&broken).unwrap();
        snapshots
            .iter_mut()
            .find(|row| row.worktree.target.slug() == "two")
            .unwrap()
            .worktree
            .target
            .path = broken.to_string_lossy().into();
        // Put the broken row first to catch whole-loop early returns.
        snapshots.sort_by_key(|row| row.worktree.target.slug() != "two");
        let git = Confirmed::for_test(snapshots);
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let metadata = Confirmed::for_test(state);
        let evidence = lifecycle_facts(
            ctx,
            Some(&git),
            Some(&metadata),
            None,
            &ctx.config.automations,
        )
        .await
        .unwrap();
        assert!(evidence.errors.contains_key("two"));
        assert!(!evidence.rows.contains_key("two"));
        assert!(evidence.rows["one"].clean_candidate);
        // Removal may already have unlinked the checkout while finishing its
        // hooks. A proven live lock defers evidence, without declaring it safe.
        let removing = FileLock::try_acquire(&ctx.config.paths.lock_dir, "two", "remove")
            .await
            .unwrap()
            .unwrap();
        let busy = lifecycle_facts(
            ctx,
            Some(&git),
            Some(&metadata),
            None,
            &ctx.config.automations,
        )
        .await
        .unwrap();
        assert!(busy.deferred);
        assert!(!busy.errors.contains_key("two"));
        assert!(!busy.rows.contains_key("two"));
        assert!(busy.rows["one"].clean_candidate);
        drop(removing);
        let unlocked = lifecycle_facts(
            ctx,
            Some(&git),
            Some(&metadata),
            None,
            &ctx.config.automations,
        )
        .await
        .unwrap();
        assert!(!unlocked.deferred);
        assert!(unlocked.errors.contains_key("two"));
        let edits = BTreeMap::new();
        let prepared = prepare(
            ctx,
            AutomationInputs {
                git: Some(&git),
                metadata: Some(&metadata),
                lanes_ready: true,
                github: None,
                settled: None,
                discoveries: None,
                inventory: None,
                activity: None,
                last_edit_at_ms: &edits,
                rules: &ctx.config.automations,
                lifecycle: &evidence.rows,
            },
        )
        .await
        .unwrap();
        let broken = prepared.rows.iter().find(|row| row.slug == "two").unwrap();
        assert_eq!(broken.local_merged, None);
        assert!(!broken.clean_candidate);
        let fires = evaluate(&ctx.config.automations, &prepared.rows, &prepared.context);
        assert_eq!(fires.len(), 1);
        assert_eq!(fires[0].slug, "one");
        assert_eq!(
            prepared.requirements[&fire_identity(&fires[0])],
            RequirementState::Ready
        );
        let rows = git
            .iter()
            .map(|snapshot| snapshot.worktree.clone())
            .collect();
        assert!(
            wt_ops::lifecycle_ops::plan_with_facts(ctx, rows, &metadata, None, None)
                .await
                .is_err()
        );
        fixture.close().await.unwrap();
    }

    /// A check owed on a probed stage must not come due through a row whose
    /// deploy was never looked up.
    #[tokio::test]
    async fn a_row_without_landing_evidence_is_not_shown_deployed_on_a_probed_stage() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .environments
            .staging = Some(wt_config::EnvironmentConfig {
            deployed: vec!["true".into()],
            ..wt_config::EnvironmentConfig::default()
        });
        let ctx = &fixture.ctx;
        let git = Confirmed::for_test(
            ctx.repository
                .inventory_status(&ctx.cancellation)
                .await
                .unwrap(),
        );
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let metadata = Confirmed::for_test(state);
        let (edits, no_evidence) = (BTreeMap::new(), BTreeMap::new());
        let prepared = prepare(
            ctx,
            AutomationInputs {
                git: Some(&git),
                metadata: Some(&metadata),
                lanes_ready: true,
                github: None,
                settled: None,
                discoveries: None,
                inventory: None,
                activity: None,
                last_edit_at_ms: &edits,
                rules: &ctx.config.automations,
                lifecycle: &no_evidence,
            },
        )
        .await
        .unwrap();
        let row = prepared.rows.iter().find(|row| row.slug == "one").unwrap();
        assert_eq!(
            row.deploys,
            wt_core::StageDeploys {
                staging: Some(false),
                production: None,
            }
        );
        fixture.close().await.unwrap();
    }

    /// `[manager] organize_new`: the mark the board's `n` leaves on a row
    /// is one manager prompt while the row is in the Inbox, and none once
    /// it is filed.
    #[tokio::test]
    async fn an_unfiled_worktree_is_a_manager_prompt_until_it_is_filed() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .manager
            .organize_new = true;
        let ctx = &fixture.ctx;
        ctx.database
            .call(|store| {
                for slug in ["one", "two"] {
                    store.record_slug_created(slug, "2026-12-01T00:00:00Z")?;
                }
                store.place_new_worktree("one", None, None, true)?;
                Ok(())
            })
            .await
            .unwrap();
        let git = Confirmed::for_test(
            ctx.repository
                .inventory_status(&ctx.cancellation)
                .await
                .unwrap(),
        );
        let (edits, no_evidence) = (BTreeMap::new(), BTreeMap::new());
        let fires = async || {
            let state = ctx
                .database
                .call(|store| Ok(store.read_wt_state()?))
                .await
                .unwrap();
            let metadata = Confirmed::for_test(state);
            let prepared = prepare(
                ctx,
                AutomationInputs {
                    git: Some(&git),
                    metadata: Some(&metadata),
                    lanes_ready: true,
                    github: None,
                    settled: None,
                    discoveries: None,
                    inventory: None,
                    activity: None,
                    last_edit_at_ms: &edits,
                    rules: &ctx.config.automations,
                    lifecycle: &no_evidence,
                },
            )
            .await
            .unwrap();
            let fires = evaluate(&ctx.config.automations, &prepared.rows, &prepared.context);
            (fires, prepared)
        };
        let (fired, prepared) = fires().await;
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert_eq!(fired[0].slug, "one");
        assert_eq!(fired[0].rule.id, wt_automations::ORGANIZE_RULE_ID);
        // The engine sends it as a manager prompt and holds it for nothing.
        assert_eq!(
            prepared.context.actions[wt_automations::ORGANIZE_RUN].audience,
            ActionAudience::Manager
        );
        assert_eq!(
            prepared.requirements[&fire_identity(&fired[0])],
            RequirementState::Ready
        );

        ctx.database
            .call(|store| {
                store.move_worktrees_to_section(&["one".to_owned()], Some("Batch"))?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(fires().await.0.is_empty());
        fixture.close().await.unwrap();
    }

    /// `one` carries landed work pushed to origin; `two` has no own work.
    async fn landed_fixture() -> wt_app_core::test_support::CommandFixture {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config).automations = vec![AutomationDef {
            id: "delete-landed-branch".into(),
            on: wt_config::AutomationTrigger::WtMerged,
            run: "builtin:delete-branch".into(),
            ..Default::default()
        }];
        let ctx = &fixture.ctx;
        fixture.add_empty_origin().await;
        let base = git(ctx, &["rev-parse", "HEAD"]).await;
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&base))))?;
                Ok(())
            })
            .await
            .unwrap();
        std::fs::write(ctx.cwd.join("tracked.txt"), "landed work\n").unwrap();
        git(ctx, &["commit", "-am", "landed"]).await;
        git(ctx, &["push", "origin", "HEAD:refs/heads/main"]).await;
        fixture
    }

    async fn facts_for(
        ctx: &AppContext,
        snapshots: Vec<WorktreeSnapshot>,
    ) -> PreparedLifecycleFacts {
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        lifecycle_facts(
            ctx,
            Some(&Confirmed::for_test(snapshots)),
            Some(&Confirmed::for_test(state)),
            None,
            &ctx.config.automations,
        )
        .await
        .unwrap()
    }

    /// GitHub evidence half an hour old still proves a merge, and only
    /// that: the merged pull request stays on its row, with its number,
    /// while an open one with failing checks is gone and fires nothing.
    #[tokio::test]
    async fn old_github_evidence_proves_merges_and_nothing_else() {
        let mut fixture = landed_fixture().await;
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .automations
            .push(AutomationDef {
                id: "fix-ci".into(),
                on: wt_config::AutomationTrigger::PrChecksFailed,
                run: "fix-ci".into(),
                ..Default::default()
            });
        let ctx = &fixture.ctx;
        let snapshots = ctx
            .repository
            .inventory_status(&ctx.cancellation)
            .await
            .unwrap();
        let branch = |slug: &str| {
            let row = snapshots
                .iter()
                .find(|row| row.worktree.target.slug() == slug)
                .unwrap();
            row.worktree.target.branch.clone()
        };
        let pr = |number: u64, branch: &str, state: &str, checks: &str| {
            let mut pr = serde_json::from_value::<wt_github::PullRequest>(serde_json::json!({
                "number": number, "url": format!("https://github.com/o/r/pull/{number}"),
                "headRefName": branch, "baseRefName": "main", "title": "A PR",
                "isDraft": false, "state": state, "checks": checks, "failedChecks": [],
                "review": "pending", "reviewRequests": 0, "requestedReviewers": [],
                "comments": [], "unresolvedThreads": 0,
                "unresolvedThreadsTotal": 0, "reviewBot": null, "autoMerge": null,
            }))
            .unwrap();
            pr.head_ref_oid = Some("abc12345".into());
            pr
        };
        let (one, two) = (branch("one"), branch("two"));
        let read = GithubData {
            prs: [
                (one.clone(), pr(7, &one, "MERGED", "pass")),
                (two.clone(), pr(8, &two, "OPEN", "fail")),
            ]
            .into(),
            covered_branches: [one.clone(), two.clone()].into(),
            merge_queue_complete: true,
            ..GithubData::default()
        };
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let git = Confirmed::for_test(snapshots.clone());
        let metadata = Confirmed::for_test(state);
        let edits = BTreeMap::new();
        let fires = |fresh: Option<Confirmed<GithubData>>,
                     settled: Option<Confirmed<GithubData>>| {
            let (git, metadata, edits) = (&git, &metadata, &edits);
            async move {
                let evidence = lifecycle_facts(
                    ctx,
                    Some(git),
                    Some(metadata),
                    fresh.as_ref().or(settled.as_ref()),
                    &ctx.config.automations,
                )
                .await
                .unwrap();
                let prepared = prepare(
                    ctx,
                    AutomationInputs {
                        git: Some(git),
                        metadata: Some(metadata),
                        lanes_ready: true,
                        github: fresh.as_ref(),
                        settled: settled.as_ref(),
                        discoveries: None,
                        inventory: None,
                        activity: None,
                        last_edit_at_ms: edits,
                        rules: &ctx.config.automations,
                        lifecycle: &evidence.rows,
                    },
                )
                .await
                .unwrap();
                let fired = evaluate(&ctx.config.automations, &prepared.rows, &prepared.context)
                    .into_iter()
                    .map(|fire| (fire.rule.id, fire.fire_keys.into_iter().next().unwrap()))
                    .collect::<Vec<_>>();
                (prepared, fired)
            }
        };

        // Fresh: both pull requests count.
        let (_, fresh) = fires(Some(Confirmed::for_test(read.clone())), None).await;
        assert_eq!(fresh.len(), 2, "{fresh:?}");

        // Old: what the source keeps of it is the merge alone.
        let kept = settled_only(&read);
        assert_eq!(kept.prs.keys().collect::<Vec<_>>(), [&one]);
        assert!(kept.covered_branches.is_empty() && !kept.merge_queue_complete);
        let (prepared, old) = fires(None, Some(Confirmed::for_test(kept))).await;
        assert!(!prepared.context.github_fresh);
        assert_eq!(
            old,
            [(
                "delete-landed-branch".to_owned(),
                "delete-landed-branch:merged:one:7".to_owned()
            )],
            "the merged fire is held on old evidence, under its pull request"
        );
        let row = |slug: &str| prepared.rows.iter().find(|row| row.slug == slug).unwrap();
        assert!(row("two").pr.is_none(), "an open pull request is not final");
        assert_eq!(prepared.watch_rows["one"].merged, Some(true));
        // No pull request in old evidence is not "no pull request".
        assert_eq!(prepared.watch_rows["two"].closed, None);

        // A merge proves only the work it merged. `two` has not landed by
        // Git's account, so an old merged pull request counts for it only
        // at the head this checkout is at; fresh evidence is not held to
        // that.
        let head = snapshots
            .iter()
            .find(|row| row.worktree.target.slug() == "two")
            .and_then(|row| row.worktree.head_sha.clone())
            .expect("the fixture checkout has a head");
        let merged_at = |oid: &str| {
            let mut merged = pr(9, &two, "MERGED", "pass");
            merged.head_ref_oid = Some(oid.to_owned());
            Confirmed::for_test(GithubData {
                prs: [(two.clone(), merged)].into(),
                ..GithubData::default()
            })
        };
        let carried = |prepared: &PreparedAutomationFacts| {
            let row = prepared.rows.iter().find(|row| row.slug == "two").unwrap();
            (
                row.pr.as_ref().map(|pr| pr.number),
                prepared.watch_rows["two"].merged == Some(true),
            )
        };
        let (same_head, _) = fires(None, Some(merged_at(&head))).await;
        assert_eq!(carried(&same_head), (Some(9), true));
        let moved = "0000000000000000000000000000000000000000";
        let (new_work, _) = fires(None, Some(merged_at(moved))).await;
        assert_eq!(
            carried(&new_work),
            (None, false),
            "an old merge vouched for commits made since"
        );
        let (fresh_read, _) = fires(Some(merged_at(moved)), None).await;
        assert_eq!(carried(&fresh_read).0, Some(9));

        // None at all: nothing about a pull request is said.
        let (prepared, none) = fires(None, None).await;
        assert!(prepared.rows.iter().all(|row| row.pr.is_none()));
        assert!(
            none.iter()
                .all(|(rule, key)| rule != "fix-ci" && key.ends_with(":local"))
        );
        fixture.close().await.unwrap();
    }

    /// The conflict of an open pull request is known only while GitHub says
    /// so. Evidence that aged out, and a merge GitHub is still working out
    /// (`UNKNOWN`, after every push to either branch), are not a conflict
    /// that cleared: the repeat limit stands and the queued fix waits.
    #[tokio::test]
    async fn a_conflict_nobody_can_see_is_not_a_conflict_that_cleared() {
        let mut fixture = landed_fixture().await;
        std::sync::Arc::make_mut(&mut fixture.ctx.config).automations = vec![AutomationDef {
            id: "fix-conflict".into(),
            on: wt_config::AutomationTrigger::PrConflict,
            run: "fix-conflict".into(),
            ..Default::default()
        }];
        let ctx = &fixture.ctx;
        let snapshots = ctx
            .repository
            .inventory_status(&ctx.cancellation)
            .await
            .unwrap();
        let branch = snapshots
            .iter()
            .find(|row| row.worktree.target.slug() == "two")
            .map(|row| row.worktree.target.branch.clone())
            .unwrap();
        let read = |mergeable: &str| {
            let pr = serde_json::from_value::<wt_github::PullRequest>(serde_json::json!({
                "number": 8, "url": "https://github.com/o/r/pull/8",
                "headRefName": branch, "headRefOid": "abc12345", "baseRefName": "main",
                "title": "A PR", "isDraft": false, "state": "OPEN", "checks": "pass",
                "failedChecks": [], "review": "none", "reviewRequests": 0,
                "requestedReviewers": [], "comments": [], "unresolvedThreads": 0,
                "unresolvedThreadsTotal": 0, "mergeable": mergeable,
            }))
            .unwrap();
            GithubData {
                prs: [(branch.clone(), pr)].into(),
                covered_branches: [branch.clone()].into(),
                merge_queue_complete: true,
                ..GithubData::default()
            }
        };
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let git = Confirmed::for_test(snapshots.clone());
        let metadata = Confirmed::for_test(state);
        let edits = BTreeMap::new();
        let lifecycle = BTreeMap::new();
        let look = |data: GithubData, fresh: bool| {
            let (git, metadata, edits, lifecycle) = (&git, &metadata, &edits, &lifecycle);
            async move {
                let settled = Confirmed::for_test(settled_only(&data));
                let data = Confirmed::for_test(data);
                prepare(
                    ctx,
                    AutomationInputs {
                        git: Some(git),
                        metadata: Some(metadata),
                        lanes_ready: true,
                        github: fresh.then_some(&data),
                        settled: (!fresh).then_some(&settled),
                        discoveries: None,
                        inventory: None,
                        activity: None,
                        last_edit_at_ms: edits,
                        rules: &ctx.config.automations,
                        lifecycle,
                    },
                )
                .await
                .unwrap()
            }
        };
        let rules = &ctx.config.automations;
        let pair = ("fix-conflict".to_owned(), "two".to_owned());
        let resets = |facts: &PreparedAutomationFacts| {
            wt_automations::evaluate_breaker_resets(rules, &facts.rows, &facts.context)
                .contains(&pair)
        };

        let seen = look(read("CONFLICTING"), true).await;
        let fires = evaluate(rules, &seen.rows, &seen.context);
        assert_eq!(fires.len(), 1, "{fires:?}");
        assert!(!resets(&seen));
        let queued = wt_automations::AutomationIntent {
            fire: fires[0].clone(),
            queued_at_ms: 100,
            settle_at_ms: 200,
            unconfirmed: false,
        };
        let queue = |facts: &PreparedAutomationFacts| {
            wt_automations::queue_intents(wt_automations::QueueIntentsInput {
                existing: std::slice::from_ref(&queued),
                current: &evaluate(rules, &facts.rows, &facts.context),
                rows: &facts.rows,
                context: &facts.context,
                now_ms: 300,
                paused: false,
                state_ready: true,
                handled: &BTreeSet::new(),
                executing: &BTreeSet::new(),
                deferred: &BTreeSet::new(),
            })
        };

        for (what, unseen) in [
            ("aged out", look(read("CONFLICTING"), false).await),
            ("not worked out", look(read("UNKNOWN"), true).await),
        ] {
            assert!(evaluate(rules, &unseen.rows, &unseen.context).is_empty());
            assert!(!resets(&unseen), "{what}: the repeat limit was reset");
            let kept = queue(&unseen);
            assert_eq!(kept.len(), 1, "{what}: the queued fix was dropped");
            assert!(kept[0].unconfirmed && kept[0].queued_at_ms == 100);
        }

        let cleared = look(read("MERGEABLE"), true).await;
        assert!(resets(&cleared) && queue(&cleared).is_empty());
        let mut gone = read("MERGEABLE");
        gone.prs.clear();
        let gone = look(gone, true).await;
        assert!(resets(&gone) && queue(&gone).is_empty());
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn removing_or_deleted_checkouts_are_retired_without_errors() {
        let fixture = landed_fixture().await;
        let ctx = &fixture.ctx;
        let snapshots = ctx
            .repository
            .inventory_status(&ctx.cancellation)
            .await
            .unwrap();
        let one = snapshots
            .iter()
            .find(|row| row.worktree.target.slug() == "one")
            .unwrap()
            .worktree
            .clone();
        let two = snapshots
            .iter()
            .find(|row| row.worktree.target.slug() == "two")
            .unwrap()
            .worktree
            .clone();
        let healthy = facts_for(ctx, snapshots.clone()).await;
        assert!(healthy.rows["one"].clean_candidate);
        assert!(healthy.rows.contains_key("two"));

        // An accepted removal owns `one`, though its files still exist.
        let (path, branch) = (one.target.path.clone(), one.target.branch.clone());
        ctx.database
            .call(move |store| Ok(store.begin_removal("one", "job-1", &path, &branch)?))
            .await
            .unwrap();
        // `two` was deleted out from under the (still listed) inventory row.
        std::fs::remove_dir_all(&two.target.path).unwrap();
        let retired = facts_for(ctx, snapshots).await;
        assert!(!retired.rows.contains_key("one"));
        assert!(!retired.rows.contains_key("two"));
        assert!(retired.errors.is_empty(), "{:?}", retired.errors);
        assert!(!retired.deferred);
        fixture.close().await.unwrap();
    }

    /// Keep rewriting an untracked file, as an agent editing the checkout does.
    fn churn(
        path: std::path::PathBuf,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio_util::sync::CancellationToken,
    ) {
        let stop = tokio_util::sync::CancellationToken::new();
        let token = stop.clone();
        let task = tokio::spawn(async move {
            let mut index = 0u64;
            while !token.is_cancelled() {
                index += 1;
                let _ = tokio::fs::write(&path, index.to_string()).await;
                tokio::task::yield_now().await;
            }
        });
        (task, stop)
    }

    #[tokio::test]
    async fn actively_edited_checkouts_are_not_attention_errors() {
        let fixture = landed_fixture().await;
        let ctx = &fixture.ctx;
        let snapshots = ctx
            .repository
            .inventory_status(&ctx.cancellation)
            .await
            .unwrap();
        let path = |slug: &str| {
            std::path::PathBuf::from(
                &snapshots
                    .iter()
                    .find(|row| row.worktree.target.slug() == slug)
                    .unwrap()
                    .worktree
                    .target
                    .path,
            )
        };
        // An unlanded row reads no checkout hazards, so edits there cannot
        // make its evidence fail.
        let (task, stop) = churn(path("two").join("scratch.txt"));
        let unlanded = facts_for(ctx, snapshots.clone()).await;
        stop.cancel();
        task.await.unwrap();
        assert!(unlanded.errors.is_empty(), "{:?}", unlanded.errors);
        assert!(!unlanded.rows["two"].clean_candidate);
        assert!(unlanded.rows["one"].clean_candidate);

        // A landed row reads only its hazards, so a file that keeps changing
        // is uncommitted work: no error, and never a cleanup candidate.
        let (task, stop) = churn(path("one").join("scratch.txt"));
        let landed = facts_for(ctx, snapshots).await;
        stop.cancel();
        task.await.unwrap();
        assert!(landed.errors.is_empty(), "{:?}", landed.errors);
        assert!(!landed.rows["one"].clean_candidate);
        fixture.close().await.unwrap();
    }

    fn idle_session(slug: &str) -> DiscoveredSession {
        DiscoveredSession {
            key: SessionKey {
                slug: slug.into(),
                harness: wt_core::HarnessId::Opencode,
                session_id: "s1".into(),
            },
            session: wt_harness::HarnessSession {
                display_name: slug.into(),
                session_id: "s1".into(),
                tmux_session_name: slug.into(),
                last_active_ms: None,
                is_live: true,
                extras: wt_harness::HarnessExtras {
                    derived_state: Some(wt_harness::DerivedState::Idle),
                    ..Default::default()
                },
            },
        }
    }

    #[tokio::test]
    async fn restored_session_discoveries_keep_the_slug_busy() {
        let scope = TaskScope::new();
        let (discoveries, _publisher) = leaf_channel::<SessionDiscoveries>(
            &scope,
            SourceSpec {
                name: "session-discoveries",
                domain: Domain::Sessions,
                persistence: Persistence::Never("test fixture"),
                policy: RefreshPolicy::default(),
            },
        );
        let idle = vec![idle_session("one")];
        // Restored at launch: the last known state says Idle, but this
        // process has not observed it, so it cannot authorize injection.
        let restored = SourceSnapshot::test_restored(idle.clone(), Domain::Sessions, 1);
        let unconfirmed = discoveries.confirm(&restored);
        assert!(unconfirmed.is_none());
        let inventory = Confirmed::for_test(SessionInventory {
            kinds: SessionKinds {
                opencode: ["one".to_owned()].into(),
                ..Default::default()
            },
            ..Default::default()
        });
        let mut facts = PreparedAutomationFacts {
            rows: vec![AutomationRow {
                slug: "one".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        refresh_sessions(&mut facts, unconfirmed.as_ref(), Some(&inventory));
        assert!(facts.quiescence["one"].session_busy);
        assert!(facts.activity.busy_sessions.contains("one"));

        // Unconfirmed inventory is equally unknown.
        let confirmed = Confirmed::for_test(idle);
        refresh_sessions(&mut facts, Some(&confirmed), None);
        assert!(facts.quiescence["one"].session_busy);
        assert!(facts.quiescence["one"].action_running);
        assert!(facts.activity.headless_running.contains("one"));

        // Both observed live: the idle session is quiescent.
        refresh_sessions(&mut facts, Some(&confirmed), Some(&inventory));
        assert!(!facts.quiescence["one"].session_busy);
        assert!(!facts.quiescence["one"].action_running);
        assert!(facts.activity.busy_sessions.is_empty());
        scope
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[test]
    fn automations_hold_on_a_busy_session_and_release_on_a_quiet_one() {
        use wt_core::session_state::{
            Activity, AskKind, ErrorKind, Pending, PendingUnknown, PendingWork, StateSource,
            UnknownWhy, Wake, WorkKind,
        };
        let state = |activity, pending, source| wt_core::SessionState {
            activity,
            pending,
            attention: Default::default(),
            source,
            as_of: None,
        };
        let inventory = Confirmed::for_test(SessionInventory {
            kinds: SessionKinds {
                opencode: ["one".to_owned()].into(),
                ..Default::default()
            },
            ..Default::default()
        });
        let busy = |typed: wt_core::SessionState| {
            let mut session = idle_session("one");
            session.session.extras.session_state = Some(typed);
            let discoveries = Confirmed::for_test(vec![session]);
            let mut facts = PreparedAutomationFacts {
                rows: vec![AutomationRow {
                    slug: "one".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            refresh_sessions(&mut facts, Some(&discoveries), Some(&inventory));
            facts.quiescence["one"].session_busy
        };
        let live = StateSource::Live;
        for held in [
            state(
                Activity::Working {
                    work: WorkKind::Turn,
                },
                Pending::NONE,
                live,
            ),
            state(
                Activity::AwaitingUser { ask: AskKind::Plan },
                Pending::NONE,
                live,
            ),
            state(Activity::Starting, Pending::NONE, StateSource::Process),
            state(
                Activity::Unknown {
                    why: UnknownWhy::Unproven,
                },
                Pending::NONE,
                live,
            ),
            // A transcript showing a turn at work holds as the live status does.
            state(
                Activity::Working {
                    work: WorkKind::Turn,
                },
                Pending::NONE,
                StateSource::Transcript,
            ),
            // A snapshot restored at launch is not this process's reading.
            state(Activity::Finished, Pending::NONE, StateSource::Restored),
            state(
                Activity::Finished,
                Pending::Known(PendingWork {
                    shells: 1,
                    ..PendingWork::NONE
                }),
                live,
            ),
            state(
                Activity::Finished,
                Pending::Known(PendingWork {
                    wakes: vec![Wake {
                        next_at: None,
                        recurring: false,
                    }],
                    ..PendingWork::NONE
                }),
                live,
            ),
            state(
                Activity::Finished,
                Pending::Known(PendingWork {
                    wakes: vec![Wake {
                        next_at: None,
                        recurring: true,
                    }],
                    ..PendingWork::NONE
                }),
                live,
            ),
            // A rate limit it continues after by itself, on its live status.
            state(
                Activity::Errored {
                    error: ErrorKind::RateLimit,
                },
                Pending::Unknown {
                    why: PendingUnknown::AutoResume,
                },
                live,
            ),
        ] {
            assert!(busy(held.clone()), "{held:?} released an automation");
        }
        for released in [
            state(Activity::Finished, Pending::NONE, live),
            state(
                Activity::Errored {
                    error: ErrorKind::Server,
                },
                Pending::NONE,
                live,
            ),
            state(
                Activity::Exited { mid_turn: false },
                Pending::NONE,
                StateSource::Process,
            ),
            // The best reading these harnesses ever have: an OpenCode
            // session from its database, a Claude Code session launched
            // without wt's hooks.
            state(Activity::Finished, Pending::NONE, StateSource::Transcript),
            state(
                Activity::Finished,
                Pending::Unknown {
                    why: PendingUnknown::Unsupported,
                },
                StateSource::Transcript,
            ),
            state(
                Activity::Finished,
                Pending::Unknown {
                    why: PendingUnknown::NoHooks,
                },
                live,
            ),
        ] {
            assert!(!busy(released.clone()), "{released:?} held an automation");
        }
    }

    /// A restack waits on the restack worker's own check, so a hookless
    /// session (every session running when wt's hooks arrive) holds it
    /// while a shell action passes. A prompt's delivery slot is freed once
    /// the turn is over, loop or not.
    #[test]
    fn a_restack_and_a_delivery_slot_read_their_own_rules() {
        use wt_core::session_state::{
            Activity, AutomationHold, KeptReason, Pending, PendingUnknown, PendingWork,
            StateSource, Wake, WorkKind,
        };
        let inventory = Confirmed::for_test(SessionInventory {
            kinds: SessionKinds {
                opencode: ["one".to_owned()].into(),
                ..Default::default()
            },
            ..Default::default()
        });
        let facts_for = |activity, pending| {
            let mut session = idle_session("one");
            session.session.extras.session_state = Some(wt_core::SessionState {
                activity,
                pending,
                attention: Default::default(),
                source: StateSource::Live,
                as_of: None,
            });
            let discoveries = Confirmed::for_test(vec![session]);
            let mut facts = PreparedAutomationFacts {
                rows: vec![AutomationRow {
                    slug: "one".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            refresh_sessions(&mut facts, Some(&discoveries), Some(&inventory));
            facts
        };
        let hookless = facts_for(
            Activity::Finished,
            Pending::Unknown {
                why: PendingUnknown::NoHooks,
            },
        );
        assert_eq!(hookless.quiescence["one"].session_hold, None);
        assert_eq!(
            hookless.quiescence["one"].restack_hold,
            Some(AutomationHold {
                reason: KeptReason::PendingUnknown(PendingUnknown::NoHooks),
                unresolved: true,
            })
        );
        let looping = facts_for(
            Activity::Finished,
            Pending::Known(PendingWork {
                wakes: vec![Wake {
                    next_at: None,
                    recurring: true,
                }],
                ..PendingWork::NONE
            }),
        );
        assert!(looping.quiescence["one"].session_busy);
        assert!(!looping.activity.busy_sessions.contains("one"));
        let working = facts_for(
            Activity::Working {
                work: WorkKind::Turn,
            },
            Pending::NONE,
        );
        assert!(working.activity.busy_sessions.contains("one"));
    }

    #[tokio::test(start_paused = true)]
    async fn stale_github_evidence_is_not_fresh() {
        let github = Confirmed::for_test(GithubData::default());
        assert!(fresh_github(Some(github.clone())).is_some());
        tokio::time::advance(GITHUB_FRESH_WITHIN + std::time::Duration::from_secs(1)).await;
        assert!(fresh_github(Some(github)).is_none());
        assert!(fresh_github(None).is_none());
    }
}
