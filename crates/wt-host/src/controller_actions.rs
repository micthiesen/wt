use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::{Args, FromArgMatches};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;
use wt_core::Domain;
use wt_lifecycle::CreateOptions;
use wt_platform::lock::FileLock;
use wt_runtime::{Confirmed, Provenance, SourceState};
use wt_tui::{
    Board, ConfirmAction, RemovalRevision as UiRemovalRevision, UiAction, UiModal, UiReply, UrlKind,
};

use wt_app_core::context::AppContext;
use wt_ops::{
    commands::new::NewArgs,
    commands::resolve::run_git,
    lifecycle_ops::{self, resolve_key},
};

fn harness_name(harness: wt_core::HarnessId) -> &'static str {
    match harness {
        wt_core::HarnessId::Claude => "Claude",
        wt_core::HarnessId::Codex => "Codex",
        wt_core::HarnessId::Opencode => "OpenCode",
        wt_core::HarnessId::Pi => "Pi",
    }
}

/// End a failed removal whose checkout Git no longer lists, as `wt rm`
/// does: [`wt_ops::commands::_destroy::finish_left_removal`] deletes an empty
/// leftover directory and clears the record, or says what is left and why.
/// Runs in the key's removal lane, so no removal of this key starts
/// concurrently here; the store write rechecks the record under its own
/// transaction.
async fn dismiss_failed_removal(
    ctx: &AppContext,
    key: String,
    seen: wt_tui::FailedRemovalSeen,
) -> Result<UiReply> {
    let wt_tui::FailedRemovalSeen {
        job_id,
        path,
        branch,
    } = seen;
    let left = wt_ops::commands::_destroy::LeftRemoval {
        key: key.clone(),
        job_id,
        path,
        branch,
        error: None,
    };
    match wt_ops::commands::_destroy::finish_left_removal(ctx, &left).await? {
        wt_ops::commands::_destroy::Finished::Cleared { emptied, branch } => {
            let mut text = format!("Finished the failed removal of {key}");
            if emptied {
                text.push_str("; deleted its empty directory");
            }
            if let Some(branch) = branch {
                text.push_str(&format!("; branch {branch} is still in Git"));
            }
            Ok(message(text))
        }
        wt_ops::commands::_destroy::Finished::Kept(why) => {
            Err(wt_app_core::host_errors::stale(&why))
        }
    }
}

/// The checkout a board key names.
struct Checkout {
    slug: String,
    path: std::path::PathBuf,
}

/// Resolve a key without asking Git when the board can answer. A local row is
/// taken as it is shown only when its path is a checkout right now: it has
/// its `.git` entry, and no removal record. The board also lists rows that
/// are not checkouts (one restored from cache, one a removal has overtaken,
/// one kept only for its failed removal record, whose directory may survive
/// without being a worktree); for those Git inventory decides as before.
async fn checkout(ctx: &AppContext, board: Option<&Board>, key: &str) -> Result<Checkout> {
    let listed = board.and_then(|board| {
        board
            .rows
            .iter()
            .find(|row| row.key == key && row.host.is_none() && !row.pending_creation)
    });
    if let Some(row) = listed
        && row.removal.is_none()
        && !row.path.is_empty()
        && tokio::fs::symlink_metadata(Path::new(&row.path).join(".git"))
            .await
            .is_ok()
    {
        return Ok(Checkout {
            slug: row.slug.clone(),
            path: row.path.clone().into(),
        });
    }
    let row = resolve_key(ctx, key).await?;
    Ok(Checkout {
        slug: row.target.slug().to_owned(),
        path: row.target.path.into(),
    })
}

fn message(text: impl Into<String>) -> UiReply {
    UiReply {
        message: text.into(),
        ..Default::default()
    }
}

fn modal(modal: UiModal) -> UiReply {
    UiReply {
        modal: Some(modal),
        ..Default::default()
    }
}

pub async fn execute(
    ctx: &AppContext,
    action: UiAction,
    board: Option<&Board>,
    github: Option<&Confirmed<wt_github::GithubData>>,
) -> Result<UiReply> {
    execute_with_shutdown(ctx, action, board, github, None, None).await
}

