//! A slot's fresh start (`n`) and back step (`r`): the live process ends
//! and the slot starts on another conversation of its own.

use anyhow::{Context, Result, bail};
use wt_core::HarnessId;
use wt_platform::lock::FileLock;
use wt_tui::{SessionMode, SessionSelection};

use super::session_commands::{
    SessionEnd, ensure_harness_selection, resolve_target, session_name, stop_managed_session,
};
use super::{AppHarness, record_target_harness};
use crate::context::AppContext;

/// Which way a slot moves.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConversationSwap {
    /// A new conversation the slot never held.
    Fresh,
    /// The conversation it held before its last fresh start or back step.
    Back,
}

/// How long a gracefully closed harness has to leave its slot before a
/// fresh start gives up and leaves everything as it was.
const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Move the selected slot to a fresh conversation or back to its previous
/// one. `selection.live_slot` is the live session the request saw (none
/// when the slot was not live); a slot replaced or started since is refused
/// as stale and left alone. Returns the reply's message.
pub async fn swap_conversation(
    context: &AppContext,
    selection: &SessionSelection,
    swap: ConversationSwap,
) -> Result<String> {
    ensure_harness_selection(selection.target)?;
    if selection.mode != SessionMode::Resume && selection.live_slot.is_some() {
        bail!("a new session selection must not include a live slot");
    }
    let mut agent = resolve_target(context, selection.key.as_deref(), selection.target).await?;
    if agent.remote {
        bail!("a conversation swap must run on the worktree host");
    }
    if selection.harness == HarnessId::Claude
        && let Some(name) = selection.managed_name.as_ref()
    {
        agent.managed_name = Some(name.clone());
    }
    let managed_name = (selection.harness == HarnessId::Claude)
        .then(|| agent.managed_name.clone())
        .flatten();
    let key = wt_store::conversation_key(selection.harness.as_str(), managed_name.as_deref());
    let stored = agent
        .sessions
        .conversations
        .get(&key)
        .cloned()
        .unwrap_or_default();
    // Only Claude's ids are derived from the generation; the others go
    // back to the id recorded at the fresh start.
    let by_id = selection.harness != HarnessId::Claude;
    if swap == ConversationSwap::Back && !can_go_back(&stored, by_id) {
        bail!("{NOTHING_TO_GO_BACK_TO}");
    }
    let app = AppHarness::new(context);
    let name = session_name(&agent, selection.harness);
    let slug = agent.slug.clone();
    if selection.harness == HarnessId::Claude {
        let current = wt_harness::ClaudeSessionTarget {
            generation: agent.claude_generation_of(managed_name.as_deref()),
            slug: slug.clone(),
            cwd: agent.cwd.clone(),
            managed_name: managed_name.clone(),
        };
        let witness = selection
            .live_slot
            .as_ref()
            .map(|live| wt_harness::LiveWitness {
                tmux_id: live.id.clone(),
                created_at: live.created_at,
            });
        // Read again under the slot's locks, before anything is ended: a swap
        // another request made meanwhile moved the slot off what was seen.
        let validate = {
            let (database, slug, key) = (context.database.clone(), slug.clone(), key.clone());
            let generation = current.generation;
            async move {
                let now = database
                    .call(move |store| Ok(store.read_target_sessions()?))
                    .await
                    .map_err(|error| format!("read the slot's conversation: {error:#}"))?
                    .remove(&slug)
                    .and_then(|entry| entry.conversations.get(&key).cloned())
                    .unwrap_or_default();
                if now.generation != generation {
                    return Err(
                        "the slot moved to another conversation meanwhile; nothing was changed"
                            .to_owned(),
                    );
                }
                if swap == ConversationSwap::Back && !can_go_back(&now, false) {
                    return Err(NOTHING_TO_GO_BACK_TO.to_owned());
                }
                Ok(())
            }
        };
        let commit = {
            let current = current.clone();
            let database = context.database.clone();
            async move {
                let (slug, key) = (current.slug.clone(), key);
                let moved = database
                    .call(move |store| {
                        Ok(match swap {
                            ConversationSwap::Fresh => {
                                Some(store.start_fresh_conversation(&slug, &key, None)?)
                            }
                            ConversationSwap::Back => {
                                store.back_conversation(&slug, &key, None, false)?
                            }
                        })
                    })
                    .await
                    .map_err(|error| format!("record the slot's conversation: {error:#}"))?
                    .ok_or(NOTHING_TO_GO_BACK_TO)?;
                Ok(wt_harness::ClaudeSessionTarget {
                    generation: moved.after.generation,
                    ..current
                })
            }
        };
        match app
            .claude_sessions
            .replace_conversation(
                &current,
                witness.as_ref(),
                validate,
                commit,
                &context.cancellation,
            )
            .await
            .context("replace the Claude Code conversation")?
        {
            wt_harness::ReplaceOutcome::Replaced => {}
            wt_harness::ReplaceOutcome::Stale(why) => {
                return Err(crate::host_errors::stale(why));
            }
        }
    } else {
        // Deliveries wait for the swap, so none lands in a closing pane.
        let lock_dir = context.config.paths.cache_root.join("locks");
        let _sending = match super::session_commands::send_lock_key(selection.harness, &name) {
            Some(key) => Some(
                FileLock::acquire(
                    &lock_dir,
                    &key,
                    "swap the harness conversation",
                    &context.cancellation,
                )
                .await?,
            ),
            None => None,
        };
        if swap == ConversationSwap::Back {
            let now = context
                .database
                .call(move |store| Ok(store.read_target_sessions()?))
                .await?
                .remove(&slug)
                .and_then(|entry| entry.conversations.get(&key).cloned())
                .unwrap_or_default();
            if !can_go_back(&now, true) {
                bail!("{NOTHING_TO_GO_BACK_TO}");
            }
        }
        let sessions = app.session_inventory(context).await?;
        let live = sessions.iter().find(|session| session.name == name);
        let current_id = match (live, &selection.live_slot) {
            (None, None) => None,
            (Some(_), None) => {
                return Err(crate::host_errors::stale(format!(
                    "{name} started since the board showed it"
                )));
            }
            (None, Some(_)) => {
                return Err(crate::host_errors::stale(format!(
                    "{name} ended since the board showed it"
                )));
            }
            (Some(live), Some(_)) => {
                let current_id = live.harness_session_id.clone();
                stop_managed_session(context, selection, SessionEnd::Graceful).await?;
                wait_until_closed(context, &app, &name).await?;
                current_id
            }
        };
        let moved = context
            .database
            .call({
                let (slug, key, current_id) = (slug.clone(), key.clone(), current_id.clone());
                move |store| {
                    Ok(match swap {
                        ConversationSwap::Fresh => Some(store.start_fresh_conversation(
                            &slug,
                            &key,
                            current_id.as_deref(),
                        )?),
                        ConversationSwap::Back => {
                            store.back_conversation(&slug, &key, current_id.as_deref(), true)?
                        }
                    })
                }
            })
            .await?
            .context(NOTHING_TO_GO_BACK_TO)?;
        let resume = match swap {
            ConversationSwap::Fresh => None,
            ConversationSwap::Back => Some(
                moved
                    .before
                    .previous_id
                    .clone()
                    .context("the earlier conversation's id was not recorded")?,
            ),
        };
        app.ensure_started(
            selection.harness,
            &wt_harness::HarnessSpawnRequest {
                generation: 0,
                worktree_path: agent.cwd.clone(),
                slug: slug.clone(),
                managed_name: None,
                resume_session_id: resume,
                display_label: None,
            },
            context,
        )
        .await
        .context("start the harness on its new conversation")?;
    }
    record_target_harness(context, &agent, selection.harness).await;
    let label = wt_tui::harness_label(selection.harness);
    Ok(match swap {
        ConversationSwap::Fresh => format!("Started a fresh {label} conversation"),
        ConversationSwap::Back => format!("Resumed the earlier {label} conversation"),
    })
}

