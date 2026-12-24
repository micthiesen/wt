//! Host-owned session actions: terminal stop, live session stop and kill,
//! a slot's fresh start and back step, the target's harness choice and
//! permissions, and closing the sessions the board showed idle.
//! Their pickers and confirmations are built from the board
//! (`wt_board::menus::sessions`) for every repository's rows alike; the host
//! compares what a commit says it was shown with tmux as it is now.
use anyhow::Result;
use wt_app_core::context::AppContext;
use wt_app_core::harness::IdleClose;
use wt_tui::{UiAction, UiReply};

/// The session is closed whether or not this succeeds.
async fn hand_over_routine_run(context: &AppContext, selection: &wt_board::SessionSelection) {
    if selection.target != wt_board::SessionTarget::Harness {
        return;
    }
    let Some(slug) = &selection.key else { return };
    if let Err(error) = wt_ops::routines::closed_by_person(context, slug).await {
        tracing::warn!(%slug, error = %format!("{error:#}"), "cannot mark a closed routine run as needing a person");
    }
}

pub async fn execute(context: &AppContext, action: UiAction) -> Result<UiReply> {
    let action_swap = matches!(action, UiAction::FreshSession { .. });
    match action {
        UiAction::StopTerminal {
            key,
            target,
            session_id,
            created_at,
        } => {
            let (tmux, name, label) = terminal_target(context, &key, target).await?;
            let live = tmux.list_sessions(&context.cancellation).await?;
            if let Some(session) = live.iter().find(|session| session.name == name) {
                if session.id != session_id || session.created_at != created_at {
                    return Err(wt_app_core::host_errors::stale(format!(
                        "{label} session changed since confirmation; open the stop dialog again"
                    )));
                }
                tmux.kill_session_id(&session_id, &context.cancellation)
                    .await?;
            }
            Ok(UiReply {
                message: format!("Stopped {label} session"),
                ..Default::default()
            })
        }
        UiAction::StopSession { selection } => {
            let label = wt_tui::harness_label(selection.harness);
            let closed = wt_app_core::harness::stop_session(context, &selection).await?;
            if closed != Some(false) {
                hand_over_routine_run(context, &selection).await;
            }
            Ok(UiReply {
                message: match closed {
                    Some(true) => format!("Closed {label} session"),
                    Some(false) => "Session isn't live, nothing to close".into(),
                    None => format!(
                        "Compacting the {label} session before closing it. ; d again closes it now"
                    ),
                },
                ..Default::default()
            })
        }
        UiAction::KillSession { selection } => {
            let label = wt_tui::harness_label(selection.harness);
            if selection.live {
                let killed = wt_app_core::harness::stop_managed_session(
                    context,
                    &selection,
                    wt_app_core::harness::SessionEnd::Kill,
                )
                .await?;
                if killed {
                    hand_over_routine_run(context, &selection).await;
                }
                return Ok(UiReply {
                    message: if killed {
                        format!("Killed {label} session")
                    } else {
                        "Session isn't live, nothing to kill".into()
                    },
                    ..Default::default()
                });
            }
            if selection.harness != wt_core::HarnessId::Claude {
                anyhow::bail!(
                    "{label} session is dead; remove via {} CLI",
                    selection.harness.as_str()
                );
            }
            let name = wt_app_core::harness::forget_claude_session(context, &selection).await?;
            Ok(UiReply {
                message: format!("Forgot ghost session \"{name}\""),
                ..Default::default()
            })
        }
        UiAction::CloseIdleSessions { sessions } => {
            let mut report = IdleReport::default();
            for session in sessions {
                let name = session_label(&session.selection);
                let closed = wt_app_core::harness::close_idle_session(
                    context,
                    &session.selection,
                    session.seen.0,
                    wt_app_core::harness::CloseCause::Person,
                )
                .await;
                if matches!(closed, Ok(IdleClose::Closed(_) | IdleClose::Compacting)) {
                    hand_over_routine_run(context, &session.selection).await;
                }
                match closed {
                    Ok(IdleClose::Closed(kind)) => report.closed.push(kind),
                    Ok(IdleClose::Compacting) => report.compacting += 1,
                    Ok(IdleClose::Gone) => report.gone += 1,
                    Ok(IdleClose::Kept(why)) => report.kept.push(format!("{name}: {why}")),
                    Err(error) => report.failed.push(format!("{name}: {error:#}")),
                }
            }
            Ok(report.reply())
        }
        UiAction::FreshSession { selection } | UiAction::BackSession { selection } => {
            let swap = match action_swap {
                true => wt_app_core::harness::ConversationSwap::Fresh,
                false => wt_app_core::harness::ConversationSwap::Back,
            };
            let message =
                wt_app_core::harness::swap_conversation(context, &selection, swap).await?;
            Ok(UiReply {
                message,
                ..Default::default()
            })
        }
        UiAction::SetFullPermissions { selection, on } => {
            let message = wt_app_core::harness::set_full_permissions(
                context,
                &selection,
                on,
                wt_app_core::harness::LiveCheck::Shown,
            )
            .await?;
            Ok(UiReply {
                message,
                ..Default::default()
            })
        }
        UiAction::SetSessionHarness {
            key,
            target,
            harness,
        } => {
            let message =
                wt_app_core::harness::set_session_harness(context, key.as_deref(), target, harness)
                    .await?;
            Ok(UiReply {
                message,
                ..Default::default()
            })
        }
        _ => anyhow::bail!("not a session action"),
    }
}

