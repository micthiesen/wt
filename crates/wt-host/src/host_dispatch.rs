//! Controller routing and device-local effects.
use crate::host_service::HostService;
use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;
use wt_app_core::context::AppContext;
use wt_tui::{SessionTarget, UiAction, UiReply};

pub async fn execute(
    context: &AppContext,
    local: &HostService,
    command: UiAction,
    replies: &crate::controller::RequestReplies,
    shutdown: &CancellationToken,
    hold: &wt_app_core::lanes::LaneHold,
) -> Result<UiReply> {
    let selected_context = context.for_action(&command)?;
    let context = &selected_context;
    if let UiAction::CleanupTargets { targets } = command {
        return Ok(crate::fleet_cleanup::cleanup_targets(local, targets, hold).await);
    }
    let (host, action, _) = wt_app_core::host_routing::resolve(command)?;
    if let Some(host) = host {
        bail!("host {host:?} is no longer configured");
    }
    if let UiAction::SetPerf {
        active,
        continuous,
        refresh,
    } = action
    {
        set_perf(local, active, continuous, refresh);
        return Ok(UiReply::default());
    }
    if let UiAction::SetHistoryActive { active } = action {
        local.sources.history.set_active(active);
        return Ok(UiReply::default());
    }
    if let UiAction::SetAttentionSeen { at_ms } = action {
        let effect = action.effect(&wt_tui::Board::default());
        let result = local
            .context
            .database
            .call(move |store| {
                store.set_attention_seen(at_ms)?;
                Ok(())
            })
            .await
            .map(|()| {
                crate::host_service::complete_local(
                    &effect,
                    UiReply {
                        message: "Marked attention seen".into(),
                        ..Default::default()
                    },
                )
            });
        local.sources.metadata.refresh();
        return result;
    }
    if let UiAction::PerfInvestigate { report } = action {
        if report.iter().all(|line| line.trim().is_empty()) {
            return Ok(UiReply {
                message: "No perf sample yet".into(),
                ..Default::default()
            });
        }
        if !context
            .config
            .paths
            .wt_source
            .as_ref()
            .is_some_and(|path| path.is_dir())
        {
            return Ok(UiReply {
                message: "Investigate needs a wt checkout: set paths.wt_source".into(),
                failed: true,
                ..Default::default()
            });
        }
        let sent = local
            .execute(UiAction::RunAction {
                surface: wt_tui::ActionSurface::Slot {
                    target: SessionTarget::WtSource,
                },
                id: crate::action_palette::CUSTOM_ID.into(),
                arg: None,
                extras: perf_investigation_prompt(&report),
                seen: None,
            })
            .await
            .context("send the perf snapshot to the wt session")?;
        if sent.failed {
            return Ok(sent);
        }
        let prepared =
            wt_app_core::harness::ui_session(context, None, SessionTarget::WtSource).await?;
        return handoff(local, prepared, replies, shutdown, None).await;
    }
    if let UiAction::SelectSession { selection } = action {
        // The session and its switch-key state come from one resolution of
        // the target.
        let (prepared, navigation) =
            wt_app_core::harness::enter_selected_session(context, &selection).await?;
        return handoff(local, prepared, replies, shutdown, Some(navigation)).await;
    }
    if let UiAction::EnterHarness { key, harness } = action {
        // Every harness, Claude included, opens its own slot on the row.
        let (prepared, navigation) = wt_app_core::harness::enter_session(
            context,
            Some(key),
            SessionTarget::Harness,
            Some(harness),
        )
        .await?;
        return handoff(local, prepared, replies, shutdown, Some(navigation)).await;
    }
    if let UiAction::Session { key, target } = action {
        let (prepared, navigation) =
            wt_app_core::harness::enter_session(context, key, target, None).await?;
        return handoff(local, prepared, replies, shutdown, Some(navigation)).await;
    }
    if wt_app_core::host_routing::controller_owned(&action) {
        let snapshot = local.sources.board.snapshot();
        let empty = wt_tui::Board::default();
        let effect = action.effect(snapshot.data().map_or(&empty, |board| board.as_ref()));
        let result = crate::controller_actions::execute(
            context,
            action,
            snapshot.data().map(|board| board.as_ref()),
            // The controller owns no GitHub leaf; these actions act on
            // local presentation and durable state only.
            None,
        )
        .await
        .map(|reply| crate::host_service::complete_local(&effect, reply));
        // A failed local write may have partially changed durable metadata.
        local.sources.metadata.refresh();
        return result;
    }
    let mut created_placement = None;
    let action = if let UiAction::Create { input, placement } = action {
        // Resolving identity has not accepted a filesystem mutation. It must
        // remain cancellable even though the outer user request is Create.
        let preparation = local.execute(UiAction::ResolveCreation { input });
        let prepared = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(UiReply::no_change("Creation cancelled before checkout started")),
            prepared = preparation => prepared?,
        };
        if prepared.failed {
            return Ok(prepared);
        }
        let plan = prepared
            .creation_plan
            .context("host did not resolve creation identity")?;
        let key = plan.key.clone();
        if !replies
            .prepare_creation(key.clone(), plan.already_exists, shutdown)
            .await?
        {
            return Ok(UiReply::no_change(
                "Creation cancelled before checkout started",
            ));
        }
        if !plan.already_exists {
            created_placement = placement.map(|placement| (key, placement));
        }
        UiAction::CreateResolved { plan }
    } else {
        action
    };
    let mut reply = local
        .execute_with_shutdown(action, Some(shutdown), Some(hold))
        .await?;
    if !reply.failed
        && !reply.creation_reused
        && let Some((key, placement)) = created_placement
    {
        let snapshot = local.sources.board.snapshot();
        match crate::creation_placement::accept(
            context,
            snapshot.data().map(|board| board.as_ref()),
            key,
            placement,
        )
        .await
        {
            Ok(accepted) => {
                // The checkout and layout are accepted. Closing the board
                // must not turn them into a failed creation or block its drain.
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {}
                    result = replies.send(UiReply {
                        creation_placement: Some(accepted),
                        ..Default::default()
                    }) => {
                        if let Err(error) = result {
                            tracing::debug!(%error, "creation layout accepted after the terminal closed");
                        }
                    }
                }
                local.sources.metadata.refresh();
            }
            Err(error) => {
                // The checkout exists. Report the layout failure without
                // turning an accepted creation into a retry of that write.
                tracing::warn!(error = %format!("{error:#}"), "created worktree could not keep the requested position");
                reply
                    .message
                    .push_str(&format!("; section placement failed: {error:#}"));
                reply.notice = true;
            }
        }
    }
    Ok(reply)
}