const NOTHING_TO_GO_BACK_TO: &str = "there is no earlier conversation to go back to";

/// Whether a slot has a conversation to go back to. `by_id`: the harness
/// resumes by the id recorded at the fresh start (all but Claude Code),
/// which a fresh start of a slot that was not running did not record.
fn can_go_back(stored: &wt_store::SlotConversation, by_id: bool) -> bool {
    stored.previous.is_some() && (!by_id || stored.previous_id.is_some())
}

/// Wait for a gracefully closed slot to leave tmux; a harness that does not
/// exit in time keeps its conversation and nothing new is started.
async fn wait_until_closed(context: &AppContext, app: &AppHarness, name: &str) -> Result<()> {
    let deadline = tokio::time::Instant::now() + CLOSE_WAIT;
    loop {
        let sessions = app.session_inventory(context).await?;
        if !sessions.iter().any(|session| session.name == name) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("{name} did not exit after Ctrl+D; its conversation was kept");
        }
        tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => bail!("cancelled while {name} exits"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
        }
    }
}

/// Make `harness` the one `F12`, the session palette and messages use on a
/// target with no live session of another harness (`Tab` in the palette).
/// A target whose harness is pinned by configuration keeps its pin.
pub async fn set_session_harness(
    context: &AppContext,
    key: Option<&str>,
    target: wt_tui::SessionTarget,
    harness: HarnessId,
) -> Result<String> {
    ensure_harness_selection(target)?;
    let agent = resolve_target(context, key, target).await?;
    if agent.remote {
        bail!("a session harness is recorded on the worktree's host");
    }
    let app = AppHarness::new(context);
    if app.harness_config.hidden.contains(&harness) {
        bail!("{} is hidden by [harness] configuration", harness.as_str());
    }
    if let Some(pinned) = app.pinned(&agent.slug, agent.kind) {
        if pinned == harness {
            return Ok(format!(
                "{} uses {}",
                agent.slug,
                wt_tui::harness_label(harness)
            ));
        }
        bail!(
            "{} is pinned to {} by [harness] configuration",
            agent.slug,
            pinned.as_str()
        );
    }
    let slug = agent.slug.clone();
    context
        .database
        .call(move |store| Ok(store.set_target_harness(&slug, harness.as_str())?))
        .await
        .context("record the target's harness")?;
    Ok(format!(
        "{} uses {}",
        agent.slug,
        wt_tui::harness_label(harness)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` on a Codex slot that was not running records no id; `r` must
    /// then refuse before it closes anything, while Claude Code, whose ids
    /// are derived, can go back.
    #[test]
    fn back_needs_a_recorded_id_for_harnesses_wt_does_not_derive() {
        let fresh_while_stopped = wt_store::SlotConversation {
            generation: 7,
            previous: Some(0),
            highest: 1,
            previous_id: None,
        };
        assert!(!can_go_back(&fresh_while_stopped, true));
        assert!(can_go_back(&fresh_while_stopped, false));
        let recorded = wt_store::SlotConversation {
            previous_id: Some("thread".into()),
            ..fresh_while_stopped
        };
        assert!(can_go_back(&recorded, true));
        assert!(!can_go_back(&wt_store::SlotConversation::default(), false));
    }
}
