//! The terminal protocol: a board process (the terminal) and the wt service
//! (the engine with its controller and terminal hub) on one machine, over a
//! Unix stream socket, as bounded NDJSON frames ([`encode`], [`read`]).
//!
//! The terminal presents what it hears as the same `SourceHandle<Board>`
//! and `wt_board::UiActions` an in-process board gets; the frames carry
//! exactly what crosses those two. The cut is there, and not at the host
//! service below the controller, so that every accept stamp and the reads
//! that settle it come from one process on one clock.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wt_board::{
    Board, CreationPlacementAccepted, CreationPrepared, HandoffStep, UiAction, UiEvent, UiReply,
    ViewState,
};
use wt_runtime::{Demand, DomainMap, SourceState};

/// The bound on one frame over the terminal socket. The socket is local and
/// private to the user, and a board with long log tails and session menus
/// on a large fleet can pass 8 MiB, so the bound only keeps a runaway frame
/// from taking unbounded memory.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// One NDJSON frame for the terminal socket, within [`MAX_FRAME_BYTES`].
pub fn encode<T: Serialize>(value: &T) -> anyhow::Result<Vec<u8>> {
    encode_within(value, MAX_FRAME_BYTES)
}

/// [`encode`] within `limit` bytes.
pub fn encode_within<T: Serialize>(value: &T, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() >= limit {
        anyhow::bail!(
            "a protocol frame of {} MiB exceeds the {} MiB limit",
            bytes.len().div_ceil(1024 * 1024),
            limit / (1024 * 1024)
        );
    }
    bytes.push(b'\n');
    Ok(bytes)
}

/// The next frame from the terminal socket, within [`MAX_FRAME_BYTES`].
/// `read_until` alone would allocate without bound on a runaway frame, so
/// the read goes through `take` and a truncated frame is an error.
pub async fn read<T: serde::de::DeserializeOwned, R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> anyhow::Result<Option<T>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut bytes = Vec::new();
    let length = reader
        .take((MAX_FRAME_BYTES + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .await?;
    if length == 0 {
        return Ok(None);
    }
    if length > MAX_FRAME_BYTES || bytes.last() != Some(&b'\n') {
        anyhow::bail!("truncated or oversized protocol frame");
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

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
}

/// 1: Status, Restart and Shutdown over a control connection. 2: Replace.
/// A service that does not know a request refuses it by name, so a caller
/// can fall back to an older one.
///
/// A control connection is the one surface two builds share: `wt service
/// status`, `stop` and `restart`, a board restarting a service of another
/// build, and the reconcile a freshly installed build runs after an update
/// all speak it to whatever build serves. So its frames only ever gain
/// fields, every field a reader needs has a default, and a reader ignores
/// what it does not know. A board connection is not like this: it needs the
/// exact build.
pub const CONTROL_PROTOCOL: u32 = 2;

/// The first frame of a control connection,
/// `{"hello":{"role":"control",...}}`. A board's hello names no role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlHello {
    pub role: ControlRole,
    #[serde(default)]
    pub control_protocol: u32,
    #[serde(default)]
    pub build: String,
    #[serde(default)]
    pub pid: u32,
}

impl ControlHello {
    pub fn new() -> Self {
        Self {
            role: ControlRole::Control,
            control_protocol: CONTROL_PROTOCOL,
            build: crate::build_info::build_id().to_owned(),
            pid: std::process::id(),
        }
    }
}

impl Default for ControlHello {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlRole {
    Control,
}

/// What a control client sends: its hello, then one request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlFrame {
    Hello(ControlHello),
    Request(Control),
}

/// Whether a connection's first frame opens a control connection.
pub fn is_control_hello(frame: &serde_json::Value) -> bool {
    frame
        .pointer("/hello/role")
        .and_then(serde_json::Value::as_str)
        == Some("control")
}

/// The service's one answer on a control connection; it closes after it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlReply {
    Status(ControlStatus),
    /// The stop or restart was taken; this is the goodbye boards hear.
    Goodbye {
        reason: GoodbyeReason,
    },
    /// The service did not take the request (one it does not know).
    Refuse {
        reason: String,
    },
}

/// What one control request asks of the service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    /// Drain, then run again in the same process: the install's stable
    /// launcher when the service was started from one (so an update lands
    /// on the installed build), else its own executable. Boards attached
    /// meanwhile reconnect.
    Restart {
        #[serde(default)]
        reason: String,
    },
    /// Drain and exit; boards stay disconnected until it is started again.
    Shutdown,
    /// Drain and exit as [`Self::Shutdown`], but boards hear a restart:
    /// the caller starts the next service itself (`wt service restart`
    /// from a shell, a board replacing a service of another build), so
    /// they reconnect instead of telling the person to start it.
    Replace {
        #[serde(default)]
        reason: String,
    },
    /// Answered with [`ControlReply::Status`].
    Status,
}

/// Who restarts the service when it must restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceManager {
    None,
    Launchd,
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

/// The service's answer to [`Control::Status`]. Read by other builds:
/// every field defaults, and a value this build cannot read (a manager or
/// a goodbye reason a newer build added) reads as absent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlStatus {
    pub control_protocol: u32,
    /// The service's [`TERMINAL_PROTOCOL`].
    pub protocol: u32,
    pub build: String,
    pub version: String,
    pub pid: u32,
    pub started_at_ms: u64,
    /// [`config_fingerprint`] of the configuration the service loaded.
    pub config: String,
    pub keep_running: bool,
    #[serde(deserialize_with = "lenient")]
    pub manager: Option<ServiceManager>,
    /// Boards attached now.
    pub boards: usize,
    /// Requests the controller has queued or running.
    pub in_flight: usize,
    /// Set once the service has begun to drain.
    #[serde(deserialize_with = "lenient")]
    pub stopping: Option<GoodbyeReason>,
    /// The install root the service was started from, when it was: a
    /// restart in place runs that install's stable launcher, and so its
    /// installed build. Absent for a development binary, which restarts as
    /// itself.
    pub install_root: Option<String>,
    /// Where the service's environment came from: inherited from whoever
    /// spawned it, the login shell (a service manager started it), or a
    /// minimal one when reading the login shell failed, with why.
    pub environment: Option<String>,
}

impl ControlStatus {
    pub fn of(hello: &ServiceHello, version: &str) -> Self {
        Self {
            control_protocol: CONTROL_PROTOCOL,
            protocol: hello.protocol,
            build: hello.build.clone(),
            version: version.to_owned(),
            pid: hello.pid,
            started_at_ms: hello.started_at_ms,
            config: hello.config.clone(),
            keep_running: hello.keep_running,
            manager: Some(hello.manager),
            ..Self::default()
        }
    }
}

/// A value of a type this build may not know all of: absent when it does
/// not read.
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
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
    Board(BoardFrame),
    /// The board could not be sent (it would not fit in a frame): boards
    /// keep their last one and show it as failed with this reason until a
    /// board that fits arrives.
    BoardFailed {
        reason: String,
    },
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
