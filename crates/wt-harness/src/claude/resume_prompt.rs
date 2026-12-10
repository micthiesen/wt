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

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use tokio_util::sync::CancellationToken;
use wt_tmux::{OptionScope, PaneTarget, TmuxClient};

use super::lifecycle::SessionLock;

const SUMMARY: &str = "Resume from summary (instant";
const FULL: &str = "Resume full session as-is";
const EXPLAINER: &str = "Resuming the full session uses a lot of your usage limits";

/// How long after a resume starts wt watches for the dialog: a long
/// conversation takes a while to load before Claude Code asks.
pub(super) const WATCH: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(1);
/// How long a pressed Enter has to close the dialog.
const CLOSE_WAIT: Duration = Duration::from_secs(10);
/// Keys wt sends to one process at most, whichever wt process sends them,
/// so a dialog that does not respond as expected is left to the person.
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

/// The pane option that counts the keys wt sent to the process now in
/// the pane, as `<pane pid>:<count>`: kept with the session, so every
/// process that answers shares one count, and a new process starts at 0.
const KEYS_OPTION: &str = "@wt-resume-prompt-keys";

fn lock_key(name: &str) -> String {
    format!("__claude_resume_prompt__{name}")
}

/// Look at session `name` once and, when it shows this dialog, take one
/// step toward the summary. Under a lock per session, so only one process
/// (the one that started it, a sender, the engine) looks and presses at a
/// time; another finds the lock held and leaves it. True when a key was
/// sent.
pub(super) async fn step(
    tmux: &TmuxClient,
    lock_dir: &Path,
    name: &str,
    cancel: &CancellationToken,
) -> bool {
    let Ok(Some(_owner)) =
        SessionLock::acquire_within(lock_dir, &lock_key(name), Duration::ZERO, cancel).await
    else {
        return false;
    };
    let Ok(panes) = tmux.list_panes(name, cancel).await else {
        return false;
    };
    let Some((pane, pid)) = crate::slots::agent_pane(&panes)
        .and_then(|pane| Some((PaneTarget::id(pane.id.clone()), pane.pid?)))
    else {
        return false;
    };
    let scope = OptionScope::Pane(pane.clone());
    let sent_before = tmux
        .get_option(&scope, KEYS_OPTION, cancel)
        .await
        .ok()
        .flatten()
        .and_then(|value| {
            let (owner, count) = value.split_once(':')?;
            (owner == pid.to_string()).then(|| count.parse::<usize>().ok())?
        })
        .unwrap_or(0);
    if sent_before >= MAX_KEYS {
        return false;
    }
    let Ok(screen) = tmux.capture_pane(&pane, None, cancel).await else {
        return false;
    };
    let Some(key) = key_for(&screen) else {
        return false;
    };
    // Counted before it is sent: a count that cannot be kept sends nothing.
    let counted = format!("{pid}:{}", sent_before + 1);
    if let Err(error) = tmux
        .set_option(&scope, KEYS_OPTION, Some(&counted), cancel)
        .await
    {
        tracing::warn!(session = %name, %error, "could not record a key for Claude Code's resume-from-summary dialog; leaving it");
        return false;
    }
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
        // Only the process the key went to: a pane id can name another
        // process's pane once its session ended.
        let same = tmux.list_panes(name, cancel).await.is_ok_and(|panes| {
            crate::slots::agent_pane(&panes)
                .is_some_and(|now| now.id == pane.as_str() && now.pid == Some(pid))
        });
        let open = same
            && tmux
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
/// answer this dialog whenever it shows. Runs beside the start and ends
/// with this process; the engine's pass (`answer_resume_prompts`) covers a
/// session whose starter exits first. A person attached sees it close.
pub(super) fn watch(tmux: TmuxClient, lock_dir: PathBuf, name: String, window: Duration) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        let cancel = CancellationToken::new();
        let end = tokio::time::Instant::now() + window;
        while tokio::time::Instant::now() < end {
            if tmux.session_exists(&name, &cancel).await.ok() != Some(true) {
                return;
            }
            step(&tmux, &lock_dir, &name, &cancel).await;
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