pub async fn execute_with_shutdown(
    ctx: &AppContext,
    action: UiAction,
    board: Option<&Board>,
    github: Option<&Confirmed<wt_github::GithubData>>,
    shutdown: Option<&CancellationToken>,
    hold: Option<&wt_app_core::lanes::LaneHold>,
) -> Result<UiReply> {
    match action {
        // Built by the TUI from its board (`UiAction::menu`); the host
        // service refuses them before dispatch.
        UiAction::PrepareStatus { .. }
        | UiAction::PrepareBase { .. }
        | UiAction::PrepareNotify { .. }
        | UiAction::PrepareSection { .. }
        | UiAction::PrepareDeleteSection { .. }
        | UiAction::PrepareHardRefresh
        | UiAction::PrepareReviewCheckout { .. }
        | UiAction::PrepareRestoreRemoved { .. }
        | UiAction::PrepareHarnesses { .. }
        | UiAction::PrepareCreate { .. }
        | UiAction::PrepareSessions { .. }
        | UiAction::PrepareStopTerminal { .. }
        | UiAction::PrepareIdleSessions { .. }
        | UiAction::PrepareCloseIdleSessions { .. }
        | UiAction::PrepareRestackIdle { .. }
        | UiAction::PrepareRestackIdleConfirm { .. }
        | UiAction::PrepareReviewers { .. }
        | UiAction::PrepareGithub { .. } => {
            bail!("this menu is built from the board and never asks the host")
        }
        // Queued by the host service before dispatch; it never produces a reply.
        UiAction::ReadPullRequest { .. } => {
            bail!("a pull request read is asked of the GitHub source by the host service")
        }
        UiAction::DiscoverSessions { .. } => {
            bail!("session discovery is queued by the host service")
        }
        UiAction::HardRefresh
        | UiAction::ReviewCheckout { .. }
        | UiAction::DismissReviewRequest { .. }
        | UiAction::SubmitReviewers { .. }
        | UiAction::SetPerf { .. }
        | UiAction::SetHistoryActive { .. }
        | UiAction::SetAttentionSeen { .. }
        | UiAction::Restack { .. }
        | UiAction::RestackIdle { .. }
        | UiAction::RestoreRemoved { .. }
        | UiAction::ToggleRemovedAutomations { .. } => {
            bail!("request must run through its host service")
        }
        UiAction::OpenLink { url } => {
            wt_app_core::editor::open_url(ctx, &url).await?;
            Ok(message("Opened link"))
        }
        UiAction::OpenPrLink { url, linear } => {
            let target = if linear {
                wt_config::PullRequestTarget::Linear
            } else {
                wt_config::PullRequestTarget::Github
            };
            wt_app_core::editor::open_url(ctx, &wt_github::pull_request_open_url(&url, target))
                .await?;
            Ok(message("Opened pull request"))
        }
        UiAction::OpenPrDefault { url } => {
            wt_app_core::editor::open_url(
                ctx,
                &wt_github::pull_request_open_url(&url, ctx.config.github.pr_target),
            )
            .await?;
            Ok(message("Opened pull request"))
        }
        UiAction::OpenSlotEditor { target } => {
            let path = slot_path(ctx, target)?;
            wt_app_core::editor::open(ctx, &path).await?;
            Ok(message(format!("Opened {}", path.display())))
        }
        action @ (UiAction::StopTerminal { .. }
        | UiAction::StopSession { .. }
        | UiAction::KillSession { .. }
        | UiAction::CloseIdleSessions { .. }) => crate::session_ui::execute(ctx, action).await,
        UiAction::SelectSession { .. }
        | UiAction::EnterHarness { .. }
        | UiAction::PerfInvestigate { .. } => {
            bail!("session attachment is owned by the controller")
        }
        UiAction::CancelAutomations => {
            bail!("queued automations must be cancelled through the host service")
        }
        UiAction::ToggleAutomations { key, seen } => {
            let members = board
                .map(|board| {
                    board
                        .rows
                        .iter()
                        .map(|row| {
                            wt_core::ChainMember::new(
                                &row.key,
                                row.branch.clone(),
                                row.base_branch.clone(),
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let stacks = wt_core::build_stack_index(&members, &ctx.config.branch.base);
            let stack = key
                .as_ref()
                .and_then(|key| members.iter().find(|member| member.slug == *key))
                .and_then(|member| stacks.by_branch.get(&member.branch))
                .map(|entry| &stacks.layouts[entry.layout_index])
                .map(|stack| {
                    (
                        stack.stack_id.clone(),
                        stack
                            .nodes
                            .iter()
                            .map(|node| node.slug.clone())
                            .collect::<Vec<_>>(),
                    )
                });
            let paused = ctx
                .database
                .call(move |store| {
                    // The witness is the flag the board shows: the row's own
                    // or the global one. The store compares it and writes in
                    // one transaction.
                    let seen = seen.map(|wt_tui::Seen(seen)| seen);
                    let outcome = match (stack, &key) {
                        (Some((id, members)), Some(slug)) => store
                            .toggle_stack_automations_paused_seen(
                                &id,
                                &members,
                                seen.map(|seen| (slug.as_str(), seen)),
                            )?,
                        (_, Some(slug)) => store.toggle_slug_automations_paused_seen(slug, seen)?,
                        (_, None) => store.toggle_global_automations_paused_seen(seen)?,
                    };
                    match outcome {
                        wt_store::SeenToggle::Set(paused) => Ok(paused),
                        wt_store::SeenToggle::Stale { current } => {
                            Err(wt_app_core::host_errors::stale(if current {
                                "automations are now paused"
                            } else {
                                "automations are now running"
                            }))
                        }
                    }
                })
                .await?;
            Ok(message(if paused {
                "Automations paused"
            } else {
                "Automations resumed"
            }))
        }
        UiAction::OnHost { .. } => bail!("host routing must be resolved before local dispatch"),
        UiAction::ManagedSignIn { .. } => bail!("sign-in belongs to a managed remote host"),
        UiAction::KillAction { action_key, run_id } => {
            let killed = wt_app_core::actions::service(ctx)?
                .kill_run(&action_key, &run_id, &ctx.cancellation)
                .await?;
            Ok(message(if killed {
                "Action stopped"
            } else {
                "That action is no longer running"
            }))
        }
        UiAction::PrepareActions { .. }
        | UiAction::GithubMarkReady { .. }
        | UiAction::GithubSetAutoMerge { .. }
        | UiAction::GithubShip { .. }
        | UiAction::GithubFailedChecks { .. }
        | UiAction::PrepareDevLogs { .. }
        | UiAction::RunAction { .. } => {
            bail!("action palette requests must be routed through their controller")
        }
        UiAction::Reorder {
            key,
            section,
            down,
            step,
        } => crate::section_actions::reorder(ctx, key, section, down, step, board).await,
        UiAction::MoveSection { key, section, seen } => {
            crate::section_actions::move_row(ctx, key, section, seen, board).await
        }
        UiAction::RenameSection { old, new } => crate::section_actions::rename(ctx, old, new).await,
        UiAction::DeleteSection { section, seen } => {
            crate::section_actions::delete(ctx, section, seen, board).await
        }
        UiAction::FoldSection { key, folded } => {
            ctx.database
                .call(move |store| {
                    store.set_section_folded(&key, folded)?;
                    Ok(())
                })
                .await?;
            Ok(message(if folded {
                "Section folded"
            } else {
                "Section expanded"
            }))
        }
        UiAction::CyclePrimary => {
            let app = wt_app_core::harness::AppHarness::new(ctx);
            let config = ctx.config.clone();
            let next = tokio::task::spawn_blocking(move || {
                let choices: Vec<_> = wt_core::HarnessId::ALL
                    .into_iter()
                    .filter(|id| !config.harness.hidden.contains(id))
                    .collect();
                let current = app.primary();
                let next = match choices.iter().position(|id| *id == current) {
                    Some(index) => choices[(index + 1) % choices.len()],
                    None => *choices
                        .first()
                        .context("all harnesses are hidden in configuration")?,
                };
                wt_app_core::harness::persist_primary(&config.paths.cache_root, next)?;
                Ok::<_, anyhow::Error>(next)
            })
            .await??;
            Ok(UiReply {
                primary_harness: Some(harness_name(next).into()),
                ..message(format!("Primary harness: {}", harness_name(next)))
            })
        }
        UiAction::SetTitle { key, title } => {
            let slug = checkout(ctx, board, &key).await?.slug;
            ctx.database
                .call(move |store| {
                    // The TUI rename is the user's, and final.
                    store.set_slug_title(&slug, &title, wt_store::TitleSource::User, None)?;
                    Ok(())
                })
                .await?;
            Ok(message("Title saved"))
        }
        UiAction::Copy { value, label } => {
            #[cfg(target_os = "macos")]
            let mut command = wt_platform::process::CommandSpec::new("pbcopy");
            #[cfg(not(target_os = "macos"))]
            let mut command = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                wt_platform::process::CommandSpec::new("wl-copy")
            } else {
                wt_platform::process::CommandSpec::new("xclip").args(["-selection", "clipboard"])
            };
            command.input = Some(value.into_bytes());
            command.timeout = std::time::Duration::from_secs(3);
            command.preserve_children_on_success = true;
            let name = command.program.clone();
            ctx.processes
                .run(command, &ctx.cancellation)
                .await?
                .checked(name)?;
            Ok(message(format!("Copied {label}")))
        }
        UiAction::Create { input, .. } => {
            create_resolved(ctx, resolve_creation(ctx, &input).await?).await
        }
        UiAction::ResolveCreation { input } => Ok(UiReply {
            creation_plan: Some(resolve_creation(ctx, &input).await?),
            ..Default::default()
        }),
        UiAction::CreateResolved { plan } => create_resolved(ctx, plan).await,
        UiAction::OpenEditor { key } => {
            let checkout = checkout(ctx, board, &key).await?;
            wt_app_core::editor::open(ctx, &checkout.path).await?;
            Ok(message(format!("Opened {}", checkout.slug)))
        }
        UiAction::PrepareRemove { key } => {
            let row = resolve_key(ctx, &key).await?;
            let plans = lifecycle_ops::plan_cached(ctx, vec![row], github).await?;
            let plan = plans
                .rows
                .into_iter()
                .next()
                .context("worktree disappeared")?;
            let force = !plan.hazards.is_empty();
            let mut lines = vec![format!(
                "{} ({})",
                plan.row.target.slug(),
                plan.row.target.branch
            )];
            if force {
                lines.extend(removal_hazard_lines(
                    &plan.hazards,
                    dirty_file_count(board, &key),
                ));
                lines.extend(forced_stop_hook_line(ctx));
            }
            if plan.destroy_stage {
                lines.push(format!("Destroy deployed stage {}", plan.row.target.stage));
            }
            lines.extend(plan.branch_note.clone());
            if let Some(warning) = plans.warning {
                lines.push(warning);
            }
            Ok(modal(UiModal::Confirm {
                action: ConfirmAction::Remove {
                    key,
                    force,
                    revision: Some(ui_revision(&plan.revision)),
                    seen: None,
                },
                title: if force {
                    "Force remove worktree?"
                } else {
                    "Remove worktree?"
                }
                .into(),
                lines,
                cancel_key: Some('d'),
            }))
        }
        UiAction::DismissFailedRemoval { key, seen } => {
            dismiss_failed_removal(ctx, key, seen.0).await
        }
        UiAction::Remove {
            key,
            force,
            revision,
            seen,
        } => {
            // A board menu witnesses only its checkout identity, and asserts no
            // revision. Anything without either witness asserts nothing.
            if revision.is_none() && seen.is_none() {
                bail!("removal must name the checkout it was reviewed against");
            }
            let row = resolve_key(ctx, &key).await?;
            let plans = lifecycle_ops::plan_cached(ctx, vec![row], github).await?;
            let warning = plans.warning.clone();
            let plan = plans
                .rows
                .into_iter()
                .next()
                .context("worktree disappeared")?;
            let current_revision = ui_revision(&plan.revision);
            if let Some(wt_tui::Seen(seen)) = seen.as_deref()
                && (seen.path != plan.revision.path
                    || seen.branch != plan.revision.branch
                    || seen.head != plan.revision.head)
            {
                return Err(wt_app_core::host_errors::stale(
                    "checkout changed since the removal menu was shown",
                ));
            }
            let changed = revision
                .as_ref()
                .is_some_and(|revision| *revision != current_revision);
            // The board authorizes no hazards. Any hazard, a deployed
            // stage, or a warning goes back to the user before anything runs.
            let review = !plan.hazards.is_empty() || plan.destroy_stage || warning.is_some();
            if changed || (revision.is_none() && (force || review)) {
                let next_force = !plan.hazards.is_empty();
                let mut lines = vec![
                    format!("{} ({})", plan.row.target.slug(), plan.row.target.branch),
                    if changed {
                        "Checkout or hazards changed since the previous confirmation."
                    } else {
                        "Current removal checks require confirmation."
                    }
                    .into(),
                ];
                if next_force {
                    lines.extend(removal_hazard_lines(
                        &plan.hazards,
                        dirty_file_count(board, &key),
                    ));
                    lines.extend(forced_stop_hook_line(ctx));
                }
                if plan.destroy_stage {
                    lines.push(format!("Destroy deployed stage {}", plan.row.target.stage));
                }
                lines.extend(plan.branch_note.clone());
                if let Some(warning) = warning {
                    lines.push(warning);
                }
                return Ok(modal(UiModal::Confirm {
                    action: ConfirmAction::Remove {
                        key,
                        force: next_force,
                        revision: Some(current_revision),
                        seen: None,
                    },
                    title: if changed {
                        "Review changed removal checks"
                    } else {
                        "Review removal hazards"
                    }
                    .into(),
                    lines,
                    cancel_key: Some('d'),
                }));
            }
            let job = wt_ops::commands::_destroy::start_remove(
                ctx,
                &plan.row,
                wt_ops::commands::_destroy::DestroyOptions {
                    force,
                    delete_branch: true,
                    landed: plan.landed,
                    destroy_stage: plan.destroy_stage,
                    expected_revision: Some(plan.revision.clone()),
                    removed_snapshot: Some(plan.removed_snapshot.clone()),
                },
            )
            .await?;
            // By `start_remove`'s contract the worker now holds the
            // checkout's lifecycle lock (or has finished), so no queued
            // whole-host job can take the checkout before the removal's
            // revision check. What follows is a wait for another process: it
            // must not keep a job slot or hold up work on other checkouts.
            if let Some(hold) = hold {
                hold.durable();
            }
            match wt_ops::commands::_destroy::wait_for_completion_or_shutdown(ctx, &job, shutdown)
                .await?
            {
                wt_ops::commands::_destroy::RemovalWait::Completed => {
                    Ok(message(format!("Removed {}", plan.row.target.slug())))
                }
                wt_ops::commands::_destroy::RemovalWait::ContinuesInBackground => Ok(UiReply {
                    message: format!(
                        "Removal job {job} continues in the background; use `wt logs` to follow it"
                    ),
                    outcome: Some(wt_tui::ReplyOutcome::Accepted(wt_runtime::Stamp::now())),
                    ..Default::default()
                }),
            }
        }
        UiAction::CleanupTargets { targets } => {
            let starts = lifecycle_ops::start_cleanup_targets_cached(ctx, &targets, github).await?;
            // Every selected row is now decided: its worker holds its
            // worktree's lifecycle lock, or nothing is running for it. What
            // follows is a wait on those workers, so whole-host work on
            // other checkouts may go on. A worker that may be running
            // without its lock keeps the exclusion.
            if let Some(hold) = hold
                && starts.unresolved().is_empty()
            {
                hold.durable();
            }
            Ok(message(starts.finish().await?))
        }
        UiAction::ToggleArchive { key, seen } => {
            if wt_core::is_remote_worktree_ledger_key(&key) {
                let row = board
                    .and_then(|board| board.rows.iter().find(|row| row.key == key))
                    .context("remote worktree metadata is still loading")?;
                require_live_host(board, row.host.as_deref())?;
            } else {
                let slug = checkout(ctx, board, &key).await?.slug;
                if FileLock::try_acquire(&ctx.config.paths.lock_dir, &slug, "archive probe")
                    .await?
                    .is_none()
                {
                    let op = board
                        .and_then(|board| board.rows.iter().find(|row| row.key == key))
                        .and_then(|row| row.busy.as_ref())
                        .map_or("busy".to_owned(), |busy| busy.label.clone());
                    bail!("{slug} is {op}; can't change archive state");
                }
            }
            let slug = key;
            let archived = ctx
                .database
                .call(move |store| {
                    // Flip only the state the board showed; a changed marker
                    // reopens the decision rather than undoing it. Restored
                    // rows return to the Inbox, as in TS.
                    let seen = seen.map(|wt_tui::Seen(seen)| seen);
                    match store.toggle_archived_seen(
                        &slug,
                        seen,
                        wt_sources::board_layout::ARCHIVED,
                    )? {
                        wt_store::SeenToggle::Set(archived) => Ok(archived),
                        wt_store::SeenToggle::Stale { current } => {
                            Err(wt_app_core::host_errors::stale(if current {
                                "row is already archived"
                            } else {
                                "row is no longer archived"
                            }))
                        }
                    }
                })
                .await?;
            Ok(message(if archived { "Archived" } else { "Restored" }))
        }
        UiAction::SetStatus {
            key,
            state,
            note,
            verify_after_merge,
            verify_in,
            seen,
        } => {
            let status = SetStatus {
                state,
                note,
                verify: verify_after_merge,
                verify_in,
                seen,
            };
            set_status(ctx, board, &key, status).await
        }
        UiAction::SetBase { key, base, seen } => set_base(ctx, &key, base, seen).await,
        UiAction::SetNotify { key, change, seen } => {
            crate::watch_actions::set_notify(ctx, &key, change, seen.0).await
        }
        UiAction::SetIssueOverride { key, issue_id } => {
            let value = issue_id.unwrap_or_default().trim().to_ascii_uppercase();
            if !value.is_empty()
                && !regex::Regex::new(r"^[A-Z][A-Z0-9]*-\d+$")
                    .expect("constant issue regex")
                    .is_match(&value)
            {
                bail!("Issue ID must look like ENG-123, or be empty for no issue");
            }
            let slug = checkout(ctx, board, &key).await?.slug;
            ctx.database
                .call(move |store| {
                    store.set_slug_issue_id(&slug, Some(&value))?;
                    Ok(())
                })
                .await?;
            Ok(message("Issue updated"))
        }
        UiAction::OpenUrl { key, kind } => {
            // The link is the one the board shows; nothing here depends on
            // the checkout still existing.
            let row = board
                .and_then(|board| board.rows.iter().find(|row| row.key == key))
                .context("worktree metadata is still loading")?;
            let url = match kind {
                UrlKind::PullRequest => row.pr_url.as_deref(),
                UrlKind::Issue => row.issue_url.as_deref().or(row.github_issue_url.as_deref()),
                UrlKind::PrimaryIssue => row.issue_url.as_deref(),
                UrlKind::StageOrDev => row.stage_url.as_deref().or(row.dev_url.as_deref()),
                UrlKind::Guide => row.guide.as_ref().map(|guide| guide.url.as_str()),
            }
            .context("no URL is available for this worktree")?;
            let url = if kind == UrlKind::PullRequest {
                wt_github::pull_request_open_url(url, ctx.config.github.pr_target)
            } else {
                url.to_owned()
            };
            wt_app_core::editor::open_url(ctx, &url).await?;
            Ok(message("Opened URL"))
        }
        UiAction::Session { .. } => unreachable!("session handoff is owned by the controller"),
    }
}

/// A remote row is only known to exist while its host's snapshot is live. A
/// restored, failed or still-connecting host shows last known rows, which
/// cannot justify a durable write keyed by them.
fn require_live_host(board: Option<&Board>, host: Option<&str>) -> Result<()> {
    let host = host.context("remote worktree has no host")?;
    let domains = board
        .and_then(|board| board.host_domains.get(host))
        .filter(|domains| !domains.is_empty())
        .with_context(|| format!("{host} is still connecting; try again once it is live"))?;
    // The connection must be live and current, and the host's own worktree
    // inventory must be live there too (not its restored cache).
    let connected = domains.get(&Domain::Host).is_some_and(|meta| {
        meta.provenance() == Provenance::Live && !matches!(meta.state(), SourceState::Failed(_))
    });
    let inventory = domains
        .get(&Domain::Git)
        .is_some_and(|meta| meta.provenance() == Provenance::Live);
    if !connected || !inventory {
        bail!("{host} is showing cached data; try again once it is live");
    }
    Ok(())
}

/// The checkout a special slot works in.
pub fn slot_path(ctx: &AppContext, target: wt_tui::SessionTarget) -> Result<std::path::PathBuf> {
    use wt_tui::SessionTarget;
    match target {
        SessionTarget::Main | SessionTarget::Manager => Ok(ctx.config.paths.main_clone.clone()),
        SessionTarget::WtSource => ctx
            .config
            .paths
            .wt_source
            .clone()
            .filter(|path| path.is_dir())
            .context("wt source checkout is unavailable"),
        SessionTarget::Dotfiles => Some(ctx.config.paths.dotfiles.clone())
            .filter(|path| path.is_dir())
            .context("dotfiles checkout is unavailable"),
        SessionTarget::Harness | SessionTarget::Shell | SessionTarget::Diff => {
            bail!("worktree targets are not slots")
        }
    }
}

async fn resolve_creation(ctx: &AppContext, input: &str) -> Result<wt_tui::CreatePlan> {
    let words = shlex::split(input).context("unterminated quote in new-worktree input")?;
    let matches = NewArgs::augment_args(clap::Command::new("new"))
        .try_get_matches_from(std::iter::once("new".to_owned()).chain(words))?;
    let args = NewArgs::from_arg_matches(&matches)?;
    let wt_ops::commands::new::Parsed { branch, title } =
        wt_ops::commands::new::parse_branch(ctx, &args.positionals.join(" "), &args, false)
            .await
            .map_err(anyhow::Error::msg)?;
    let existing = ctx
        .repository
        .inventory(&ctx.cancellation)
        .await?
        .into_iter()
        .find(|row| !row.is_main && row.target.branch == branch);
    Ok(wt_tui::CreatePlan {
        already_exists: existing.is_some(),
        key: existing
            .as_ref()
            .map(|row| wt_core::worktree_target_key(&row.target))
            .unwrap_or(lifecycle_ops::service(ctx)?.creation_key(&branch)),
        branch,
        base: args.base,
        install: !args.no_install && ctx.config.backend.kind == wt_config::BackendKind::GitWorktree,
        open: args.open && !args.no_open,
        github_issue: args.gh,
        title,
    })
}

async fn create_resolved(ctx: &AppContext, plan: wt_tui::CreatePlan) -> Result<UiReply> {
    let branch = plan.branch;
    let existing = ctx
        .repository
        .inventory(&ctx.cancellation)
        .await?
        .into_iter()
        .find(|row| !row.is_main && row.target.branch == branch);
    let expected = existing
        .as_ref()
        .map(|row| wt_core::worktree_target_key(&row.target))
        .unwrap_or(lifecycle_ops::service(ctx)?.creation_key(&branch));
    anyhow::ensure!(
        expected == plan.key,
        "Creation identity changed; submit the request again"
    );
    let reused = existing.is_some();
    let install = existing.is_none() && plan.install;
    let target = if let Some(row) = existing {
        row.target
    } else {
        let lookup = wt_ops::commands::new::IssueTitleLookup::start(ctx, &plan.title);
        let target = lifecycle_ops::service(ctx)?
            .create(
                &branch,
                CreateOptions {
                    base: plan.base,
                    fetch_origin: true,
                    run_install: false,
                },
                &ctx.cancellation,
            )
            .await?
            .target;
        // Creating from the TUI is the user's own request. The reply, and
        // the creations queued behind it, do not wait on the tracker: a
        // title still being read is saved when it arrives.
        lookup
            .record(ctx, target.slug(), plan.title, wt_store::TitleSource::User)
            .await;
        target
    };
    let mut setup_warning = None;
    if install && let Err(error) = start_install(ctx, &target).await {
        setup_warning = Some(format!("; dependency setup failed to start: {error:#}"));
    }
    if let Some(issue) = plan.github_issue {
        let slug = target.slug().to_owned();
        ctx.database
            .call(move |store| {
                store.set_slug_github_issue(&slug, Some(issue))?;
                Ok(())
            })
            .await?;
    }
    if plan.open {
        wt_app_core::editor::open(ctx, Path::new(&target.path)).await?;
    }
    let inventory = ctx.repository.inventory(&ctx.cancellation).await?;
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let mut placement = Board {
        rows: inventory
            .into_iter()
            .filter(|row| !row.is_main)
            .map(|row| wt_tui::BoardRow {
                key: wt_core::worktree_target_key(&row.target),
                slug: row.target.slug().to_owned(),
                branch: row.target.branch,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    wt_sources::board_layout::prepare(
        &mut placement,
        &state,
        &ctx.config.branch.base,
        ctx.config.ui.sort,
    );
    if let Some(section) =
        wt_sources::board_layout::section_for(&placement, &wt_core::worktree_target_key(&target))
    {
        ctx.database
            .call(move |store| {
                store.set_section_folded(&section, false)?;
                Ok(())
            })
            .await?;
    }
    Ok(UiReply {
        message: format!(
            "Created {}{}",
            target.slug(),
            setup_warning.unwrap_or_default()
        ),
        creation_reused: reused,
        select_when_visible: Some(wt_core::worktree_target_key(&target)),
        ..Default::default()
    })
}

async fn start_install(ctx: &AppContext, target: &wt_core::WorktreeTarget) -> Result<()> {
    wt_ops::commands::new::start_install(ctx, target)
        .await
        .map(|_| ())
}

/// What the status menu committed.
struct SetStatus {
    state: Option<String>,
    note: Option<String>,
    verify: Option<String>,
    verify_in: Option<wt_core::VerifyStage>,
    seen: Option<wt_tui::Seen<Option<wt_tui::StatusClaim>>>,
}

/// The claim a status menu shows of a stored status.
fn status_claim(work: &wt_store::WorkStatusRecord) -> wt_tui::StatusClaim {
    wt_tui::StatusClaim {
        state: work.state.clone(),
        note: work.note.clone(),
        verify_after_merge: work.verify_after_merge.clone(),
        verify_in: work
            .verify_in
            .as_deref()
            .and_then(wt_core::VerifyStage::parse),
    }
}

fn stale_status(current: Option<wt_tui::StatusClaim>) -> anyhow::Error {
    wt_app_core::host_errors::stale(format!(
        "status is now {}",
        current.map_or("unset".into(), |claim| claim.state)
    ))
}

async fn set_status(
    ctx: &AppContext,
    board: Option<&Board>,
    key: &str,
    status: SetStatus,
) -> Result<UiReply> {
    let SetStatus {
        state,
        note,
        verify,
        verify_in,
        seen,
    } = status;
    if verify
        .as_deref()
        .is_some_and(|steps| !steps.trim().is_empty())
        && verify_in.is_none()
    {
        anyhow::bail!("post-merge steps need a stage: staging or production");
    }
    let Checkout { slug, path } = checkout(ctx, board, key).await?;
    let state = state
        .map(|state| wt_core::resolve_work_state(&state).context("unknown work status"))
        .transpose()?;
    let head = run_git(ctx, &path, ["rev-parse", "--verify", "HEAD"])
        .await?
        .checked("git")?
        .stdout_text()
        .trim()
        .to_owned();
    let now = OffsetDateTime::now_utc();
    let at = now.format(&Rfc3339)?;
    // Verified on a row that owes checks closes them by the rule `wt status
    // verified` follows, through the same call: what is due where the board
    // shows the work has landed, else the earliest. The status changes only
    // once none remains.
    if state == Some(wt_core::WorkState::Verified) {
        let landing = board
            .and_then(|board| board.rows.iter().find(|row| row.key == key))
            .map_or(wt_core::Landing::NONE, |row| {
                wt_sources::watch_board::row_landing(row, ctx.config.branch.separate_production())
            });
        let mut verified = wt_core::WorkStatusRecord::new(wt_core::WorkState::Verified, at.clone());
        verified.note = note
            .as_deref()
            .map(wt_core::sanitize_work_note)
            .filter(|text| !text.is_empty());
        verified.sha = Some(head.clone());
        verified.by = Some("human".into());
        let evidence = verified.note.clone();
        let verified = serde_json::to_value(&verified)
            .and_then(serde_json::from_value::<wt_store::WorkStatusRecord>)
            .context("encode status record")?;
        let now_ms = i64::try_from(now.unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX);
        let (owner, witness) = (slug.clone(), seen.clone());
        let (closed, current) = ctx
            .database
            .call(move |store| {
                let mut current = None;
                let closed = wt_ops::status_checks::close_verified(
                    store,
                    &owner,
                    landing,
                    now_ms,
                    &verified,
                    evidence.as_deref(),
                    |work| {
                        current = work.map(status_claim);
                        witness
                            .as_ref()
                            .is_none_or(|wt_tui::Seen(seen)| current == *seen)
                    },
                )?;
                Ok((closed, current))
            })
            .await?;
        match closed {
            None => return Err(stale_status(current)),
            Some(wt_store::ChecksClosed::Closed {
                closed,
                remaining,
                record,
                ..
            }) => {
                if remaining.is_empty() {
                    return Ok(message("Work status updated"));
                }
                let lines = wt_ops::status_checks::checks_closed_lines(
                    &slug,
                    &closed,
                    &remaining,
                    Some(&record.state),
                    false,
                );
                return Ok(message(
                    lines
                        .iter()
                        .map(|line| line.trim())
                        .collect::<Vec<_>>()
                        .join("; "),
                ));
            }
            // No check is owed: an ordinary assertion, witnessed again below.
            Some(wt_store::ChecksClosed::Missing | wt_store::ChecksClosed::NotOwed) => {}
        }
    }
    let utc_offset_minutes =
        wt_app_core::display_time::local_utc_offset_minutes(wt_app_core::feeds::epoch_ms())
            .unwrap_or(0);
    let (displaced, started) = ctx
        .database
        .call(move |store| {
            let mut started = None;
            // The compare and the carry-over read the record under the
            // write's own transaction: `wt status` in another process can
            // otherwise land between them and be overwritten.
            let write =
                store.update_slug_work_status_local(&slug, utc_offset_minutes, |previous| {
                    // Another writer (often the worktree's agent) may have claimed a
                    // status since the menu opened. Never overwrite a claim unseen.
                    // The note and owed check are carried into the new claim, so a
                    // change to either is as unseen as a change of state.
                    if let Some(wt_tui::Seen(seen)) = &seen {
                        let current = previous.map(status_claim);
                        if current != *seen {
                            return Err(stale_status(current));
                        }
                    }
                    let Some(state) = state else {
                        return Ok(None);
                    };
                    let before = previous.and_then(wt_store::WorkStatusRecord::to_core);
                    let mut next = wt_core::WorkStatusRecord::new(state, at);
                    next.note = note
                        .map(|text| wt_core::sanitize_work_note(&text))
                        .filter(|text| !text.is_empty());
                    next.risk = before
                        .as_ref()
                        .filter(|_| state == wt_core::WorkState::Ready)
                        .and_then(|work| work.risk);
                    next.sha = Some(head);
                    next.by = Some("human".into());
                    // The menu edits the one check it showed: the first still
                    // owed. Steps set that stage's check and empty steps drop
                    // it; a check owed in the other stage is carried either way.
                    let edit = verify.map(|text| {
                        let steps = wt_core::sanitize_work_note(&text);
                        let shown = before
                            .as_ref()
                            .and_then(|work| work.verification().map(|(stage, _)| stage));
                        let stage = wt_core::VerifyStage::or_default(verify_in.or(shown));
                        // Steps edited here on a check an earlier pull request
                        // left owed are that check rewritten, not the next
                        // pull request's check beside it.
                        let left = before
                            .as_ref()
                            .and_then(|work| work.open_check(stage))
                            .filter(|check| check.left_for().is_some() && check.steps != steps);
                        if steps.is_empty() {
                            wt_ops::status_checks::CheckEdit::Drop { stage }
                        } else if left.is_some() {
                            wt_ops::status_checks::CheckEdit::Reword { stage, steps }
                        } else {
                            wt_ops::status_checks::CheckEdit::Owe {
                                stage,
                                steps,
                                lines: None,
                            }
                        }
                    });
                    wt_ops::status_checks::assert_checks(&mut next, before.as_ref(), edit);
                    // The menu neither shows nor edits a gate, so a status
                    // picked here keeps a merge gate and, by starting the
                    // work, clears one asserted on todo: as `wt status` does.
                    wt_ops::status_checks::assert_gate(&mut next, before.as_ref(), None);
                    started = wt_ops::status_checks::start_gate_notice(before.as_ref(), &next);
                    let stored = serde_json::to_value(&next)
                        .and_then(serde_json::from_value::<wt_store::WorkStatusRecord>)
                        .context("encode status record")?;
                    Ok(Some(stored))
                })??;
            Ok((write.displaced, started))
        })
        .await?;
    // Said like a kept check: nothing the pick changed goes unseen.
    let updated = match started {
        Some(notice) => format!("Work status updated; {notice}"),
        None => "Work status updated".to_owned(),
    };
    if displaced.is_empty() {
        return Ok(message(updated));
    }
    let kept = displaced
        .iter()
        .map(|kept| {
            format!(
                "the {} check of {} is still owed, as step {}",
                kept.stage.as_str(),
                kept.left.label(),
                kept.watch.id
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    Ok(message(format!("{updated}; {kept}")))
}

async fn set_base(
    ctx: &AppContext,
    key: &str,
    base: Option<String>,
    seen: Option<wt_tui::Seen<Option<String>>>,
) -> Result<UiReply> {
    wt_ops::fork_base::set(ctx, key, base, seen.map(|seen| seen.0)).await?;
    Ok(message("Fork base updated"))
}

fn ui_revision(revision: &wt_lifecycle::RemovalRevision) -> UiRemovalRevision {
    UiRemovalRevision {
        key: revision.key.clone(),
        path: revision.path.clone(),
        branch: revision.branch.clone(),
        head: revision.head.clone(),
        digest: revision.digest.clone(),
        hazards: revision.hazards.clone(),
        published_base: revision.published_base.clone(),
    }
}

/// Changed and untracked files on the row, from the prepared board, so the
/// confirm can count what would be lost as TS did.
fn dirty_file_count(board: Option<&Board>, key: &str) -> Option<u32> {
    let row = board?.rows.iter().find(|row| row.key == key)?;
    let count = row.git.tracked_changes? + row.git.untracked_files.unwrap_or(0);
    (count > 0).then_some(count)
}

/// Force-remove confirm lines in the TS style: work that disappears reads
/// "<what> will be lost."; any other hazard is its own sentence.
/// A confirmed hazard review removes as `--force` does, past a failing dev
/// `stop_command` too; said only where one is configured.
fn forced_stop_hook_line(ctx: &AppContext) -> Option<String> {
    ctx.config
        .dev_server
        .as_ref()
        .and_then(|dev| dev.stop_command.as_ref())
        .map(|_| "If the dev server's stop_command fails, its failure will be ignored.".to_owned())
}

fn removal_hazard_lines(hazards: &[String], dirty_files: Option<u32>) -> Vec<String> {
    // The lifecycle hazard does not count files; the board's facts do.
    let hazards = hazards
        .iter()
        .map(|hazard| match dirty_files {
            Some(count) if hazard == wt_lifecycle::UNCOMMITTED_HAZARD => {
                format!(
                    "{count} uncommitted change{}",
                    if count == 1 { "" } else { "s" }
                )
            }
            _ => hazard.clone(),
        })
        .collect::<Vec<_>>();
    let (lost, other): (Vec<_>, Vec<_>) = hazards.iter().partition(|hazard| {
        wt_lifecycle::is_lost_work_hazard(hazard) || hazard.contains(" uncommitted change")
    });
    let sentence = |text: &str| {
        let mut chars = text.chars();
        chars.next().map_or_else(String::new, |first| {
            format!("{}{}.", first.to_uppercase(), chars.as_str())
        })
    };
    let mut lines = Vec::new();
    if !lost.is_empty() {
        let joined = lost
            .iter()
            .map(|hazard| hazard.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(sentence(&format!("{joined} will be lost")));
    }
    lines.extend(other.into_iter().map(|hazard| sentence(hazard)));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_hazards_read_as_sentences() {
        assert_eq!(
            removal_hazard_lines(
                &[
                    "uncommitted changes".into(),
                    "1 unpushed commit".into(),
                    "still owes: check: open the page (in staging)".into(),
                ],
                None,
            ),
            [
                "Uncommitted changes, 1 unpushed commit will be lost.",
                "Still owes: check: open the page (in staging).",
            ]
        );
        assert_eq!(
            removal_hazard_lines(&["3 unpushed commits".into()], None),
            ["3 unpushed commits will be lost."]
        );
        assert_eq!(
            removal_hazard_lines(&["uncommitted changes".into()], Some(1)),
            ["1 uncommitted change will be lost."]
        );
    }

    fn status(
        state: Option<String>,
        note: Option<String>,
        verify: Option<String>,
        verify_in: Option<wt_core::VerifyStage>,
        seen: Option<wt_tui::Seen<Option<wt_tui::StatusClaim>>>,
    ) -> SetStatus {
        SetStatus {
            state,
            note,
            verify,
            verify_in,
            seen,
        }
    }

    /// The menu shows one check and edits it where it stands. A check an
    /// earlier pull request left owed stays that pull request's when its
    /// steps are rewritten here, and no step is set beside it.
    #[tokio::test]
    async fn steps_edited_in_the_menu_rewrite_a_left_check_in_place() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let row = wt_ops::commands::resolve::resolve_named_worktree(ctx, "one")
            .await
            .unwrap();
        let key = wt_core::worktree_target_key(&row.target);
        let ready = |steps: &str| {
            status(
                Some("ready".into()),
                None,
                Some(steps.into()),
                Some(wt_core::VerifyStage::Staging),
                None,
            )
        };
        set_status(ctx, None, &key, ready("open the page"))
            .await
            .unwrap();
        ctx.database
            .call(|store| Ok(store.leave_checks("one", &wt_core::LeftFor::Pr(7))?))
            .await
            .unwrap();
        let reply = set_status(ctx, None, &key, ready("open the page twice"))
            .await
            .unwrap();
        assert_eq!(reply.message, "Work status updated");
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        let check = &state["slugs"]["one"]["work"]["checks"]["staging"];
        assert_eq!(check["steps"], "open the page twice");
        assert_eq!(check["forPr"], 7);
        assert!(state["watches"].as_array().is_none_or(Vec::is_empty));
    }

    /// A pick in the menu starts work a gate on todo held back, and says
    /// so; a merge gate parked on todo is kept through the same picks.
    #[tokio::test]
    async fn a_pick_clears_a_start_gate_with_a_notice_and_keeps_a_merge_gate() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let row = wt_ops::commands::resolve::resolve_named_worktree(ctx, "one")
            .await
            .unwrap();
        let key = wt_core::worktree_target_key(&row.target);
        let gated = |state: wt_core::WorkState, gate: &'static str| {
            ctx.database.call(move |store| {
                let mut record = wt_core::WorkStatusRecord::new(state, "2026-11-27T12:00:00Z");
                wt_ops::status_checks::assert_gate(&mut record, None, Some(gate.into()));
                let stored: wt_store::WorkStatusRecord =
                    serde_json::from_value(serde_json::to_value(&record)?)?;
                store.set_slug_work_status("one", Some(&stored))?;
                Ok(())
            })
        };
        let key = &key;
        let pick = |state: &'static str| async move {
            set_status(
                ctx,
                None,
                key,
                status(Some(state.into()), None, None, None, None),
            )
            .await
            .unwrap()
            .message
        };
        let gate = || async {
            ctx.database
                .call(|store| Ok(store.read_wt_state()?))
                .await
                .unwrap()["slugs"]["one"]["work"]["blockedOn"]
                .as_str()
                .map(str::to_owned)
        };
        gated(wt_core::WorkState::Todo, "secrets land")
            .await
            .unwrap();
        assert_eq!(
            pick("working").await,
            "Work status updated; start gate cleared (was: secrets land)"
        );
        assert_eq!(gate().await, None);

        gated(wt_core::WorkState::Ready, "the release")
            .await
            .unwrap();
        for state in ["todo", "working", "ready"] {
            assert_eq!(pick(state).await, "Work status updated", "{state}");
            assert_eq!(gate().await.as_deref(), Some("the release"), "{state}");
        }
    }

    #[tokio::test]
    async fn human_status_preserves_verification_until_explicitly_cleared() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let row = wt_ops::commands::resolve::resolve_named_worktree(&fixture.ctx, "one")
            .await
            .unwrap();
        let key = wt_core::worktree_target_key(&row.target);
        set_status(
            &fixture.ctx,
            None,
            &key,
            status(
                Some("ready".into()),
                Some("checked locally".into()),
                Some("STEPS: check deployed version".into()),
                Some(wt_core::VerifyStage::Production),
                None,
            ),
        )
        .await
        .unwrap();
        // A menu that showed an older claim is refused without writing.
        let error = set_status(
            &fixture.ctx,
            None,
            &key,
            status(
                Some("working".into()),
                None,
                None,
                None,
                Some(wt_tui::Seen(Some(wt_tui::StatusClaim {
                    state: "review".into(),
                    note: None,
                    verify_after_merge: None,
                    verify_in: None,
                }))),
            ),
        )
        .await
        .unwrap_err();
        assert!(wt_app_core::host_errors::error_reply(&error).stale);
        // Same state, but the owed check changed since: still unseen.
        let error = set_status(
            &fixture.ctx,
            None,
            &key,
            status(
                Some("working".into()),
                None,
                None,
                None,
                Some(wt_tui::Seen(Some(wt_tui::StatusClaim {
                    state: "ready".into(),
                    note: Some("checked locally".into()),
                    verify_after_merge: Some("STEPS: older steps".into()),
                    verify_in: None,
                }))),
            ),
        )
        .await
        .unwrap_err();
        assert!(wt_app_core::host_errors::error_reply(&error).stale);
        set_status(
            &fixture.ctx,
            None,
            &key,
            status(
                Some("working".into()),
                None,
                None,
                None,
                Some(wt_tui::Seen(Some(wt_tui::StatusClaim {
                    state: "ready".into(),
                    note: Some("checked locally".into()),
                    verify_after_merge: Some("STEPS: check deployed version".into()),
                    verify_in: Some(wt_core::VerifyStage::Production),
                }))),
            ),
        )
        .await
        .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert_eq!(
            state["slugs"]["one"]["work"]["verifyAfterMerge"],
            "STEPS: check deployed version"
        );
        assert_eq!(state["slugs"]["one"]["work"]["verifyIn"], "production");
        // Steps without a stage are refused rather than guessed.
        assert!(
            set_status(
                &fixture.ctx,
                None,
                &key,
                status(
                    Some("ready".into()),
                    None,
                    Some("other steps".into()),
                    None,
                    None,
                ),
            )
            .await
            .is_err()
        );
        set_status(
            &fixture.ctx,
            None,
            &key,
            status(Some("ready".into()), None, Some(String::new()), None, None),
        )
        .await
        .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(
            state["slugs"]["one"]["work"]
                .get("verifyAfterMerge")
                .is_none()
        );
        // The menu edits one stage's check and carries the other, by the
        // rule `wt status` uses.
        let set = |state: &'static str, steps: Option<&'static str>, stage| {
            let (ctx, key) = (&fixture.ctx, key.clone());
            async move {
                set_status(
                    ctx,
                    None,
                    &key,
                    status(
                        Some(state.into()),
                        None,
                        steps.map(str::to_owned),
                        stage,
                        None,
                    ),
                )
                .await
                .unwrap();
                ctx.database
                    .call(|store| Ok(store.read_wt_state()?))
                    .await
                    .unwrap()["slugs"]["one"]["work"]["checks"]
                    .clone()
            }
        };
        set(
            "ready",
            Some("1. staging"),
            Some(wt_core::VerifyStage::Staging),
        )
        .await;
        let both = set(
            "ready",
            Some("1. production"),
            Some(wt_core::VerifyStage::Production),
        )
        .await;
        assert_eq!(both["staging"]["steps"], "1. staging");
        assert_eq!(both["production"]["steps"], "1. production");
        assert_eq!(set("working", None, None).await, both);
        // Emptied steps drop the check the menu showed: the first one.
        let left = set("working", Some(""), None).await;
        assert!(left.get("staging").is_none(), "{left}");
        assert_eq!(left["production"]["steps"], "1. production");
        assert_eq!(set("verified", None, None).await, serde_json::json!({}));

        // Verified follows the rule `wt status verified` does. Nothing is
        // due while the work has not landed, so the earliest check closes
        // and the state stays until none remains.
        let work = || async {
            fixture
                .ctx
                .database
                .call(|store| Ok(store.read_wt_state()?))
                .await
                .unwrap()["slugs"]["one"]["work"]
                .clone()
        };
        let owe_both = || async {
            set(
                "ready",
                Some("1. staging"),
                Some(wt_core::VerifyStage::Staging),
            )
            .await;
            set(
                "ready",
                Some("1. production"),
                Some(wt_core::VerifyStage::Production),
            )
            .await;
        };
        let verified = |note: &'static str, seen| {
            status(Some("verified".into()), Some(note.into()), None, None, seen)
        };
        owe_both().await;
        let reply = set_status(&fixture.ctx, None, &key, verified("saw staging", None))
            .await
            .unwrap();
        assert_eq!(
            reply.message,
            "✓ one closed the check in staging: 1. staging; still owes the check in production: the status stays ready until it is closed"
        );
        let left = work().await;
        assert_eq!(left["state"], "ready");
        assert!(left["checks"].get("staging").is_none(), "{left}");
        assert_eq!(left["checks"]["production"]["steps"], "1. production");
        // A menu that showed another claim closes nothing.
        let unseen = wt_tui::Seen(Some(wt_tui::StatusClaim {
            state: "review".into(),
            note: None,
            verify_after_merge: None,
            verify_in: None,
        }));
        let error = set_status(&fixture.ctx, None, &key, verified("unseen", Some(unseen)))
            .await
            .unwrap_err();
        assert!(wt_app_core::host_errors::error_reply(&error).stale);
        assert_eq!(work().await, left);
        // Where the board shows the work in production both checks are
        // due: both close, and only then is the row verified.
        owe_both().await;
        let board = Board {
            rows: vec![wt_tui::BoardRow {
                key: key.clone(),
                git: wt_tui::GitPresentation {
                    landed_on: Some(wt_tui::LandingKind::Production),
                    ..Default::default()
                },
                ..Default::default()
            }],
            ..Board::default()
        };
        set_status(&fixture.ctx, Some(&board), &key, verified("saw both", None))
            .await
            .unwrap();
        let done = work().await;
        assert_eq!(done["state"], "verified");
        assert_eq!(done["note"], "saw both");
        assert_eq!(done["checks"], serde_json::json!({}));
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn board_removal_is_witnessed_and_hazards_return_for_review() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let row = wt_ops::commands::resolve::resolve_named_worktree(&fixture.ctx, "one")
            .await
            .unwrap();
        let key = wt_core::worktree_target_key(&row.target);
        let path = row.target.path.clone();
        let head = run_git(
            &fixture.ctx,
            Path::new(&path),
            ["rev-parse", "--verify", "HEAD"],
        )
        .await
        .unwrap()
        .checked("git")
        .unwrap()
        .stdout_text()
        .trim()
        .to_owned();
        let seen = |head: &str| {
            Some(Box::new(wt_tui::Seen(wt_tui::RemovalSeen {
                path: path.clone(),
                branch: "feature/one".into(),
                head: head.into(),
            })))
        };
        let remove = |revision, seen| UiAction::Remove {
            key: key.clone(),
            force: false,
            revision,
            seen,
        };

        // A commit with neither a reviewed revision nor a board witness is refused.
        let error = execute(&fixture.ctx, remove(None, None), None, None)
            .await
            .unwrap_err();
        assert!(!wt_app_core::host_errors::error_reply(&error).stale);
        assert!(Path::new(&path).exists());

        // The head moved after the board showed the row: the menu reopens.
        let error = execute(&fixture.ctx, remove(None, seen("moved")), None, None)
            .await
            .unwrap_err();
        assert!(wt_app_core::host_errors::error_reply(&error).stale);
        assert!(Path::new(&path).exists());

        // Uncommitted work appeared after the clean board: nothing is removed,
        // and the exact hazards come back as a confirmation.
        std::fs::write(Path::new(&path).join("scratch.txt"), "work\n").unwrap();
        let reply = execute(&fixture.ctx, remove(None, seen(&head)), None, None)
            .await
            .unwrap();
        let Some(UiModal::Confirm {
            action:
                ConfirmAction::Remove {
                    force,
                    revision,
                    seen,
                    ..
                },
            lines,
            ..
        }) = reply.modal
        else {
            panic!("hazards must be reviewed before removal");
        };
        assert!(force);
        assert!(seen.is_none());
        assert_eq!(
            revision.expect("review carries the reviewed revision").head,
            head
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Uncommitted changes")),
            "{lines:?}"
        );
        assert!(Path::new(&path).exists());
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn failed_removal_dismissal_requires_its_witness_and_an_absent_checkout() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let listed = wt_ops::commands::resolve::resolve_named_worktree(&fixture.ctx, "one")
            .await
            .unwrap();
        let listed_key = wt_core::worktree_target_key(&listed.target);
        let listed_path = listed.target.path.clone();
        let gone = fixture._root.path().join("gone");
        let gone_path = gone.to_string_lossy().into_owned();
        let ctx = &fixture.ctx;
        let record = |key: String, path: String, branch: &'static str| async move {
            ctx.database
                .call(move |store| {
                    store.begin_removal(&key, "1-a", &path, branch)?;
                    store.finish_removal(&key, "1-a", Some("permission denied"))?;
                    Ok(())
                })
                .await
                .unwrap();
        };
        record("gone".into(), gone_path.clone(), "feature/gone").await;
        record(listed_key.clone(), listed_path.clone(), "feature/one").await;
        let dismiss =
            |key: &str, job: &str, path: &str, branch: &str| UiAction::DismissFailedRemoval {
                key: key.into(),
                seen: wt_tui::Seen(wt_tui::FailedRemovalSeen {
                    job_id: job.into(),
                    path: path.into(),
                    branch: branch.into(),
                }),
            };
        let removals = || async {
            fixture
                .ctx
                .database
                .call(|store| Ok(store.read_wt_state()?["removals"].clone()))
                .await
                .unwrap()
        };
        let refused = |action: UiAction| async {
            let error = execute(&fixture.ctx, action, None, None).await.unwrap_err();
            assert!(
                wt_app_core::host_errors::error_reply(&error).stale,
                "{error:#}"
            );
        };

        // Another job than the one the menu showed writes nothing.
        refused(dismiss("gone", "0-z", &gone_path, "feature/gone")).await;
        // A leftover with files in it keeps the record: wt deletes only an
        // empty one.
        std::fs::create_dir(&gone).unwrap();
        std::fs::write(gone.join("left.txt"), "unchecked").unwrap();
        refused(dismiss("gone", "1-a", &gone_path, "feature/gone")).await;
        std::fs::remove_file(gone.join("left.txt")).unwrap();
        // A checkout Git still lists is reviewed through normal removal.
        refused(dismiss(&listed_key, "1-a", &listed_path, "feature/one")).await;
        let state = removals().await;
        assert_eq!(state["gone"]["error"], "permission denied");
        assert_eq!(state[listed_key.as_str()]["error"], "permission denied");

        execute(
            &fixture.ctx,
            dismiss("gone", "1-a", &gone_path, "feature/gone"),
            None,
            None,
        )
        .await
        .unwrap();
        let state = removals().await;
        assert!(state["gone"].is_null());
        // The empty leftover a removal that failed after teardown leaves goes.
        assert!(!gone.exists());
        assert!(!state[listed_key.as_str()].is_null());
        assert!(Path::new(&listed_path).exists());
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn fork_picker_rejects_cycles_and_keeps_a_real_merge_base() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let rows = fixture
            .ctx
            .repository
            .inventory(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let key = |slug: &str| {
            wt_core::worktree_target_key(
                &rows
                    .iter()
                    .find(|row| row.target.slug() == slug)
                    .unwrap()
                    .target,
            )
        };
        set_base(&fixture.ctx, &key("one"), Some("feature/two".into()), None)
            .await
            .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert_eq!(state["slugs"]["one"]["baseBranch"], "feature/two");
        assert_eq!(state["slugs"]["one"]["baseSha"].as_str().unwrap().len(), 40);
        assert!(
            set_base(&fixture.ctx, &key("two"), Some("feature/one".into()), None)
                .await
                .unwrap_err()
                .to_string()
                .contains("not an eligible fork base")
        );
        assert!(
            set_base(&fixture.ctx, &key("one"), Some("missing".into()), None)
                .await
                .is_err()
        );
        let after = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert_eq!(
            after["slugs"]["one"]["baseSha"],
            state["slugs"]["one"]["baseSha"]
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn clearing_issue_from_ui_persists_explicit_none_and_stale_keys_refuse_writes() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let row = wt_ops::commands::resolve::resolve_named_worktree(&fixture.ctx, "one")
            .await
            .unwrap();
        execute(
            &fixture.ctx,
            UiAction::SetIssueOverride {
                key: wt_core::worktree_target_key(&row.target),
                issue_id: None,
            },
            None,
            None,
        )
        .await
        .unwrap();
        let state = fixture
            .ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert_eq!(state["slugs"]["one"]["issueId"], "");
        assert!(
            execute(
                &fixture.ctx,
                UiAction::SetTitle {
                    key: "missing".into(),
                    title: "new".into()
                },
                None,
                None
            )
            .await
            .is_err()
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn toggles_refuse_a_state_the_user_did_not_see() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let row = wt_ops::commands::resolve::resolve_named_worktree(&fixture.ctx, "one")
            .await
            .unwrap();
        let key = wt_core::worktree_target_key(&row.target);
        let archive = |seen| UiAction::ToggleArchive {
            key: key.clone(),
            seen: Some(wt_tui::Seen(seen)),
        };
        let archived = |ctx: &AppContext| {
            let key = key.clone();
            let database = ctx.database.clone();
            async move {
                database
                    .call(move |store| Ok(store.read_archived_keys()?.contains(&key)))
                    .await
                    .unwrap()
            }
        };
        execute(&fixture.ctx, archive(false), None, None)
            .await
            .unwrap();
        assert!(archived(&fixture.ctx).await);
        // A second board that still showed it unarchived must not undo it.
        let error = execute(&fixture.ctx, archive(false), None, None)
            .await
            .unwrap_err();
        assert!(wt_app_core::host_errors::error_reply(&error).stale);
        assert!(archived(&fixture.ctx).await);
        assert!(
            fixture
                .ctx
                .database
                .call(|store| Ok(store.is_section_folded(wt_sources::board_layout::ARCHIVED)?))
                .await
                .unwrap(),
            "archiving folds the archive section in the same write"
        );
        execute(&fixture.ctx, archive(true), None, None)
            .await
            .unwrap();
        assert!(!archived(&fixture.ctx).await);

        let paused = |ctx: &AppContext| {
            let database = ctx.database.clone();
            async move {
                database
                    .call(|store| {
                        let state = store.read_wt_state()?;
                        Ok((
                            state["slugs"]["one"]["automationsPaused"].as_bool() == Some(true),
                            state["automationsPaused"].as_bool() == Some(true),
                        ))
                    })
                    .await
                    .unwrap()
            }
        };
        for key in [Some(key.clone()), None] {
            let toggle = |seen| UiAction::ToggleAutomations {
                key: key.clone(),
                seen: Some(wt_tui::Seen(seen)),
            };
            let read = |state: (bool, bool)| if key.is_some() { state.0 } else { state.1 };
            execute(&fixture.ctx, toggle(false), None, None)
                .await
                .unwrap();
            assert!(read(paused(&fixture.ctx).await));
            let error = execute(&fixture.ctx, toggle(false), None, None)
                .await
                .unwrap_err();
            assert!(wt_app_core::host_errors::error_reply(&error).stale);
            assert!(read(paused(&fixture.ctx).await), "a stale toggle resumed");
            execute(&fixture.ctx, toggle(true), None, None)
                .await
                .unwrap();
            assert!(!read(paused(&fixture.ctx).await));
        }
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_checkout_the_board_lists_is_resolved_without_asking_git() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let existing = fixture.ctx.config.paths.worktree_root.join("one");
        let row = |key: &str, path: &Path, host: Option<&str>| wt_tui::BoardRow {
            key: key.into(),
            slug: key.into(),
            path: path.to_string_lossy().into_owned(),
            host: host.map(str::to_owned),
            ..Default::default()
        };
        // What a failed removal can leave: the directory, without its
        // `.git`, inside some other repository.
        let leftover = fixture.ctx.config.paths.main_clone.join("leftover");
        std::fs::create_dir_all(&leftover).unwrap();
        // Git inventory knows none of these keys, so an answer can only have
        // come from the board, and a refusal only from Git.
        let board = Board {
            rows: vec![
                row("listed", &existing, None),
                row("gone", &existing.join("missing"), None),
                row("elsewhere", &existing, Some("builder")),
                row("leftover", &leftover, None),
                wt_tui::BoardRow {
                    removal: Some(wt_tui::RemovalView::default()),
                    ..row("removing", &existing, None)
                },
            ],
            ..Default::default()
        };
        let found = checkout(&fixture.ctx, Some(&board), "listed")
            .await
            .unwrap();
        assert_eq!(found.slug, "listed");
        assert_eq!(found.path, existing);
        for key in ["gone", "elsewhere", "unlisted", "leftover", "removing"] {
            let error = checkout(&fixture.ctx, Some(&board), key)
                .await
                .err()
                .unwrap_or_else(|| panic!("{key} must be decided by Git inventory"));
            assert!(
                error.to_string().contains("worktree disappeared"),
                "{error:#}"
            );
        }
        // A status set on the leftover would otherwise record the HEAD of
        // the repository that encloses it.
        let error = set_status(
            &fixture.ctx,
            Some(&board),
            "leftover",
            status(Some("working".into()), None, None, None, None),
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("worktree disappeared"),
            "{error:#}"
        );
        // Without a board, Git answers as before.
        let real = checkout(&fixture.ctx, None, "one").await.unwrap();
        assert_eq!(real.slug, "one");
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_status_picked_in_the_menu_keeps_the_merge_gate_until_the_work_ends() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let pick = |state: &str| status(Some(state.into()), None, None, None, None);
        set_status(&fixture.ctx, None, "one", pick("ready"))
            .await
            .unwrap();
        // As `wt status ready --blocked-on` records it.
        fixture
            .ctx
            .database
            .call(|store| {
                store
                    .update_slug_work_status_local("one", 0, |previous| {
                        let mut gated = previous.cloned().expect("status was just set");
                        gated.blocked_on = Some("old mobile builds are cut off".into());
                        Ok::<_, anyhow::Error>(Some(gated))
                    })?
                    .map(|_| ())
            })
            .await
            .unwrap();
        let gate = |fixture: &wt_app_core::test_support::CommandFixture| {
            let database = fixture.ctx.database.clone();
            async move {
                let state = database
                    .call(|store| Ok(store.read_wt_state()?))
                    .await
                    .unwrap();
                state["slugs"]["one"]["work"]["blockedOn"]
                    .as_str()
                    .map(str::to_owned)
            }
        };
        assert_eq!(
            gate(&fixture).await.as_deref(),
            Some("old mobile builds are cut off")
        );
        for state in ["working", "review", "ready"] {
            set_status(&fixture.ctx, None, "one", pick(state))
                .await
                .unwrap();
            assert_eq!(
                gate(&fixture).await.as_deref(),
                Some("old mobile builds are cut off"),
                "{state} is not about the gate"
            );
        }
        // Dropped ends the work the gate held back.
        set_status(&fixture.ctx, None, "one", pick("dropped"))
            .await
            .unwrap();
        assert_eq!(gate(&fixture).await, None);
        fixture.close().await.unwrap();
    }

    #[test]
    fn remote_archive_requires_the_hosts_live_data() {
        use wt_runtime::{SourceSnapshot, merge_domains};
        let live = |domain| {
            SourceSnapshot::test_live(Some(()), SourceState::Ready, domain)
                .domains()
                .clone()
        };
        let mut board = Board::default();
        assert!(require_live_host(Some(&board), Some("devbox")).is_err());
        // Restored host cache: last known rows, never authority for a write.
        let mut restored = SourceSnapshot::test_restored((), Domain::Host, 1)
            .domains()
            .clone();
        merge_domains(&mut restored, &live(Domain::Git));
        board.host_domains.insert("devbox".into(), restored);
        assert!(require_live_host(Some(&board), Some("devbox")).is_err());
        // Connected, but the host itself still shows its restored inventory.
        let mut connected = live(Domain::Host);
        merge_domains(
            &mut connected,
            SourceSnapshot::test_restored((), Domain::Git, 1).domains(),
        );
        board.host_domains.insert("devbox".into(), connected);
        assert!(require_live_host(Some(&board), Some("devbox")).is_err());
        let mut current = live(Domain::Host);
        merge_domains(&mut current, &live(Domain::Git));
        board.host_domains.insert("devbox".into(), current);
        require_live_host(Some(&board), Some("devbox")).unwrap();
        assert!(require_live_host(Some(&board), None).is_err());
    }
}
