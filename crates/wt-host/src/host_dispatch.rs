//! Controller routing and device-local effects. Host-owned operations use the
//! same HostService whether called directly or carried over SSH.
use crate::remote_board::Fleet;
use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;
use wt_app_core::context::AppContext;
use wt_tui::{SessionTarget, UiAction, UiReply};

pub async fn execute(
    context: &AppContext,
    fleet: &Fleet,
    command: UiAction,
    replies: &crate::controller::RequestReplies,
    shutdown: &CancellationToken,
    hold: &wt_app_core::lanes::LaneHold,
) -> Result<UiReply> {
    let selected_context = context.for_action(&command)?;
    let context = &selected_context;
    // Cleanup is a fleet-wide confirmation, built from the board: route what
    // it captured back to the hosts that own it. Explicitly host-scoped
    // requests use the normal path.
    if let UiAction::CleanupTargets { targets } = command {
        return Ok(crate::fleet_cleanup::cleanup_targets(fleet, targets, hold).await);
    }
    // The same for closing idle sessions: each host gets the sessions it
    // owns through the normal path, which waits for a remote to connect.
    let command = match command {
        UiAction::CloseIdleSessions { sessions } => {
            let mut groups = host_groups(sessions, |session| session.selection.key.as_deref());
            if groups.len() > 1 {
                let commands = groups
                    .into_iter()
                    .map(|(host, sessions)| (host, UiAction::CloseIdleSessions { sessions }))
                    .collect();
                return Ok(Box::pin(run_on_hosts(
                    context, fleet, commands, replies, shutdown, hold,
                ))
                .await);
            }
            UiAction::CloseIdleSessions {
                sessions: groups
                    .pop_first()
                    .map(|(_, group)| group)
                    .unwrap_or_default(),
            }
        }
        UiAction::RestackIdle { units } => {
            let mut groups = host_groups(units, |unit| unit.root().map(|root| root.key.as_str()));
            if groups.len() > 1 {
                let commands = groups
                    .into_iter()
                    .map(|(host, units)| (host, UiAction::RestackIdle { units }))
                    .collect();
                return Ok(Box::pin(run_on_hosts(
                    context, fleet, commands, replies, shutdown, hold,
                ))
                .await);
            }
            UiAction::RestackIdle {
                units: groups
                    .pop_first()
                    .map(|(_, group)| group)
                    .unwrap_or_default(),
            }
        }
        command => command,
    };
    let (host, action, _) = wt_app_core::host_routing::resolve(command)?;
    if let UiAction::SetPerf {
        active,
        continuous,
        refresh,
    } = action
    {
        set_perf(fleet, active, continuous, refresh);
        return Ok(UiReply::default());
    }
    if let UiAction::SetHistoryActive { active } = action {
        set_history_active(fleet, active);
        return Ok(UiReply::default());
    }
    if let UiAction::SetAttentionSeen { at_ms } = action {
        let effect = action.effect(&wt_tui::Board::default());
        let result = fleet
            .local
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
                        message: "Attention marked seen".into(),
                        ..Default::default()
                    },
                )
            });
        fleet.local.sources.metadata.refresh();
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
        let sent = fleet
            .local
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
        return handoff(fleet, false, prepared, replies, shutdown, None).await;
    }
    let remote = host
        .as_ref()
        .map(|host| {
            fleet
                .remotes
                .iter()
                .find(|remote| remote.endpoint.key() == *host)
                .with_context(|| format!("host {host:?} is no longer configured"))
        })
        .transpose()?;
    if let UiAction::ManagedSignIn { provider, then } = action {
        let remote = remote.context("sign-in belongs to a managed remote host")?;
        let lent = Lent {
            replies,
            shutdown,
            hold,
        };
        return Box::pin(managed_sign_in(
            context, fleet, remote, &provider, then, lent,
        ))
        .await;
    }
    // A create submitted during initial provisioning has not been sent yet.
    // Keep its placeholder and wait for the connection instead of immediately
    // bouncing the user back into the input prompt. No sent command is retried.
    if let Some(remote) = remote
        && !remote.is_ready()
    {
        if let Some(missing) = remote.missing_remote_build() {
            return Ok(missing.reply());
        }
        replies
            .send(UiReply::message(format!(
                "Connecting to {}…",
                remote.endpoint.label
            )))
            .await
            .context("show remote connection progress")?;
        remote.wake();
        let ready = tokio::select! {
            _ = shutdown.cancelled() => bail!("remote connection cancelled; no command was sent"),
            ready = remote.wait_for_action(&action, context.config.harness.primary, std::time::Duration::from_secs(90)) => ready,
        };
        if !ready {
            if let Some(missing) = remote.missing_remote_build() {
                return Ok(missing.reply());
            }
            bail!(
                "{} is not ready; no command was sent: {}",
                remote.endpoint.label,
                remote.connection_detail()
            );
        }
    }
    if let Some(remote) = remote
        && remote.endpoint.managed
        && wt_ops::managed::required_provider(&action, context.config.harness.primary)
            == Some(wt_remote::managed::SignIn::Codex)
    {
        let desired = wt_app_core::codex_reauth::controller_generation(
            &wt_app_core::codex_reauth::controller_home(&context.home),
        )?;
        let observed = remote
            .managed
            .borrow()
            .as_ref()
            .and_then(|status| status.report.codex_auth_generation);
        let pending_codex = remote.managed.borrow().as_ref().is_some_and(|status| {
            wt_ops::managed::required_sign_in(
                &status.report,
                &action,
                context.config.harness.primary,
            ) == Some(wt_remote::managed::SignIn::Codex)
        });
        if (desired.is_some() && desired != observed) || pending_codex {
            // An account change must invalidate sign-in readiness even while
            // the worker stream remains connected. This is action preparation,
            // never filesystem work on the terminal input path.
            let client = remote.staged_client()?;
            let report = wt_ops::managed::provision(context, &client).await?;
            remote.set_managed(report);
        }
    }
    if let Some(remote) = remote
        && let Some(status) = remote.managed.borrow().clone()
        && let Some(provider) = wt_ops::managed::required_sign_in(
            &status.report,
            &action,
            context.config.harness.primary,
        )
    {
        return Ok(UiReply {
            modal: Some(wt_ops::managed::sign_in_modal(
                &remote.endpoint.label,
                provider,
                action,
            )),
            modal_host: host,
            ..Default::default()
        });
    }
    if let UiAction::SelectSession { selection } = action {
        // A local entry prepares the session and its switch-key state from
        // one resolution of the target.
        let (prepared, navigation) = match remote {
            None => local_entry(
                wt_app_core::harness::enter_selected_session(context, &selection).await?,
            ),
            Some(remote) => {
                let client = remote.session_client().await?;
                let prepared =
                    client.interactive_selected_session(&serde_json::to_string(&selection)?);
                let prepared = wt_app_core::harness::PreparedSession {
                    program: prepared.program,
                    args: prepared.args,
                    cwd: context.config.paths.main_clone.clone(),
                };
                (prepared, None)
            }
        };
        return handoff(
            fleet,
            remote.is_some(),
            prepared,
            replies,
            shutdown,
            navigation,
        )
        .await;
    }
    if let UiAction::EnterHarness { key, harness } = action {
        let (prepared, navigation) = match (remote, harness) {
            (None, wt_core::HarnessId::Claude) => local_entry(
                wt_app_core::harness::enter_selected_session(context, &new_claude_selection(key))
                    .await?,
            ),
            (None, harness) => local_entry(
                wt_app_core::harness::enter_session(
                    context,
                    Some(key),
                    SessionTarget::Harness,
                    Some(harness),
                )
                .await?,
            ),
            (Some(remote), harness) => {
                let client = remote.session_client().await?;
                let prepared = if harness == wt_core::HarnessId::Claude {
                    client.interactive_selected_session(&serde_json::to_string(
                        &new_claude_selection(key),
                    )?)
                } else {
                    client.interactive_session(&key, "harness", Some(harness.as_str()))
                };
                let prepared = wt_app_core::harness::PreparedSession {
                    program: prepared.program,
                    args: prepared.args,
                    cwd: context.config.paths.main_clone.clone(),
                };
                (prepared, None)
            }
        };
        return handoff(
            fleet,
            remote.is_some(),
            prepared,
            replies,
            shutdown,
            navigation,
        )
        .await;
    }
    if let UiAction::Session { key, target } = action {
        let (prepared, navigation) = match remote {
            None => {
                local_entry(wt_app_core::harness::enter_session(context, key, target, None).await?)
            }
            Some(remote) => {
                let client = remote.session_client().await?;
                let target_name = match target {
                    SessionTarget::Harness => "harness",
                    SessionTarget::Shell => "shell",
                    SessionTarget::Diff => "diff",
                    SessionTarget::Manager => "manager",
                    SessionTarget::Main => "main",
                    SessionTarget::WtSource => "wt",
                    SessionTarget::Dotfiles => "dotfiles",
                };
                let prepared =
                    client.interactive_session(key.as_deref().unwrap_or(""), target_name, None);
                let prepared = wt_app_core::harness::PreparedSession {
                    program: prepared.program,
                    args: prepared.args,
                    cwd: context.config.paths.main_clone.clone(),
                };
                (prepared, None)
            }
        };
        return handoff(
            fleet,
            remote.is_some(),
            prepared,
            replies,
            shutdown,
            navigation,
        )
        .await;
    }
    if wt_app_core::host_routing::controller_owned(&action) {
        let action = if let Some(host) = &host {
            wt_app_core::host_routing::qualify(action, host)?
        } else {
            action
        };
        let snapshot = fleet.board.snapshot();
        let empty = wt_tui::Board::default();
        let effect = action.effect(snapshot.data().map_or(&empty, |board| board.as_ref()));
        let result = async {
            if let UiAction::OpenEditor { key } = &action
                && let Some(remote) = remote
            {
                let row = snapshot
                    .data()
                    .and_then(|board| board.rows.iter().find(|row| row.key == *key))
                    .context("remote worktree metadata is still loading")?;
                let uri = wt_app_core::editor::remote_uri(&remote.endpoint.host, &row.path)?;
                wt_app_core::editor::open(context, std::path::Path::new(&uri)).await?;
                Ok(UiReply {
                    message: format!("Opened {} on {}", row.slug, remote.endpoint.label),
                    ..Default::default()
                })
            } else {
                crate::controller_actions::execute(
                    context,
                    action,
                    snapshot.data().map(|board| board.as_ref()),
                    // The controller owns no GitHub leaf; these actions act on
                    // local presentation and durable state only.
                    None,
                )
                .await
            }
        }
        .await
        .map(|reply| crate::host_service::complete_local(&effect, reply));
        // A failed local write may have partially changed durable metadata.
        fleet.local.sources.metadata.refresh();
        return result;
    }
    let migrated_pin = if let Some(remote) = remote {
        match &action {
            UiAction::SetTitle { key, .. } => {
                let ledger_key = wt_core::remote_worktree_ledger_key(&remote.endpoint.key(), key);
                let lookup = ledger_key.clone();
                let pin = context
                    .database
                    .call(move |store| {
                        let state = store.read_wt_state()?;
                        let entry = &state["slugs"][&lookup];
                        Ok(entry["manualTitle"]
                            .as_str()
                            .filter(|title| !title.trim().is_empty())
                            .map(|_| entry["manualTitleRevision"].as_u64().unwrap_or(0)))
                    })
                    .await?;
                pin.map(|revision| (ledger_key, revision))
            }
            _ => None,
        }
    } else {
        None
    };
    let mut created_placement = None;
    let action = if let UiAction::Create { input, placement } = action {
        // Resolving identity has not accepted a filesystem mutation. It must
        // remain cancellable even though the outer user request is Create.
        let preparation = async {
            match remote {
                Some(remote) => remote
                    .execute(UiAction::ResolveCreation { input })
                    .await
                    .map_err(anyhow::Error::from),
                None => {
                    fleet
                        .local
                        .execute(UiAction::ResolveCreation { input })
                        .await
                }
            }
        };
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
        let key = host.as_ref().map_or_else(
            || plan.key.clone(),
            |host| wt_core::remote_worktree_ledger_key(host, &plan.key),
        );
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
    let mut reply = match remote {
        Some(remote) => remote.execute(action).await?,
        None => {
            fleet
                .local
                .execute_with_shutdown(action, Some(shutdown), Some(hold))
                .await?
        }
    };
    if !reply.failed
        && !reply.creation_reused
        && let Some((key, placement)) = created_placement
    {
        let snapshot = fleet.board.snapshot();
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
                fleet.local.sources.metadata.refresh();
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
    if !reply.failed
        && let Some((key, revision)) = migrated_pin
    {
        clear_migrated_pin(context, &key, revision).await?;
        fleet.local.sources.metadata.refresh();
    }
    if let Some(host) = host {
        reply.modal_host = Some(host.clone());
        if let Some(key) = &mut reply.select_when_visible {
            *key = wt_core::remote_worktree_ledger_key(&host, key);
        }
    }
    Ok(reply)
}

/// What the controller lends the request it is running.
#[derive(Clone, Copy)]
struct Lent<'a> {
    replies: &'a crate::controller::RequestReplies,
    shutdown: &'a CancellationToken,
    hold: &'a wt_app_core::lanes::LaneHold,
}