/// `one · Claude Code review`: the worktree and the session within it.
fn session_label(selection: &wt_tui::SessionSelection) -> String {
    let mut label = format!(
        "{} · {}",
        selection.key.as_deref().unwrap_or("?"),
        wt_tui::harness_label(selection.harness)
    );
    if let Some(name) = &selection.managed_name {
        label.push(' ');
        label.push_str(name);
    }
    label
}

/// How many sessions a notice names one by one before it counts the rest.
const NAMED: usize = 5;

/// `a: why; b: why; +3 more`: a notice stays readable for 40 sessions.
fn bounded(items: &[String]) -> String {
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

/// What closing idle sessions did, session by session.
#[derive(Default)]
struct IdleReport {
    closed: Vec<wt_tui::IdleKind>,
    /// Asked to compact first; each closes once that finishes.
    compacting: usize,
    gone: usize,
    kept: Vec<String>,
    failed: Vec<String>,
}

impl IdleReport {
    /// One notice: what closed, then each session left running and why,
    /// then each failure. Partly done is still accepted. Only a finished
    /// turn closes, so closed sessions are not told apart by kind.
    fn reply(self) -> UiReply {
        // One sentence per outcome, each leading with its count, so a
        // narrow footer cuts names before counts.
        let mut sentences = Vec::new();
        if self.compacting > 0 {
            sentences.push(format!(
                "Compacting {} session{} before closing {}",
                self.compacting,
                if self.compacting == 1 { "" } else { "s" },
                if self.compacting == 1 { "it" } else { "them" },
            ));
        }
        if !self.closed.is_empty() {
            sentences.push(format!(
                "Closed {} idle session{}",
                self.closed.len(),
                if self.closed.len() == 1 { "" } else { "s" },
            ));
        }
        if self.gone > 0 {
            sentences.push(format!("{} had already ended", self.gone));
        }
        if !self.kept.is_empty() {
            sentences.push(format!("Kept {}: {}", self.kept.len(), bounded(&self.kept)));
        }
        if !self.failed.is_empty() {
            sentences.push(format!(
                "Could not close {}: {}",
                self.failed.len(),
                bounded(&self.failed)
            ));
        }
        let message = if sentences.is_empty() {
            "No idle sessions to close".to_owned()
        } else {
            sentences.join(". ")
        };
        let partial = !self.kept.is_empty() || !self.failed.is_empty();
        if self.closed.is_empty() && self.compacting == 0 {
            if !self.failed.is_empty() {
                return UiReply::failure(message);
            }
            return UiReply {
                notice: partial,
                ..UiReply::no_change(message)
            };
        }
        UiReply {
            notice: partial,
            ..UiReply::message(message)
        }
    }
}

async fn terminal_target(
    context: &AppContext,
    key: &str,
    target: wt_tui::SessionTarget,
) -> Result<(wt_tmux::TmuxClient, String, &'static str)> {
    if !matches!(
        target,
        wt_tui::SessionTarget::Shell | wt_tui::SessionTarget::Diff
    ) {
        anyhow::bail!("only shell and diff sessions use terminal stop");
    }
    let label = wt_tui::terminal_label(target);
    let row = wt_ops::lifecycle_ops::resolve_key(context, key).await?;
    if row.is_main || !matches!(row.target.location(), wt_core::WorktreeLocation::Local) {
        anyhow::bail!("terminal stop requires a worktree on this host");
    }
    let name = format!("{}-{label}", row.target.slug());
    Ok((
        wt_tmux::TmuxClient::new(
            context.processes.clone(),
            wt_tmux::TmuxServer::named(context.config.tmux.socket.clone())
                .with_cwd(context.home.clone()),
        ),
        name,
        label,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_tui::IdleKind;

    #[test]
    fn the_notice_says_what_closed_and_why_the_rest_stayed() {
        let report = IdleReport {
            closed: vec![IdleKind::Finished, IdleKind::Finished, IdleKind::Finished],
            compacting: 0,
            gone: 1,
            kept: vec!["two · OpenCode: working now".into()],
            failed: vec![],
        };
        let reply = report.reply();
        assert_eq!(
            reply.message,
            "Closed 3 idle sessions. 1 had already ended. Kept 1: two · OpenCode: working now"
        );
        assert!(!reply.failed && reply.notice && reply.outcome.is_none());
        // A close that waits for its compaction is accepted work, said first.
        let reply = IdleReport {
            compacting: 2,
            closed: vec![IdleKind::Finished, IdleKind::Finished, IdleKind::Finished],
            ..IdleReport::default()
        }
        .reply();
        assert_eq!(
            reply.message,
            "Compacting 2 sessions before closing them. Closed 3 idle sessions"
        );
        assert!(!reply.failed && !reply.notice && reply.outcome.is_none());
        let reply = IdleReport {
            compacting: 1,
            ..IdleReport::default()
        }
        .reply();
        assert_eq!(reply.message, "Compacting 1 session before closing it");
        assert!(reply.outcome.is_none());
        // Nothing closed: nothing to confirm, but what stayed is said.
        let reply = IdleReport {
            kept: vec!["one · Claude Code: replaced since the board showed it".into()],
            ..IdleReport::default()
        }
        .reply();
        assert_eq!(reply.outcome, Some(wt_tui::ReplyOutcome::NoChange));
        assert!(reply.notice && !reply.failed);
        let reply = IdleReport {
            failed: vec!["one · OpenCode: no live pane".into()],
            ..IdleReport::default()
        }
        .reply();
        assert!(reply.failed);
        assert_eq!(
            reply.message,
            "Could not close 1: one · OpenCode: no live pane"
        );
        // Forty kept sessions name five and count the rest.
        let reply = IdleReport {
            kept: (0..40)
                .map(|index| format!("row{index} · OpenCode: working now"))
                .collect(),
            ..IdleReport::default()
        }
        .reply();
        // The count comes first, where a narrow footer cannot cut it.
        assert!(
            reply.message.starts_with("Kept 40: row0"),
            "{}",
            reply.message
        );
        assert!(
            reply
                .message
                .ends_with("row4 · OpenCode: working now; +35 more"),
            "{}",
            reply.message
        );
        assert!(!reply.message.contains("row5"));
    }
}
