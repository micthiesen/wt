//! The person's answers from the board: to a prompt open in an agent's
//! session, and to the ask of a needs-human status. Both carry what the
//! board showed, and nothing is passed on when that is no longer what is
//! asked.

use anyhow::{Result, bail};
use wt_app_core::{context::AppContext, host_errors::stale};
use wt_core::prompt::{PromptAnswer, PromptSeen};
use wt_harness::claude_prompts::{self, AnswerOutcome};
use wt_ops::action_dispatch::{PersonSend, send_to_agent};
use wt_tui::{Board, SessionTarget, StatusClaim, UiReply};

use crate::controller_actions::{SetStatus, checkout, set_status, stale_status, status_claim};

pub(crate) async fn answer_prompt(
    ctx: &AppContext,
    key: Option<&str>,
    target: SessionTarget,
    seen: &PromptSeen,
    answer: &PromptAnswer,
) -> Result<UiReply> {
    // The controller has made the key this repository's slug.
    let slug = match (key, target) {
        (Some(slug), SessionTarget::Harness) => slug.to_owned(),
        (None, target) => match wt_app_core::harness::AppHarness::new(ctx).slot_agent(target) {
            Some(agent) => agent.slug,
            None => bail!("that session answers no prompts"),
        },
        _ => bail!("that session answers no prompts"),
    };
    let dir = claude_prompts::prompt_dir(&ctx.config.paths.cache_root);
    match claude_prompts::answer(&dir, &slug, seen, answer).await {
        AnswerOutcome::Taken => Ok(UiReply::message("Answered")),
        AnswerOutcome::Stale(why) => Err(stale(why)),
        AnswerOutcome::Uncertain(why) => {
            tracing::warn!(slug, why, "a prompt's answer is uncertain");
            Ok(UiReply::uncertain(why))
        }
    }
}

/// Send the answer to the row's agent as the person's message, then say the
/// row is being worked on: an ask that was answered is `working`, which the
/// agent asserts when it resumes from words typed into its session, and wt
/// asserts here because here it knows the words were the answer.
pub(crate) async fn answer_ask(
    ctx: &AppContext,
    board: Option<&Board>,
    key: &str,
    seen: StatusClaim,
    text: &str,
) -> Result<UiReply> {
    let text = text.trim();
    if text.is_empty() {
        bail!("an empty answer is not sent");
    }
    let checkout = checkout(ctx, board, key).await?;
    let slug = checkout.slug.clone();
    let current = ctx
        .database
        .call(move |store| {
            let state = store.read_wt_state()?;
            Ok(wt_store::stored_work_status(&state, &slug)
                .as_ref()
                .map(status_claim))
        })
        .await?;
    if current.as_ref() != Some(&seen) || seen.state != wt_core::WorkState::NeedsHuman.as_str() {
        return Err(stale_status(current));
    }
    match send_to_agent(ctx, &checkout.slug, &checkout.path, text).await {
        PersonSend::HandedOver { .. } => {}
        PersonSend::NotSent(why) => bail!("not sent: {why}"),
        PersonSend::Uncertain(why) => {
            return Ok(UiReply::uncertain(format!(
                "wt cannot tell whether the agent got the answer ({why}); look at the session"
            )));
        }
    }
    let working = SetStatus {
        state: Some(wt_core::WorkState::Working.as_str().into()),
        note: None,
        verify: None,
        verify_in: None,
        seen: Some(wt_tui::Seen(Some(seen))),
    };
    // The agent may have said more since: its newer status stands.
    if let Err(error) = set_status(ctx, board, key, working).await {
        tracing::info!(slug = checkout.slug, error = %format!("{error:#}"), "an answered ask keeps its newer status");
    }
    let label = wt_ops::commands::resolve::worktree_label(ctx, &checkout.slug).await;
    Ok(UiReply::message(format!("Answered {label}")))
}