/// Run a sign-in on a managed worker in the terminal, re-check the worker, and
/// continue the request that needed the sign-in once it succeeded.
async fn managed_sign_in(
    context: &AppContext,
    fleet: &Fleet,
    remote: &crate::remote_host::RemoteHost,
    provider: &str,
    then: Option<Box<UiAction>>,
    lent: Lent<'_>,
) -> Result<UiReply> {
    let Lent {
        replies,
        shutdown,
        hold,
    } = lent;
    let provider = wt_remote::managed::SignIn::parse(provider)
        .with_context(|| format!("unknown sign-in {provider:?}"))?;
    let client = remote.staged_client()?;
    let session = client.interactive_managed(
        &["login".into(), provider.as_str().into()],
        provider.forward_port(),
    );
    let handoff = crate::controller::handoff_prepared(
        wt_app_core::harness::PreparedSession {
            program: session.program,
            args: session.args,
            cwd: context.config.paths.main_clone.clone(),
        },
        replies,
        shutdown,
    )
    .await;
    if matches!(&handoff, Ok(reply) if reply.outcome == Some(wt_tui::ReplyOutcome::NoChange)) {
        return handoff;
    }
    let label = &remote.endpoint.label;
    let report = wt_ops::managed::provision(context, &client)
        .await
        .with_context(|| format!("re-check {label} after sign-in"))?;
    let still_needed = report.sign_ins().contains(&provider);
    remote.set_managed(report);
    // A worker blocked on its clone retries now instead of after backoff.
    remote.wake();
    if still_needed {
        if let Err(error) = handoff {
            tracing::info!(host = %label, error = %format!("{error:#}"), "managed sign-in session ended unsuccessfully");
        }
        return Ok(UiReply {
            message: format!("{} sign-in on {label} did not complete", provider.label()),
            failed: true,
            ..Default::default()
        });
    }
    let Some(then) = then else {
        return Ok(UiReply {
            message: format!("Signed in to {} on {label}", provider.label()),
            ..Default::default()
        });
    };
    if !remote.wait_ready(std::time::Duration::from_secs(90)).await {
        return Ok(UiReply {
            message: format!(
                "Signed in to {} on {label}; the host is still connecting, so retry the request",
                provider.label()
            ),
            ..Default::default()
        });
    }
    Box::pin(execute(
        context,
        fleet,
        UiAction::OnHost {
            host: Some(remote.endpoint.key()),
            action: then,
        },
        replies,
        shutdown,
        hold,
    ))
    .await
}

