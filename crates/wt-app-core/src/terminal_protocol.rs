//! The terminal protocol: a board process (the terminal) and the wt service
//! (the engine with its controller and terminal hub) on one machine, over a
//! Unix stream socket. NDJSON frames with the worker protocol's framing and
//! bound ([`host_protocol::encode`], [`host_protocol::read`]). See
//! docs/architecture.md ("Terminal service").
//!
//! The terminal presents what it hears as the same `SourceHandle<Board>`
//! and `wt_tui::UiActions` an in-process board gets; the frames carry
//! exactly what crosses those two.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wt_runtime::{Demand, DomainMap, SourceState};
use wt_tui::{
    Board, CreationPlacementAccepted, CreationPrepared, HandoffStep, UiAction, UiEvent, UiReply,
    ViewState,
};

pub use crate::host_protocol::{MAX_FRAME_BYTES, encode, read};

/// 1: the first terminal protocol. A terminal and a service of different
/// builds never talk, so this only names the shape for diagnostics.
pub const TERMINAL_PROTOCOL: u32 = 1;

/// A digest of a fully loaded configuration. Feed only: a configuration's
/// debug form may hold credentials, so neither it nor anything from which it
/// could be read is ever logged or sent.
pub fn config_fingerprint(config: &wt_config::Config) -> String {
    // Whether boards use the service says nothing about how the service
    // runs; `WT_SERVICE` differs between a board and `wt service start`
    // without either having changed what the engine would do.
    let mut config = config.clone();
    config.service.enabled = false;
    format!("{:x}", Sha256::digest(format!("{config:?}").as_bytes()))
}

/// Which of the terminal's request queues a request came from. The service
/// keeps each one's full-queue behaviour: a user request that finds its
/// queue full is refused aloud, a background read is dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    User,
    Background,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol: u32,
    pub build: String,
    /// [`config_fingerprint`] of the terminal's configuration.
    pub config: String,
    /// The board is starting, not reconnecting.
    pub starting: bool,
    pub pid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Frames are encoded or decoded one at a time and never held in bulk."
)]
pub enum ClientFrame {
    /// The first frame, and only then.
    Hello(ClientHello),
    /// `id` and `generation` are the terminal's own; the service never
    /// rewrites them and answers under them.
    Request {
        id: u64,
        generation: u64,
        action: UiAction,
        channel: Channel,
    },
    /// The request's in-memory cancellation token fired.
    Cancel {
        id: u64,
    },
    Event(UiEvent),
    Views(ViewState),
    /// What the terminal asked of its board source.
    Demand(Demand),
    /// Sent instead of a hello by the `wt service` commands and by a
    /// starting board that must restart the service: the connection
    /// carries this one request and its answer, never a board.
    Control(Control),
}

/// What a control connection asks of the service. Every build reads these
/// the same way: a board asks a service of another build to restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    /// Drain and exit so that whoever asked starts it again. Boards
    /// attached meanwhile reconnect.
    Restart { reason: String },
    /// Drain and exit; boards stay disconnected until it is started again.
    Shutdown,
    /// Answered with [`ServerFrame::Status`].
    Status,
}

/// Who restarts the service when it must restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceManager {
    None,
    Launchd,
    Systemd,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceHello {
    pub protocol: u32,
    pub build: String,
    pub pid: u32,
    /// [`config_fingerprint`] of the configuration the service loaded.
    pub config: String,
    /// The service's process clock epoch (`wt_runtime::Stamp::epoch`): the
    /// clock of every accept stamp and board stamp it sends.
    pub clock_epoch: u64,
    pub keep_running: bool,
    pub manager: ServiceManager,
    pub started_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoodbyeReason {
    Restart,
    Shutdown,
}

impl GoodbyeReason {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Restart => "the wt service is restarting",
            Self::Shutdown => "the wt service was stopped",
        }
    }

    /// What a request is told while the service drains.
    pub fn refusal(self) -> &'static str {
        match self {
            Self::Restart => "the wt service is restarting",
            Self::Shutdown => "the wt service is stopping",
        }
    }
}

/// The service's answer to [`Control::Status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub hello: ServiceHello,
    pub version: String,
    /// Boards attached now.
    pub boards: usize,
    /// Requests the controller has queued or running.
    pub in_flight: usize,
    /// Set once the service has begun to drain.
    #[serde(default)]
    pub stopping: Option<GoodbyeReason>,
}

/// One snapshot of the service's board source: everything
/// `wt_tui::Model::apply` reads from a `SourceSnapshot<Board>`. Domain
/// stamps are on the service's clock (`ServiceHello::clock_epoch`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoardFrame {
    pub data: Option<Arc<Board>>,
    pub state: SourceState,
    pub domains: DomainMap,
}

impl BoardFrame {
    pub fn of(snapshot: &wt_runtime::SourceSnapshot<Board>) -> Self {
        Self {
            data: snapshot.data().cloned(),
            state: snapshot.state().clone(),
            domains: snapshot.domains().clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Board frames dominate; they are encoded once and shared as bytes."
)]
pub enum ServerFrame {
    Hello(ServiceHello),
    /// The service will not serve this terminal; the reason says why and
    /// what to do. The connection closes after it. `service` describes the
    /// service when the refusal is about which build or configuration it
    /// runs, so the board can decide what to do about it.
    Refuse {
        reason: String,
        #[serde(default)]
        service: Option<ServiceHello>,
    },
    /// The answer to [`Control::Status`].
    Status(ServiceStatus),
    Board(BoardFrame),
    Reply(TerminalReply),
    /// The service is going away; the connection closes after it.
    Goodbye {
        reason: GoodbyeReason,
    },
}

/// A controller reply as the terminal receives it: [`UiReply`] with the
/// fields it skips in its own serialized form, which the worker protocol
/// must not carry and a terminal needs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TerminalReply {
    pub reply: UiReply,
    #[serde(default)]
    pub progress: Option<String>,
    #[serde(default)]
    pub operation_id: Option<u64>,
    #[serde(default)]
    pub ui_generation: Option<u64>,
    #[serde(default)]
    pub creation_prepared: Option<CreationPrepared>,
    #[serde(default)]
    pub creation_placement: Option<CreationPlacementAccepted>,
    #[serde(default)]
    pub handoff: Option<HandoffStep>,
}

impl From<UiReply> for TerminalReply {
    fn from(mut reply: UiReply) -> Self {
        Self {
            progress: reply.progress.take(),
            operation_id: reply.operation_id.take(),
            ui_generation: reply.ui_generation.take(),
            creation_prepared: reply.creation_prepared.take(),
            creation_placement: reply.creation_placement.take(),
            handoff: reply.handoff.take(),
            reply,
        }
    }
}

impl From<TerminalReply> for UiReply {
    fn from(frame: TerminalReply) -> Self {
        Self {
            progress: frame.progress,
            operation_id: frame.operation_id,
            ui_generation: frame.ui_generation,
            creation_prepared: frame.creation_prepared,
            creation_placement: frame.creation_placement,
            handoff: frame.handoff,
            ..frame.reply
        }
    }
}

/// Whether `reply` is the last the controller sends for its request:
/// progress lines, handoff steps and creation tickets come before it.
pub fn is_final(reply: &UiReply) -> bool {
    reply.progress.is_none()
        && reply.handoff.is_none()
        && reply.creation_prepared.is_none()
        && reply.creation_placement.is_none()
}

#[cfg(test)]
#[path = "terminal_protocol_tests.rs"]
mod tests;
