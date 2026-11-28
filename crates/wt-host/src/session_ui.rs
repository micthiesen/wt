//! Host-owned session actions: terminal stop, live session stop and kill,
//! and closing the idle sessions a board confirmation showed.
//! Their pickers and confirmations are built from the board
//! (`wt_tui::menus::sessions`) for local and remote rows alike; the host
//! compares what a commit says it was shown with tmux as it is now.
use anyhow::Result;
use wt_app_core::context::AppContext;
use wt_app_core::harness::IdleClose;
use wt_tui::{UiAction, UiReply};

pub async fn execute(context: &AppContext, action: UiAction) -> Result<UiReply> {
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
            let closed = wt_app_core::harness::stop_managed_session(
                context,
                &selection,
                wt_app_core::harness::SessionEnd::Graceful,
            )
            .await?;
            Ok(UiReply {
                message: if closed {
                    format!("Closed {label} session")
                } else {
                    "Session isn't live, nothing to close".into()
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
                match wt_app_core::harness::close_idle_session(
                    context,
                    &session.selection,
                    session.seen.0,
                )
                .await
                {
                    Ok(IdleClose::Closed(kind)) => report.closed.push(kind),
                    Ok(IdleClose::Gone) => report.gone += 1,
                    Ok(IdleClose::Kept(why)) => report.kept.push(format!("{name}: {why}")),
                    Err(error) => report.failed.push(format!("{name}: {error:#}")),
                }
            }
            Ok(report.reply())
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
    gone: usize,
    kept: Vec<String>,
    failed: Vec<String>,
}

impl IdleReport {
    /// One notice: what closed, by kind, then each session left running
    /// and why, then each failure. Partly done is still accepted.
    fn reply(self) -> UiReply {
        let finished = self
            .closed
            .iter()
            .filter(|kind| **kind == wt_tui::IdleKind::Finished)
            .count();
        let asking = self.closed.len() - finished;
        // Every count comes first: a footer narrower than the notice cuts
        // only the names that follow them.
        let mut counts = Vec::new();
        if !self.closed.is_empty() {
            let mut kinds = Vec::new();
            if finished > 0 {
                kinds.push(format!("{finished} finished"));
            }
            if asking > 0 {
                kinds.push(format!("{asking} asking"));
            }
            counts.push(format!(
                "closed {} idle session{} ({})",
                self.closed.len(),
                if self.closed.len() == 1 { "" } else { "s" },
                kinds.join(", ")
            ));
        }
        if !self.kept.is_empty() {
            counts.push(format!("kept {}", self.kept.len()));
        }
        if !self.failed.is_empty() {
            counts.push(format!("could not close {}", self.failed.len()));
        }
        if self.gone > 0 {
            counts.push(format!("{} had already ended", self.gone));
        }
        let mut details = Vec::new();
        if !self.kept.is_empty() {
            details.push(format!("kept {}", bounded(&self.kept)));
        }
        if !self.failed.is_empty() {
            details.push(format!("could not close {}", bounded(&self.failed)));
        }
        let message = if counts.is_empty() {
            "No idle sessions to close".to_owned()
        } else {
            let mut summary = counts.join(", ");
            summary[..1].make_ascii_uppercase();
            if details.is_empty() {
                summary
            } else {
                format!("{summary}: {}", details.join("; "))
            }
        };
        let partial = !self.kept.is_empty() || !self.failed.is_empty();
        if self.closed.is_empty() {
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
    fn the_notice_says_what_closed_by_kind_and_why_the_rest_stayed() {
        let report = IdleReport {
            closed: vec![IdleKind::Finished, IdleKind::Asking, IdleKind::Finished],
            gone: 1,
            kept: vec!["two · Codex: working now".into()],
            failed: vec![],
        };
        let reply = report.reply();
        assert_eq!(
            reply.message,
            "Closed 3 idle sessions (2 finished, 1 asking), kept 1, 1 had already ended: kept two · Codex: working now"
        );
        assert!(!reply.failed && reply.notice && reply.outcome.is_none());
        // Nothing closed: nothing to confirm, but what stayed is said.
        let reply = IdleReport {
            kept: vec!["one · Claude Code: replaced since the board showed it".into()],
            ..IdleReport::default()
        }
        .reply();
        assert_eq!(reply.outcome, Some(wt_tui::ReplyOutcome::NoChange));
        assert!(reply.notice && !reply.failed);
        let reply = IdleReport {
            failed: vec!["one · Pi: no live pane".into()],
            ..IdleReport::default()
        }
        .reply();
        assert!(reply.failed);
        assert_eq!(
            reply.message,
            "Could not close 1: could not close one · Pi: no live pane"
        );
        // Forty kept sessions name five and count the rest.
        let reply = IdleReport {
            kept: (0..40)
                .map(|index| format!("row{index} · Codex: working now"))
                .collect(),
            ..IdleReport::default()
        }
        .reply();
        // The count comes first, where a narrow footer cannot cut it.
        assert!(
            reply.message.starts_with("Kept 40: kept row0"),
            "{}",
            reply.message
        );
        assert!(
            reply
                .message
                .ends_with("row4 · Codex: working now; +35 more"),
            "{}",
            reply.message
        );
        assert!(!reply.message.contains("row5"));
    }
}