/// What a confirmation over rows of several hosts showed (idle sessions,
/// idle stacks), by the host that owns each item's row.
fn host_groups<T>(
    items: Vec<T>,
    key: impl Fn(&T) -> Option<&str>,
) -> std::collections::BTreeMap<Option<String>, Vec<T>> {
    let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
    for item in items {
        let host = match key(&item).and_then(wt_core::parse_worktree_ledger_key) {
            Some(wt_core::WorktreeRef::Remote { host, .. }) => Some(host),
            _ => None,
        };
        groups.entry(host).or_default().push(item);
    }
    groups
}

/// Run each host's share of a confirmation over several hosts, one host at
/// a time (this machine first), and fold their answers into one notice. A
/// lost reply from a host is reported as unknown and never resent.
async fn run_on_hosts(
    context: &AppContext,
    fleet: &Fleet,
    commands: Vec<(Option<String>, UiAction)>,
    replies: &crate::controller::RequestReplies,
    shutdown: &CancellationToken,
    hold: &wt_app_core::lanes::LaneHold,
) -> UiReply {
    let mut summary = crate::fleet_cleanup::CleanupSummary::default();
    let mut lines = Vec::new();
    for (host, command) in commands {
        let label = match &host {
            None => "This machine".to_owned(),
            Some(host) => fleet
                .remotes
                .iter()
                .find(|remote| remote.endpoint.key() == *host)
                .map_or_else(
                    || host.clone(),
                    |remote| wt_core::sanitize_terminal_text(&remote.endpoint.label),
                ),
        };
        match Box::pin(execute(context, fleet, command, replies, shutdown, hold)).await {
            Ok(reply) => {
                summary.record(&reply);
                lines.push(format!("{label}: {}", reply.message));
            }
            Err(error) if crate::remote_host::RemoteHostError::is_ambiguous(&error) => {
                summary.uncertain = true;
                lines.push(format!(
                    "{label}: {error:#}; the result is unknown and will not be resent"
                ));
            }
            Err(error) => {
                summary.failed = true;
                lines.push(format!("{label}: {error:#}"));
            }
        }
    }
    let mut reply = summary.reply(lines.join("\n"));
    reply.notice = true;
    reply
}

