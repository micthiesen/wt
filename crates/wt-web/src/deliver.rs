//! Hands accepted messages to the manager, one at a time and in the order
//! they were accepted. A message is tried again only when wt knows nothing
//! was sent.

use std::{sync::Arc, time::Duration};

use tokio_util::sync::CancellationToken;
use wt_ops::action_dispatch::{ManagerSend, send_to_manager};
use wt_store::WebMessageState as State;

use crate::hub::Hub;

/// The wait after a send that did not happen, doubled each time in a row.
const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_MOST: Duration = Duration::from_secs(30);
/// How often a session that could not take a message is looked at again.
const HOLD_POLL: Duration = Duration::from_secs(1);

pub async fn run(hub: Arc<Hub>, token: CancellationToken) {
    let mut retry = RETRY_FIRST;
    // The first pass picks up what the last process left accepted.
    let mut wait = Duration::ZERO;
    loop {
        tokio::select! {
            biased;
            () = token.cancelled() => return,
            () = tokio::time::sleep(wait) => {}
            () = hub.accepted.notified() => {}
        }
        wait = match deliver_all(&hub, &token).await {
            Ok(Pass::Done) => {
                retry = RETRY_FIRST;
                // A signal can be lost only by this process ending, but the
                // look costs one indexed read.
                Duration::from_secs(60)
            }
            Ok(Pass::Held) => HOLD_POLL,
            Ok(Pass::NotSent) => {
                let wait = retry;
                retry = (retry * 2).min(RETRY_MOST);
                wait
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "phone messages cannot be delivered now");
                RETRY_MOST
            }
        };
    }
}

/// A send's reason for a phone: a session that did not start gives several
/// lines of its terminal after the first one.
fn brief(reason: &str) -> String {
    let first = reason.lines().find(|line| !line.trim().is_empty());
    wt_core::sanitize_terminal_text(first.unwrap_or_default())
        .trim_end_matches(" Before:")
        .chars()
        .take(200)
        .collect()
}

enum Pass {
    /// Nothing accepted is left.
    Done,
    /// The session cannot take a message now.
    Held,
    NotSent,
}

async fn deliver_all(hub: &Hub, token: &CancellationToken) -> anyhow::Result<Pass> {
    let database = &hub.context.database;
    loop {
        if token.is_cancelled() {
            return Ok(Pass::Held);
        }
        if let Some(reason) = hub.holds_messages() {
            let waiting = database
                .call(move |store| {
                    let waiting = store
                        .web_messages()?
                        .iter()
                        .any(|message| message.state == State::Accepted);
                    let changed = waiting && store.web_hold_reason(Some(reason))?;
                    Ok((waiting, changed))
                })
                .await?;
            if waiting.1 {
                hub.messages_changed();
            }
            return Ok(if waiting.0 { Pass::Held } else { Pass::Done });
        }
        let begun = hub.begin_delivery().await?;
        let Some(message) = begun else {
            return Ok(Pass::Done);
        };
        hub.messages_changed();
        let sent = send_to_manager(&hub.context, &message.text, message.steer).await;
        let (to, detail) = match &sent {
            ManagerSend::HandedOver { unsteered } => {
                (State::Submitted, unsteered.as_deref().map(brief))
            }
            ManagerSend::NotSent(reason) => (State::Accepted, Some(brief(reason))),
            ManagerSend::Uncertain(reason) => (State::Uncertain, Some(brief(reason))),
        };
        tracing::info!(
            message = %message.id,
            state = ?to,
            reason = detail.as_deref().unwrap_or_default(),
            "phone message handed to the manager"
        );
        let id = message.id.clone();
        // The transcript may have shown it already, which stands.
        let stored = database
            .call(move |store| {
                Ok(store.web_advance(&id, &[State::Delivering], to, detail.as_deref())?)
            })
            .await;
        hub.end_delivery();
        hub.messages_changed();
        stored?;
        if matches!(sent, ManagerSend::NotSent(_)) {
            return Ok(Pass::NotSent);
        }
    }
}
