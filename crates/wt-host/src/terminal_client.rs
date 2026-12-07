//! A board's connection to the wt service. It presents what it hears as the
//! same `SourceHandle<Board>` and `UiActions` an in-process board gets, so
//! the terminal loop cannot tell the difference: a relay source that
//! publishes every board frame, and actions pumped over the socket. See
//! docs/architecture.md ("Terminal service").
//!
//! The connection (`Link`) is separate from what the board is owed
//! (`Session`): a reconnect can hand the same session a new link, keeping
//! the handles the board holds.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wt_app_core::terminal_protocol::{
    Channel, ClientFrame, ClientHello, ServerFrame, ServiceHello, encode, is_final, read,
};
use wt_runtime::{RelayPublisher, RelaySnapshots, SourceHandle, TaskScope};
use wt_tui::{ActionController, Board, UiAction, UiActions, UiReply, UiRequest};

/// How long the service has to answer a hello.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// What a board tells the person when it cannot reach the service.
pub const NOT_CONNECTED: &str = "the wt service is not connected";

const RELAY_REASON: &str = "a relay of the wt service's board; the service's own sources restore and persist what may be cached";

#[derive(Debug)]
pub enum ConnectError {
    /// Nothing listens on the socket.
    Absent(io::Error),
    /// The service answered and will not serve this board.
    Refused(String),
    Failed(anyhow::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent(error) => write!(formatter, "no wt service is running ({error})"),
            Self::Refused(reason) => {
                write!(formatter, "the wt service refused this board: {reason}")
            }
            Self::Failed(error) => {
                write!(formatter, "could not connect to the wt service: {error:#}")
            }
        }
    }
}

impl std::error::Error for ConnectError {}

/// A board's connection, as the terminal loop takes it.
pub struct Connected {
    pub hello: ServiceHello,
    pub board: SourceHandle<Board>,
    pub actions: UiActions,
    /// Fired once the connection is lost, after the board has been told.
    pub lost: CancellationToken,
}

/// Connect to the service at `socket` and say hello. The returned handles
/// stay valid after the connection is lost: the board then shows the reason
/// and every request fails with [`NOT_CONNECTED`].
pub async fn connect(
    scope: &TaskScope,
    socket: &Path,
    hello: ClientHello,
) -> Result<Connected, ConnectError> {
    let link = Link::open(socket, hello).await?;
    let service = link.service.clone();
    let (board, publisher) = wt_runtime::relay_channel(scope, "service-board", RELAY_REASON);
    let (actions, controller) = wt_tui::action_channel();
    // Accept stamps and board stamps arrive on the service's clock.
    actions.clock.set(service.clock_epoch);
    let lost = CancellationToken::new();
    let session = Session {
        snapshots: publisher.snapshots(),
        publisher,
        controller,
        owed: Owed::default(),
        cancels: mpsc::unbounded_channel(),
    };
    let stop = scope.token();
    let signal = lost.clone();
    scope.spawn(async move {
        let mut session = session;
        let Some(reason) = session.run(link, &stop).await else {
            return;
        };
        tracing::warn!(%reason, "the wt service connection was lost");
        session.lose(&reason).await;
        signal.cancel();
        session.serve_disconnected(&stop).await;
    });
    Ok(Connected {
        hello: service,
        board,
        actions,
        lost,
    })
}

/// One socket to the service, past its hello.
pub(crate) struct Link {
    service: ServiceHello,
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Link {
    pub(crate) async fn open(socket: &Path, hello: ClientHello) -> Result<Self, ConnectError> {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                    ConnectError::Absent(error)
                }
                _ => ConnectError::Failed(error.into()),
            })?;
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let bytes = encode(&ClientFrame::Hello(hello)).map_err(ConnectError::Failed)?;
        writer
            .write_all(&bytes)
            .await
            .map_err(|error| ConnectError::Failed(error.into()))?;
        let answer = tokio::time::timeout(HELLO_TIMEOUT, read::<ServerFrame, _>(&mut reader))
            .await
            .map_err(|_| {
                ConnectError::Failed(anyhow::anyhow!(
                    "the service did not answer within {HELLO_TIMEOUT:?}"
                ))
            })?
            .map_err(ConnectError::Failed)?;
        match answer {
            Some(ServerFrame::Hello(service)) => Ok(Self {
                service,
                reader,
                writer,
            }),
            Some(ServerFrame::Refuse { reason }) => Err(ConnectError::Refused(reason)),
            Some(ServerFrame::Goodbye { reason }) => {
                Err(ConnectError::Refused(reason.describe().to_owned()))
            }
            Some(_) => Err(ConnectError::Failed(anyhow::anyhow!(
                "the service spoke before its hello"
            ))),
            None => Err(ConnectError::Failed(anyhow::anyhow!(
                "the service closed the connection during hello"
            ))),
        }
    }
}

/// Requests the board sent that have no final reply yet, by the board's id.
#[derive(Clone, Default)]
struct Owed(Arc<Mutex<HashMap<u64, OwedRequest>>>);

struct OwedRequest {
    generation: u64,
    action: UiAction,
    /// Ends the watch on the request's cancellation token.
    settled: CancellationToken,
}

impl Owed {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, OwedRequest>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn settle(&self, reply: &UiReply) {
        if is_final(reply)
            && let Some(id) = reply.operation_id
            && let Some(owed) = self.lock().remove(&id)
        {
            owed.settled.cancel();
        }
    }
}

/// What the board holds a connection for: its endpoint, its board relay,
/// and the requests it is owed answers to.
struct Session {
    publisher: RelayPublisher<Board>,
    snapshots: RelaySnapshots<Board>,
    controller: ActionController,
    owed: Owed,
    cancels: (mpsc::UnboundedSender<u64>, mpsc::UnboundedReceiver<u64>),
}