fn local_entry<'a>(
    (prepared, navigation): (
        wt_app_core::harness::PreparedSession,
        wt_app_core::harness::SessionNavigation<'a>,
    ),
) -> (
    wt_app_core::harness::PreparedSession,
    Option<wt_app_core::harness::SessionNavigation<'a>>,
) {
    (prepared, Some(navigation))
}

/// Hand the terminal to a session. When a local session gives it back, reread
/// the session inventory at once: its glyphs on the board the user returns to
/// would otherwise be as old as the inventory's poll interval.
async fn handoff(
    fleet: &Fleet,
    remote: bool,
    prepared: wt_app_core::harness::PreparedSession,
    replies: &crate::controller::RequestReplies,
    shutdown: &CancellationToken,
    navigation: Option<wt_app_core::harness::SessionNavigation<'_>>,
) -> Result<UiReply> {
    let result =
        crate::controller::handoff_navigable(prepared, replies, shutdown, navigation).await;
    if !remote {
        fleet.local.sources.sessions.inventory.refresh();
    }
    result
}

fn set_history_active(fleet: &Fleet, active: bool) {
    fleet.local.sources.history.set_active(active);
    for remote in &fleet.remotes {
        remote.set_history_active(active);
    }
}

fn set_perf(fleet: &Fleet, active: bool, continuous: bool, refresh: bool) {
    fleet.local.sources.perf.set_active(active);
    fleet.local.sources.perf.set_continuous(continuous);
    if refresh {
        fleet.local.sources.perf.refresh();
    }
    for remote in &fleet.remotes {
        remote.set_perf(active, continuous, refresh);
    }
}