/// Hand the terminal to a session. When the session gives it back, reread
/// the session inventory at once: its glyphs on the board the user returns to
/// would otherwise be as old as the inventory's poll interval.
async fn handoff(
    local: &HostService,
    prepared: wt_app_core::harness::PreparedSession,
    replies: &crate::controller::RequestReplies,
    shutdown: &CancellationToken,
    navigation: Option<wt_app_core::harness::SessionNavigation<'_>>,
) -> Result<UiReply> {
    let result =
        crate::controller::handoff_navigable(prepared, replies, shutdown, navigation).await;
    local.sources.sessions.inventory.refresh();
    result
}

fn set_perf(local: &HostService, active: bool, continuous: bool, refresh: bool) {
    local.sources.perf.set_active(active);
    local.sources.perf.set_continuous(continuous);
    if refresh {
        local.sources.perf.refresh();
    }
}

/// Apply which read-only views the terminal has open. The terminal publishes
/// its whole view state and the newest value wins, so applying one twice or
/// skipping an intermediate one is harmless. `perf_revision` is the last
/// revision applied; a newer one asks for a sample.
pub fn apply_views(local: &HostService, views: wt_tui::ViewState, perf_revision: &mut u64) {
    let refresh = views.perf_revision != *perf_revision;
    *perf_revision = views.perf_revision;
    local.sources.history.set_active(views.history);
    set_perf(local, views.perf, views.perf_continuous, refresh);
    let selected = views
        .selected
        .as_ref()
        .filter(|row| row.host.is_none())
        .map(|row| (row.key.clone(), row.input));
    local.sources.selected.send_if_modified(|current| {
        let changed = *current != selected;
        *current = selected;
        changed
    });
}

/// The TS perf overlay's investigation prompt followed by the shown report.
fn perf_investigation_prompt(report: &[String]) -> String {
    [
        "My machine feels slow and I captured a perf snapshot from wt's `P`",
        "overlay. Work out whether the load is reasonable for what's actually",
        "running, and if it isn't, what to do about it.",
        "",
        "Compare wt-downstream load with the machine total. Downstream describes",
        "process ancestry, not task ownership: tools launched by an external agent",
        "daemon may appear outside wt. Recheck current PIDs, working directories,",
        "elapsed and CPU time before attributing overlapping checks. Low RSS or",
        "cumulative swap counters alone do not establish memory pressure or its",
        "cause; use interval measurements. CPU percentages are averages.",
        "",
        "Do not kill any processes without asking me first.",
        "",
        "---",
        "",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(report.iter().cloned())
    .collect::<Vec<_>>()
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perf_prompt_carries_the_guardrail_and_the_report() {
        let prompt = perf_investigation_prompt(&["cpu 90%".into(), "rss 1G".into()]);
        assert!(prompt.contains("Do not kill any processes without asking me first."));
        assert!(prompt.ends_with("---\n\ncpu 90%\nrss 1G"));
    }
}