impl Session {
    /// Carry the board over `link` until it is lost (`Some(reason)`) or the
    /// board or process is done with it (`None`).
    async fn run(&mut self, link: Link, stop: &CancellationToken) -> Option<String> {
        let Link {
            reader, mut writer, ..
        } = link;
        // Decoding runs apart from writing, so a board frame being decoded
        // never holds up a key the person pressed.
        let mut reading = tokio::spawn(read_loop(
            reader,
            self.snapshots.clone(),
            self.controller.replies.clone(),
            self.owed.clone(),
        ));
        let mut views = self.controller.views.clone();
        views.mark_changed();
        let ended = loop {
            let frame = tokio::select! {
                biased;
                () = stop.cancelled() => break None,
                read = &mut reading => break Some(match read {
                    Ok(reason) => reason,
                    Err(error) => format!("the connection reader stopped: {error}"),
                }),
                request = self.controller.requests.recv() => match request {
                    Some(request) => self.request(request, Channel::User),
                    // The board is gone.
                    None => break None,
                },
                Some(request) = self.controller.background.recv() => self.request(request, Channel::Background),
                changed = views.changed() => match changed {
                    Ok(()) => ClientFrame::Views(views.borrow_and_update().clone()),
                    Err(_) => break None,
                },
                Some(event) = self.controller.events.recv() => ClientFrame::Event(event),
                Some(()) = self.publisher.requested() => ClientFrame::Demand(self.publisher.take_demand()),
                Some(id) = self.cancels.1.recv() => ClientFrame::Cancel { id },
            };
            let sent = match encode(&frame) {
                Ok(bytes) => writer.write_all(&bytes).await,
                Err(error) => {
                    tracing::error!(%error, "terminal frame not sent to the service");
                    Ok(())
                }
            };
            if let Err(error) = sent {
                break Some(format!("writing to the service failed: {error}"));
            }
        };
        if ended.is_none() {
            let _ = writer.shutdown().await;
        }
        reading.abort();
        ended
    }

    fn request(&mut self, request: UiRequest, channel: Channel) -> ClientFrame {
        let UiRequest {
            id,
            generation,
            action,
            cancellation,
        } = request;
        // Warm-up reads share id 0 and expect nothing back.
        if id != 0 {
            let settled = CancellationToken::new();
            if let Some(token) = cancellation {
                let (cancels, settled) = (self.cancels.0.clone(), settled.clone());
                tokio::spawn(async move {
                    tokio::select! {
                        () = token.cancelled() => { let _ = cancels.send(id); }
                        () = settled.cancelled() => {}
                    }
                });
            }
            let owed = OwedRequest {
                generation,
                action: action.clone(),
                settled,
            };
            if let Some(previous) = self.owed.lock().insert(id, owed) {
                previous.settled.cancel();
            }
        }
        ClientFrame::Request {
            id,
            generation,
            action,
            channel,
        }
    }

    /// The connection is gone: the board says why, and each request still
    /// owed an answer gets one. A request that could have written is
    /// uncertain, since the service may have run it; a menu read failed.
    async fn lose(&mut self, reason: &str) {
        self.snapshots.fail(format!("{NOT_CONNECTED}: {reason}"));
        let owed: Vec<_> = self.owed.lock().drain().collect();
        for (id, owed) in owed {
            owed.settled.cancel();
            let reply = if owed.action.is_preparation() {
                UiReply::failure(format!("{NOT_CONNECTED}: {reason}"))
            } else {
                UiReply::uncertain(format!(
                    "{NOT_CONNECTED} ({reason}); whether it finished is unknown"
                ))
            };
            let reply = UiReply {
                operation_id: Some(id),
                ui_generation: Some(owed.generation),
                ..reply
            };
            if self.controller.replies.send(reply).await.is_err() {
                return;
            }
        }
    }

    /// Answer the board while there is no service: every request fails.
    async fn serve_disconnected(&mut self, stop: &CancellationToken) {
        loop {
            let request = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                request = self.controller.requests.recv() => match request {
                    Some(request) => request,
                    None => return,
                },
                Some(request) = self.controller.background.recv() => request,
                Some(_) = self.controller.events.recv() => continue,
                Some(()) = self.publisher.requested() => {
                    self.publisher.take_demand();
                    continue;
                }
            };
            let reply = UiReply {
                operation_id: Some(request.id),
                ui_generation: Some(request.generation),
                ..UiReply::failure(NOT_CONNECTED)
            };
            if self.controller.replies.send(reply).await.is_err() {
                return;
            }
        }
    }
}

/// Decode what the service sends until the connection ends; the reason it
/// ended.
async fn read_loop(
    mut reader: BufReader<OwnedReadHalf>,
    snapshots: RelaySnapshots<Board>,
    replies: mpsc::Sender<UiReply>,
    owed: Owed,
) -> String {
    loop {
        let frame = match read::<ServerFrame, _>(&mut reader).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return "the service closed the connection".into(),
            Err(error) => return format!("reading from the service failed: {error:#}"),
        };
        match frame {
            ServerFrame::Board(frame) => snapshots.publish(frame.data, frame.state, frame.domains),
            ServerFrame::Reply(reply) => {
                let reply = UiReply::from(reply);
                owed.settle(&reply);
                // As in process: a progress line the board has no room for
                // is dropped, everything else waits for room.
                if reply.progress.is_some() {
                    let _ = replies.try_send(reply);
                } else if replies.send(reply).await.is_err() {
                    return "the board stopped reading".into();
                }
            }
            ServerFrame::Goodbye { reason } => return reason.describe().into(),
            ServerFrame::Refuse { reason } => return reason,
            ServerFrame::Hello(_) => return "the service said hello twice".into(),
        }
    }
}