/// Apply which read-only views the terminal has open, on this host and every
/// remote. The terminal publishes its whole view state and the newest value
/// wins, so applying one twice or skipping an intermediate one is harmless.
/// `perf_revision` is the last revision applied; a newer one asks for a sample.
pub fn apply_views(fleet: &Fleet, views: wt_tui::ViewState, perf_revision: &mut u64) {
    let refresh = views.perf_revision != *perf_revision;
    *perf_revision = views.perf_revision;
    set_history_active(fleet, views.history);
    set_perf(fleet, views.perf, views.perf_continuous, refresh);
    let selected = views.selected.as_ref();
    let local = selected
        .filter(|row| row.host.is_none())
        .map(|row| (row.key.clone(), row.input));
    fleet.local.sources.selected.send_if_modified(|current| {
        let changed = *current != local;
        *current = local;
        changed
    });
    for remote in &fleet.remotes {
        let host = remote.host_key();
        remote.set_selected(
            selected.and_then(|row| remote_row_key(row, &host).map(|key| (key, row.input))),
        );
    }
}

/// The key a remote row has on its own host: the board files it under
/// `remote_worktree_ledger_key(host, <its key there>)`, which need not be
/// its slug.
fn remote_row_key(row: &wt_tui::SelectedRow, host: &str) -> Option<String> {
    if row.host.as_deref() != Some(host) {
        return None;
    }
    match wt_core::parse_worktree_ledger_key(&row.key)? {
        wt_core::WorktreeRef::Remote { host: listed, slug } if listed == host => Some(slug),
        _ => None,
    }
}

