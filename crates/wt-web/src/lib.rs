//! The phone page (`[web]`): the manager session's conversation and a way to
//! write to it, for the one person who runs wt.
//!
//! Whoever is signed in can make an agent run anything on this machine, so
//! treat a hole here as remote code execution:
//! - Nothing listens unless `[web] enabled` is set, and only the wt service
//!   of the primary repository listens (`run`).
//! - TLS always, with a certificate wt makes (`tls`); no plain HTTP, on any
//!   address.
//! - Signing in takes a code that `wt web pair` prints on this machine; with
//!   none open there is nothing to guess (`auth`). A phone then holds a random
//!   credential in a cookie no script can read, and wt stores its hash.
//! - Every request with data behind it goes through `http::signed_in`, and
//!   what the page needs to load carries nothing private.
//! - No message text, code or credential is logged or put in a URL.
//!
//! It adds no way of its own to read or steer a session. Text comes from
//! `wt_harness::claude_conversation`, the session's state from the board, and
//! messages leave by `wt_ops::action_dispatch::send_to_manager`. A question
//! or an approval is shown and never answered: the terminal and the board do.
//!
//! A message is stored before the phone hears wt has it (`wt_store`'s
//! `web_messages`), handed over once (`deliver`), and moves on only on
//! evidence from the transcript (`hub`).

mod auth;
mod deliver;
mod http;
mod hub;
mod tls;

pub use auth::{CODE_LIFE, new_code, pairing_code_hash};
pub use tls::certificate_file;

use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use wt_app_core::context::AppContext;
use wt_board::Board;
use wt_runtime::SourceHandle;

/// Serve the page until `token` is cancelled. Returns at once when this
/// repository does not serve it.
pub async fn run(context: AppContext, board: SourceHandle<Board>, token: CancellationToken) {
    if !context.config.web.enabled || !context.config.is_primary() {
        return;
    }
    let context = AppContext {
        cancellation: token.clone(),
        ..context
    };
    let hub = Arc::new(hub::Hub::new(context, board));
    // A board with `WT_SERVICE=off` can run beside the service. Whoever holds
    // the port is the one that delivers: a second one would reorder messages
    // and take the first one's hand-over for abandoned.
    let Some(listener) = http::listen(&hub, &token).await else {
        return;
    };
    tokio::join!(
        http::serve(hub.clone(), listener, token.clone()),
        hub.clone().watch(token.clone()),
        deliver::run(hub, token),
    );
}
