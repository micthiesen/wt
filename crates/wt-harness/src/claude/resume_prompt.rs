//! Claude Code's "Resume from summary" dialog: shown on resuming a long
//! conversation whose prompt cache has expired, it waits for a choice
//! between resuming from a summary (`Resume from summary (instant,
//! recommended)`) and the whole conversation (`Resume full session
//! as-is`), and a message wt delivers meanwhile only queues behind it.
//!
//! wt answers this one dialog, always, with the summary: the person who
//! owns the sessions asked for it, and it is the option Claude Code
//! recommends. It is the one exception to the rule that the interactive
//! session owns its questions and approvals (docs/architecture.md); every
//! other dialog is left to the person. The dialog is recognised only by
//! all three of its texts on screen, the cursor's `❯` on one of its two
//! options; Claude Code offers no setting, flag or mod event for it.

use std::time::Duration;

use tokio_util::sync::CancellationToken;
use wt_tmux::{PaneTarget, TmuxClient};

const SUMMARY: &str = "Resume from summary (instant";
const FULL: &str = "Resume full session as-is";
const EXPLAINER: &str = "Resuming the full session uses a lot of your usage limits";

/// How long after a resume starts wt watches for the dialog: a long
/// conversation takes a while to load before Claude Code asks.
pub(super) const WATCH: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(1);
/// How long a pressed Enter has to close the dialog.
const CLOSE_WAIT: Duration = Duration::from_secs(10);
/// Keys wt sends to one start at most, so a dialog that does not respond
/// as expected is left to the person.
const MAX_KEYS: usize = 3;

/// What to press on `screen`, when it shows this dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
    /// The cursor is on the summary: confirm it.
    Enter,
    /// The cursor is on the full session: move to the summary above it.
    Up,
}

pub(super) fn key_for(screen: &str) -> Option<Key> {
    if !screen.contains(EXPLAINER) {
        return None;
    }
    let (mut summary, mut full) = (None, None);
    for line in screen.lines() {
        let line = line.trim_start();
        let selected = line.starts_with('❯');
        if line.contains(SUMMARY) {
            summary = Some(selected);
        } else if line.contains(FULL) {
            full = Some(selected);
        }
    }
    match (summary, full) {
        (Some(true), Some(false)) => Some(Key::Enter),
        (Some(false), Some(true)) => Some(Key::Up),
        _ => None,
    }
}

/// The slot's agent pane: the first pane of its first window.
async fn agent_pane(
    tmux: &TmuxClient,
    name: &str,
    cancel: &CancellationToken,
) -> Option<PaneTarget> {
    let panes = tmux.list_panes(name, cancel).await.ok()?;
    crate::slots::agent_pane(&panes).map(|pane| PaneTarget::id(pane.id.clone()))
}

/// Look at session `name` once and, when it shows this dialog, take one
/// step toward the summary. True when a key was sent.
pub(super) async fn step(tmux: &TmuxClient, name: &str, cancel: &CancellationToken) -> bool {
    let Some(pane) = agent_pane(tmux, name, cancel).await else {
        return false;
    };
    let Ok(screen) = tmux.capture_pane(&pane, None, cancel).await else {
        return false;
    };
    let Some(key) = key_for(&screen) else {
        return false;
    };
    let sent = match key {
        Key::Enter => "Enter",
        Key::Up => "Up",
    };
    if let Err(error) = tmux.send_keys(&pane, &[sent], cancel).await {
        tracing::warn!(session = %name, %error, "could not answer Claude Code's resume-from-summary dialog");
        return false;
    }
    if key == Key::Up {
        return true;
    }
    let end = tokio::time::Instant::now() + CLOSE_WAIT;
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let open = tmux
            .capture_pane(&pane, None, cancel)
            .await
            .is_ok_and(|screen| screen.contains(EXPLAINER));
        if !open {
            tracing::info!(session = %name, "answered Claude Code's resume-from-summary dialog with the summary");
            return true;
        }
        if tokio::time::Instant::now() >= end {
            tracing::warn!(session = %name, "Claude Code's resume-from-summary dialog stayed open after wt chose the summary");
            return true;
        }
    }
}

/// Watch session `name`, just started on `--resume`, for `window`, and
/// answer this dialog whenever it shows. Runs beside the start; a person
/// attached sees it close.
pub(super) fn watch(tmux: TmuxClient, name: String, window: Duration) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        let cancel = CancellationToken::new();
        let end = tokio::time::Instant::now() + window;
        let mut keys = 0;
        while keys < MAX_KEYS && tokio::time::Instant::now() < end {
            if tmux.session_exists(&name, &cancel).await.ok() != Some(true) {
                return;
            }
            if step(&tmux, &name, &cancel).await {
                keys += 1;
            }
            tokio::time::sleep(POLL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIALOG: &str = "
 Resuming the full session uses a lot of your usage limits. Resuming from a summary uses less.

 ❯ 1. Resume from summary (instant, recommended)
   2. Resume full session as-is
";

    #[test]
    fn only_this_dialog_is_answered_and_always_with_the_summary() {
        assert_eq!(key_for(DIALOG), Some(Key::Enter));
        let full = DIALOG
            .replace("❯ 1.", "  1.")
            .replace("   2. Resume full", " ❯ 2. Resume full");
        assert_eq!(key_for(&full), Some(Key::Up));
        // Another dialog with a cursor, the trust prompt, a permission ask.
        assert_eq!(
            key_for(
                " ❯ No, exit
   Yes, I trust this folder
"
            ),
            None
        );
        assert_eq!(
            key_for(
                " Do you want to proceed?
 ❯ 1. Yes
   2. No
"
            ),
            None
        );
        // Its options quoted without its explanation (a transcript that
        // talks about it), or with no option under the cursor.
        assert_eq!(
            key_for(
                "❯ 1. Resume from summary (instant, recommended)
  2. Resume full session as-is
"
            ),
            None
        );
        assert_eq!(key_for(&DIALOG.replace('❯', " ")), None);
        assert_eq!(key_for(""), None);
    }
}
