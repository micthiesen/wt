//! Which tmux sessions still run something, the one reading every view of
//! wt's slots shares: the board, the pickers, `wt fleet`, `wt agent ls` and
//! the hosts' rechecks for `C` and `S`.

/// The tmux sessions that still run a process. A session whose every pane
/// is dead (kept by `remain-on-exit` after its command exited, a killed
/// agent) runs nothing: it is not live for any reader. A session with no
/// pane listed is kept, since nothing proves it dead.
pub fn running_sessions(
    sessions: Vec<wt_tmux::SessionInfo>,
    panes: &[wt_tmux::PaneInfo],
) -> Vec<wt_tmux::SessionInfo> {
    sessions
        .into_iter()
        .filter(|session| {
            let mut own = panes
                .iter()
                .filter(|pane| pane.session_name == session.name)
                .peekable();
            own.peek().is_none() || own.any(|pane| !pane.dead)
        })
        .collect()
}

/// [`running_sessions`] of a tmux server, read now.
pub async fn list_running_sessions(
    tmux: &wt_tmux::TmuxClient,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<wt_tmux::SessionInfo>, wt_tmux::TmuxError> {
    let sessions = tmux.list_sessions(cancel).await?;
    let panes = tmux.list_all_panes(cancel).await?;
    Ok(running_sessions(sessions, &panes))
}

/// The pane a slot's agent runs in: the first pane of its first window,
/// where wt creates it. Other windows are a person's own.
pub fn agent_pane(panes: &[wt_tmux::PaneInfo]) -> Option<&wt_tmux::PaneInfo> {
    panes
        .iter()
        .min_by_key(|pane| (pane.window_index, pane.index))
}