#[cfg(test)]
mod selected_tests {
    #[test]
    fn a_remote_rows_selection_names_its_key_on_that_host_not_its_slug() {
        let row = wt_tui::SelectedRow {
            host: Some("builder".into()),
            key: wt_core::remote_worktree_ledger_key("builder", "row key/2"),
            slug: "different-slug".into(),
            input: 3,
        };
        assert_eq!(
            super::remote_row_key(&row, "builder").as_deref(),
            Some("row key/2")
        );
        assert_eq!(super::remote_row_key(&row, "other"), None);
        let local = wt_tui::SelectedRow { host: None, ..row };
        assert_eq!(super::remote_row_key(&local, "builder"), None);
    }
}

/// A fresh Claude session; the host picks the next automatic name.
fn new_claude_selection(key: String) -> wt_tui::SessionSelection {
    wt_tui::SessionSelection {
        key: Some(key),
        target: SessionTarget::Harness,
        harness: wt_core::HarnessId::Claude,
        session_id: None,
        live_slot: None,
        managed_name: None,
        mode: wt_tui::SessionMode::New,
        live: false,
        seen_live: None,
    }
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

async fn clear_migrated_pin(context: &AppContext, key: &str, revision: u64) -> Result<()> {
    let key = key.to_owned();
    let cleared = context
        .database
        .call(move |store| Ok(store.clear_slug_manual_title(&key, revision)?))
        .await?;
    if !cleared {
        bail!(
            "The controller title changed during migration; the newer title was preserved. Retry the edit."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_close_is_split_by_the_host_each_session_lives_on() {
        let idle = |key: String| wt_tui::IdleSession {
            selection: wt_tui::SessionSelection {
                key: Some(key),
                target: SessionTarget::Harness,
                harness: wt_core::HarnessId::Codex,
                session_id: Some("id".into()),
                live_slot: None,
                managed_name: None,
                mode: wt_tui::SessionMode::Resume,
                live: true,
                seen_live: None,
            },
            seen: wt_tui::Seen(wt_tui::IdleKind::Finished),
        };
        let remote = |host: &str| wt_core::remote_worktree_ledger_key(host, "one");
        let groups = host_groups(
            vec![
                idle("one".into()),
                idle(remote("builder")),
                idle("two".into()),
                idle(remote("other")),
            ],
            |session| session.selection.key.as_deref(),
        );
        let keys = |host: Option<&str>| {
            groups[&host.map(str::to_owned)]
                .iter()
                .map(|session| session.selection.key.clone().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(groups.len(), 3);
        assert_eq!(keys(None), ["one", "two"]);
        // Keys stay as the board named them, so each share routes as one.
        assert_eq!(keys(Some("builder")), [remote("builder")]);
        assert_eq!(keys(Some("other")), [remote("other")]);
    }

    /// An idle restack goes to the host that owns each stack's root.
    #[test]
    fn an_idle_restack_is_split_by_the_host_of_each_stacks_root() {
        let unit = |root: String| wt_tui::RestackUnit {
            members: vec![wt_tui::RestackMember {
                key: root,
                branch: "feature/x".into(),
                head: None,
            }],
        };
        let remote = wt_core::remote_worktree_ledger_key("builder", "one");
        let groups = host_groups(
            vec![unit("one".into()), unit(remote.clone()), unit("two".into())],
            |unit| unit.root().map(|root| root.key.as_str()),
        );
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[&None].len(), 2);
        assert_eq!(
            groups[&Some("builder".to_owned())][0].members[0].key,
            remote
        );
    }

    #[test]
    fn perf_prompt_carries_the_guardrail_and_the_report() {
        let prompt = perf_investigation_prompt(&["cpu 90%".into(), "rss 1G".into()]);
        assert!(prompt.contains("Do not kill any processes without asking me first."));
        assert!(prompt.ends_with("---\n\ncpu 90%\nrss 1G"));
    }
}
