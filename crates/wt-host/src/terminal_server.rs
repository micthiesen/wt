//! The wt service's terminal socket. Each connection is a terminal attached
//! to the hub (`AttachOptions::client`); this module carries its endpoint
//! and the board source across the terminal protocol
//! (`wt_app_core::terminal_protocol`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use wt_app_core::terminal_protocol::{
    BoardFrame, ClientFrame, ClientHello, Control, ControlFrame, ControlReply, ControlStatus,
    GoodbyeReason, MAX_FRAME_BYTES, ServerFrame, ServiceHello, ServiceManager, TERMINAL_PROTOCOL,
    encode, is_control_hello, is_final, read,
};
use wt_runtime::{SourceHandle, TaskScope};
use wt_tui::{Board, UiAction, UiEvent, UiReply, UiRequest, ViewState};

use crate::terminal_hub::{AttachOptions, TerminalHub};

/// How long a connection has to say hello before it is dropped.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long connections have to take their goodbye at shutdown.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(2);
/// A relayed write keeps stamp-only board changes flowing this long, as the
/// in-process model's own reply handling does (`model/pending.rs`).
const SETTLEMENT_WINDOW: Duration = Duration::from_secs(30);
/// What a user request that finds its queue full is told, as the in-process
/// terminal says it.
const BUSY: &str = "actions are busy; try again when one finishes";

/// Encoded board frames, newest only. Each snapshot is encoded once and the
/// bytes are shared by every connection; a connection that writes slowly
/// skips the snapshots published meanwhile instead of queueing them.
#[derive(Clone)]
pub struct BoardFrames(watch::Receiver<Option<Arc<Vec<u8>>>>);

/// Encode every snapshot `board` publishes. Nothing is compared or
/// deduplicated here: the board's own stages decide what is a change, stamp
/// changes that pending writes wait for included.
pub fn board_frames(scope: &TaskScope, board: SourceHandle<Board>) -> BoardFrames {
    #[expect(
        clippy::disallowed_methods,
        reason = "the encoded bytes of the board source's own snapshots, for socket writers; nothing in this process reads them as board data"
    )]
    let (frames, latest) = watch::channel(None);
    let cancel = scope.token();
    scope.spawn(async move {
        let mut updates = board.subscribe();
        updates.mark_changed();
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                changed = updates.changed() => if changed.is_err() { break },
            }
            let bytes = board_bytes(&updates.borrow_and_update(), MAX_FRAME_BYTES);
            if let Some(bytes) = bytes {
                frames.send_replace(Some(Arc::new(bytes)));
            }
        }
    });
    BoardFrames(latest)
}

/// The frame boards get for `snapshot`: the board, or, when it does not
/// fit in `limit`, a failure that says so. Boards would otherwise keep
/// showing the last board as current while nothing reaches them.
fn board_bytes(snapshot: &wt_runtime::SourceSnapshot<Board>, limit: usize) -> Option<Vec<u8>> {
    let frame = ServerFrame::Board(BoardFrame::of(snapshot));
    match wt_app_core::terminal_protocol::encode_within(&frame, limit) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            tracing::error!(%error, "board frame not sent to terminals");
            encode(&ServerFrame::BoardFailed {
                reason: format!("the wt service cannot send its board: {error:#}"),
            })
            .ok()
        }
    }
}

/// What a service says about itself in every hello.
#[derive(Clone, Debug)]
pub struct ServiceIdentity {
    /// The service's configuration fingerprint.
    pub config: String,
    /// When it started, in wall-clock milliseconds.
    pub started_at_ms: u64,
    pub keep_running: bool,
    pub manager: ServiceManager,
    /// The install root the service was started from, if any.
    pub install_root: Option<String>,
    /// [`ControlStatus::environment`].
    pub environment: Option<String>,
}

/// Serves terminals: one hub, one board, any number of connections.
#[derive(Clone)]
pub struct TerminalServer {
    inner: Arc<Inner>,
}

struct Inner {
    hub: TerminalHub,
    board: SourceHandle<Board>,
    frames: BoardFrames,
    hello: ServiceHello,
    install_root: Option<String>,
    environment: Option<String>,
    /// Set once the service drains: requests and new boards are refused
    /// with its reason, and goodbyes carry it.
    stopping: watch::Sender<Option<GoodbyeReason>>,
    /// The first stop a control connection asked for.
    requested: watch::Sender<Option<GoodbyeReason>>,
    /// What boards are told: the stop itself, except that a service being
    /// replaced (`Control::Replace`) exits while boards hear a restart.
    heard: watch::Sender<Option<GoodbyeReason>>,
    /// Boards attached now.
    boards: watch::Sender<usize>,
}

impl TerminalServer {
    pub fn new(
        hub: TerminalHub,
        board: SourceHandle<Board>,
        frames: BoardFrames,
        identity: ServiceIdentity,
    ) -> Self {
        #[expect(
            clippy::disallowed_methods,
            reason = "lifecycle signals of the service process, not board data"
        )]
        let (stopping, requested, heard, boards) = (
            watch::channel(None).0,
            watch::channel(None).0,
            watch::channel(None).0,
            watch::channel(0).0,
        );
        Self {
            inner: Arc::new(Inner {
                hub,
                board,
                frames,
                hello: ServiceHello {
                    protocol: TERMINAL_PROTOCOL,
                    build: wt_app_core::build_info::build_id().to_owned(),
                    pid: std::process::id(),
                    config: identity.config,
                    clock_epoch: wt_runtime::Stamp::process_epoch(),
                    keep_running: identity.keep_running,
                    manager: identity.manager,
                    started_at_ms: identity.started_at_ms,
                },
                install_root: identity.install_root,
                environment: identity.environment,
                stopping,
                requested,
                heard,
                boards,
            }),
        }
    }

    /// Boards attached now, as it changes.
    pub fn boards(&self) -> watch::Receiver<usize> {
        self.inner.boards.subscribe()
    }

    /// Requests the controller holds, queued or running.
    pub fn in_flight(&self) -> usize {
        self.inner.hub.in_flight()
    }

    /// Resolves with the stop a control connection asked for.
    pub async fn stop_requested(&self) -> GoodbyeReason {
        let mut requested = self.inner.requested.subscribe();
        loop {
            if let Some(reason) = *requested.borrow_and_update() {
                return reason;
            }
            if requested.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    /// Begin draining: from now on requests are refused, and boards that
    /// connect are refused, with `reason`. Connections stay open so the
    /// replies of accepted work still reach their boards; `serve`'s token
    /// says goodbye once that work has drained. The first reason stays,
    /// except that a stop overrides a restart still draining: someone who
    /// stops the service (or signals it) while it restarts means it to stay
    /// stopped.
    pub fn begin_stop(&self, reason: GoodbyeReason) {
        self.inner
            .heard
            .send_if_modified(|heard| upgrade(heard, reason));
        self.begin_drain(reason);
    }

    /// Begin draining for the stop a control connection asked for
    /// ([`Self::stop_requested`]); boards hear what that request said.
    pub fn begin_drain(&self, reason: GoodbyeReason) {
        self.inner
            .stopping
            .send_if_modified(|stopping| upgrade(stopping, reason));
    }

    /// What boards are told while the service drains and in its goodbye.
    fn heard(&self) -> Option<GoodbyeReason> {
        heard(*self.inner.stopping.borrow(), *self.inner.heard.borrow())
    }

    /// What the service will do once it has drained, if it is stopping.
    pub fn stopping(&self) -> Option<GoodbyeReason> {
        *self.inner.stopping.borrow()
    }

    /// A control connection asks the process to end with `reason` and
    /// boards to hear `told`.
    fn request_stop(&self, reason: GoodbyeReason, told: GoodbyeReason) {
        self.inner
            .heard
            .send_if_modified(|heard| upgrade(heard, told));
        self.inner
            .requested
            .send_if_modified(|requested| upgrade(requested, reason));
        if self.stopping().is_some() {
            self.begin_drain(reason);
        }
    }

    /// The stop that will actually happen, as a control client is told.
    fn outcome(&self) -> GoodbyeReason {
        let requested = *self.inner.requested.borrow();
        match (self.stopping(), requested) {
            (Some(GoodbyeReason::Shutdown), _) | (_, Some(GoodbyeReason::Shutdown)) => {
                GoodbyeReason::Shutdown
            }
            _ => GoodbyeReason::Restart,
        }
    }

    pub fn status(&self) -> ControlStatus {
        ControlStatus {
            boards: *self.inner.boards.borrow(),
            in_flight: self.in_flight(),
            // Asked to stop is enough: whoever sees none takes this for the
            // next service.
            stopping: self.stopping().or(*self.inner.requested.borrow()),
            install_root: self.inner.install_root.clone(),
            environment: self.inner.environment.clone(),
            ..ControlStatus::of(&self.inner.hello, wt_app_core::build_info::version())
        }
    }

    /// Accept terminals until `goodbye` fires, then say goodbye to each and
    /// return once they have closed (bounded). Their endpoints are dropped,
    /// so the hub detaches them; the controller's drain is the caller's,
    /// before `goodbye` when replies of accepted work should still arrive.
    pub async fn serve(self, listener: UnixListener, goodbye: CancellationToken) -> Result<()> {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                () = goodbye.cancelled() => break,
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let server = self.clone();
                        let goodbye = goodbye.clone();
                        connections.spawn(async move { server.connection(stream, goodbye).await });
                    }
                    // One failed accept (EMFILE, an aborted connection)
                    // belongs to that attempt; pause so it cannot spin.
                    Err(error) => {
                        tracing::warn!(%error, "terminal socket accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
            }
        }
        drop(listener);
        // A goodbye nobody asked for (the caller's own) refuses late
        // connections as a stop; one already stopping keeps its reason, which
        // the caller reads once the connections have closed.
        if self.stopping().is_none() {
            self.begin_stop(GoodbyeReason::Shutdown);
        }
        let closed = tokio::time::timeout(GOODBYE_TIMEOUT, async {
            while connections.join_next().await.is_some() {}
        })
        .await;
        if closed.is_err() {
            tracing::warn!("a terminal connection did not close after goodbye");
            connections.abort_all();
        }
        Ok(())
    }

    /// Serve one connection until either side ends it.
    pub async fn connection(&self, stream: tokio::net::UnixStream, goodbye: CancellationToken) {
        // The socket is private to this user; a peer of another user got
        // here through a path it should not have had.
        if !same_user(&stream) {
            tracing::warn!("terminal connection from another user refused");
            return;
        }
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        // Read loosely first: a control hello may come from any build and
        // carry fields this one does not know.
        let first =
            match tokio::time::timeout(HELLO_TIMEOUT, read::<serde_json::Value, _>(&mut reader))
                .await
            {
                Ok(Ok(Some(first))) => first,
                _ => return,
            };
        if is_control_hello(&first) {
            self.control_connection(&mut reader, &mut writer).await;
            return;
        }
        let hello = match serde_json::from_value::<ClientFrame>(first) {
            Ok(ClientFrame::Hello(hello)) => hello,
            _ => {
                let _ = refuse(&mut writer, "the first frame must be a hello".into(), None).await;
                return;
            }
        };
        if let Some(reason) = self.heard() {
            let _ = refuse(&mut writer, reason.refusal().into(), None).await;
            return;
        }
        if let Some(reason) = self.refusal(&hello) {
            tracing::info!(pid = hello.pid, %reason, "terminal refused");
            let _ = refuse(&mut writer, reason, Some(self.inner.hello.clone())).await;
            return;
        }
        let Some(attached) = self.inner.hub.attach(AttachOptions::client()) else {
            let _ = refuse(&mut writer, "the wt service is shutting down".into(), None).await;
            return;
        };
        if write(&mut writer, &ServerFrame::Hello(self.inner.hello.clone()))
            .await
            .is_err()
        {
            return;
        }
        let _seat = BoardSeat::take(&self.inner.boards);
        let _board = wt_app_core::instance::AttachedBoard::attach(hello.pid);
        tracing::info!(
            terminal = attached.id.get(),
            pid = hello.pid,
            "terminal connected"
        );
        let wt_tui::UiActions {
            requests,
            background,
            views,
            replies,
            events,
            ..
        } = attached.actions;
        let mut endpoint = Endpoint {
            requests,
            background,
            views,
            events,
            view: ViewState::default(),
            tokens: Arc::default(),
            stop: self.stop_view(),
        };
        let done = CancellationToken::new();
        let (local, local_replies) = mpsc::unbounded_channel();
        let writing = tokio::spawn(write_loop(
            writer,
            replies,
            local_replies,
            self.inner.frames.clone(),
            goodbye,
            done.clone(),
            endpoint.tokens.clone(),
            self.stop_view(),
        ));
        loop {
            // A frame the board sent before it left is read even when
            // writing to it already failed: only the board's end of the
            // stream, or the service ending the connection, stops reading.
            let frame = tokio::select! {
                biased;
                frame = read::<ClientFrame, _>(&mut reader) => frame,
                () = done.cancelled() => break,
            };
            let frame = match frame {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => {
                    tracing::info!(terminal = attached.id.get(), %error, "unreadable terminal frame");
                    break;
                }
            };
            // Every frame read is handed to the endpoint before the next is
            // read, so what a terminal sent just before it left (a creation
            // it bound) reaches the hub before the endpoint is dropped.
            if endpoint.route(frame, &self.inner.board, &local).is_break() {
                break;
            }
        }
        done.cancel();
        drop(endpoint);
        let _ = writing.await;
        tracing::info!(terminal = attached.id.get(), "terminal disconnected");
    }

    /// A control connection: one request after its hello, one answer, then
    /// it closes. The request is read loosely, so a newer build's request
    /// this one does not know is refused by name rather than dropped.
    async fn control_connection(
        &self,
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
        writer: &mut OwnedWriteHalf,
    ) {
        let request =
            match tokio::time::timeout(HELLO_TIMEOUT, read::<serde_json::Value, _>(reader)).await {
                Ok(Ok(Some(request))) => request,
                _ => return,
            };
        let answer = match serde_json::from_value::<ControlFrame>(request) {
            Ok(ControlFrame::Request(control)) => self.control(control),
            _ => ControlReply::Refuse {
                reason: format!(
                    "the wt service (wt {}, build {}) does not know this control request",
                    wt_app_core::build_info::version(),
                    wt_app_core::build_info::build_id()
                ),
            },
        };
        if let Ok(bytes) = encode(&answer) {
            let _ = writer.write_all(&bytes).await;
        }
        let _ = writer.shutdown().await;
    }

    fn control(&self, control: Control) -> ControlReply {
        match control {
            Control::Status => ControlReply::Status(self.status()),
            Control::Restart { reason } => {
                tracing::info!(%reason, "wt service restart requested");
                self.request_stop(GoodbyeReason::Restart, GoodbyeReason::Restart);
                ControlReply::Goodbye {
                    reason: self.outcome(),
                }
            }
            Control::Shutdown => {
                tracing::info!("wt service stop requested");
                self.request_stop(GoodbyeReason::Shutdown, GoodbyeReason::Shutdown);
                ControlReply::Goodbye {
                    reason: self.outcome(),
                }
            }
            Control::Replace { reason } => {
                tracing::info!(%reason, "wt service replacement requested");
                self.request_stop(GoodbyeReason::Shutdown, GoodbyeReason::Restart);
                ControlReply::Goodbye {
                    reason: self.outcome(),
                }
            }
        }
    }

    fn stop_view(&self) -> StopView {
        StopView {
            stopping: self.inner.stopping.subscribe(),
            heard: self.inner.heard.subscribe(),
        }
    }

    fn refusal(&self, hello: &ClientHello) -> Option<String> {
        let mine = &self.inner.hello;
        if hello.protocol != mine.protocol || hello.build != mine.build {
            return Some(format!(
                "this board is build {} (terminal protocol {}); the wt service runs build {} (protocol {}): restart one of them so both run the same build",
                hello.build, hello.protocol, mine.build, mine.protocol
            ));
        }
        None
    }
}

/// What boards hear of a service stopping for `stopping`, told `heard`:
/// a stop is a stop unless every request to stop said a restart follows.
fn heard(stopping: Option<GoodbyeReason>, heard: Option<GoodbyeReason>) -> Option<GoodbyeReason> {
    match (stopping, heard) {
        (Some(GoodbyeReason::Shutdown), Some(GoodbyeReason::Restart)) => {
            Some(GoodbyeReason::Restart)
        }
        (stopping, _) => stopping,
    }
}

/// Set `slot` to `reason` when it is empty, or when it holds a restart
/// and `reason` is a stop; whether it changed.
fn upgrade(slot: &mut Option<GoodbyeReason>, reason: GoodbyeReason) -> bool {
    match (*slot, reason) {
        (None, _) | (Some(GoodbyeReason::Restart), GoodbyeReason::Shutdown) => {
            *slot = Some(reason);
            true
        }
        _ => false,
    }
}

/// Whether the peer runs as this process's user.
pub fn same_user(stream: &tokio::net::UnixStream) -> bool {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    stream.peer_cred().is_ok_and(|peer| peer.uid() == uid)
}

/// A connection's view of the service stopping.
struct StopView {
    stopping: watch::Receiver<Option<GoodbyeReason>>,
    heard: watch::Receiver<Option<GoodbyeReason>>,
}

impl StopView {
    fn draining(&self) -> bool {
        self.stopping.borrow().is_some()
    }

    /// What this connection's board is told.
    fn told(&self) -> Option<GoodbyeReason> {
        heard(*self.stopping.borrow(), *self.heard.borrow())
    }
}

/// Counts one attached board for as long as it lives.
struct BoardSeat<'a>(&'a watch::Sender<usize>);

impl<'a> BoardSeat<'a> {
    fn take(boards: &'a watch::Sender<usize>) -> Self {
        boards.send_modify(|count| *count += 1);
        Self(boards)
    }
}

impl Drop for BoardSeat<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
    }
}

async fn write(writer: &mut OwnedWriteHalf, frame: &ServerFrame) -> std::io::Result<()> {
    let bytes = encode(frame).map_err(std::io::Error::other)?;
    writer.write_all(&bytes).await
}

async fn refuse(
    writer: &mut OwnedWriteHalf,
    reason: String,
    service: Option<ServiceHello>,
) -> std::io::Result<()> {
    write(writer, &ServerFrame::Refuse { reason, service }).await?;
    writer.shutdown().await
}

/// One connection's side of its hub endpoint.
struct Endpoint {
    requests: mpsc::Sender<UiRequest>,
    background: mpsc::Sender<UiRequest>,
    views: watch::Sender<ViewState>,
    events: mpsc::UnboundedSender<UiEvent>,
    /// The terminal's views as last sent, with any view request folded in.
    view: ViewState,
    /// The cancellation token of each cancellable request not yet answered.
    tokens: Tokens,
    stop: StopView,
}

type Tokens = Arc<Mutex<HashMap<u64, CancellationToken>>>;

fn lock(tokens: &Tokens) -> std::sync::MutexGuard<'_, HashMap<u64, CancellationToken>> {
    tokens
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Endpoint {
    /// Hand one frame to the hub. Replies the service owes without asking
    /// the controller (a refusal) go to `local`.
    fn route(
        &mut self,
        frame: ClientFrame,
        board: &SourceHandle<Board>,
        local: &mpsc::UnboundedSender<UiReply>,
    ) -> std::ops::ControlFlow<()> {
        use std::ops::ControlFlow::{Break, Continue};
        use wt_app_core::terminal_protocol::Channel;
        match frame {
            // It belongs first on a connection, and only there.
            ClientFrame::Hello(_) => return Break(()),
            ClientFrame::Request {
                id,
                generation,
                action,
                channel,
            } => {
                // A view change is state, merged across terminals by the
                // hub; as a request it would skip that merge. The terminal
                // publishes views itself, so this is folded, never run.
                if matches!(
                    action,
                    UiAction::SetHistoryActive { .. } | UiAction::SetPerf { .. }
                ) {
                    self.view.apply(&action);
                    self.views.send_replace(self.view.clone());
                    if channel == Channel::User {
                        let _ = local.send(answer(id, generation, UiReply::no_change("")));
                    }
                    return Continue(());
                }
                // A draining service accepts nothing new. Each request
                // with an id is answered, so the board settles it.
                if let Some(reason) = self.stop.told() {
                    if id != 0 {
                        let reply = match channel {
                            Channel::User => UiReply::failure(reason.refusal()),
                            Channel::Background => UiReply::no_change(""),
                        };
                        let _ = local.send(answer(id, generation, reply));
                    }
                    return Continue(());
                }
                let cancellation = action.is_cancellable().then(CancellationToken::new);
                if let Some(token) = &cancellation {
                    lock(&self.tokens).insert(id, token.clone());
                }
                let request = UiRequest {
                    id,
                    generation,
                    action,
                    cancellation,
                };
                let queue = match channel {
                    Channel::User => &self.requests,
                    Channel::Background => &self.background,
                };
                match queue.try_send(request) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(request)) => {
                        if request.cancellation.is_some() {
                            lock(&self.tokens).remove(&id);
                        }
                        // A background read is asked for again later. One
                        // with an id (a log refresh) still gets an answer:
                        // the board holds it in flight until it hears one.
                        match channel {
                            Channel::User => {
                                let _ = local.send(answer(id, generation, UiReply::failure(BUSY)));
                            }
                            Channel::Background if id != 0 => {
                                let _ = local.send(answer(id, generation, UiReply::no_change("")));
                            }
                            Channel::Background => {}
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return Break(()),
                }
            }
            ClientFrame::Cancel { id } => {
                if let Some(token) = lock(&self.tokens).remove(&id) {
                    token.cancel();
                }
            }
            ClientFrame::Event(event) => {
                if self.events.send(event).is_err() {
                    return Break(());
                }
            }
            ClientFrame::Views(view) => {
                self.view = view;
                self.views.send_replace(self.view.clone());
            }
            ClientFrame::Demand(demand) => board.forward(&demand),
        }
        Continue(())
    }
}

fn answer(id: u64, generation: u64, reply: UiReply) -> UiReply {
    UiReply {
        operation_id: Some(id),
        ui_generation: Some(generation),
        ..reply
    }
}

/// Everything a connection writes. Replies go first; a board frame is the
/// newest encoded one when the socket has room for it. A write that fails
/// ends only the writing: the reader still takes what the board sent until
/// its end of the stream.
#[allow(
    clippy::too_many_arguments,
    reason = "one connection's channels, each read in one select"
)]
async fn write_loop(
    mut writer: OwnedWriteHalf,
    mut replies: mpsc::Receiver<UiReply>,
    mut local: mpsc::UnboundedReceiver<UiReply>,
    frames: BoardFrames,
    goodbye: CancellationToken,
    done: CancellationToken,
    tokens: Tokens,
    stop: StopView,
) {
    let mut boards = frames.0;
    boards.mark_changed();
    let (mut replies_open, mut boards_open) = (true, true);
    loop {
        let written = tokio::select! {
            biased;
            () = goodbye.cancelled() => {
                // What the drain answered but this loop has not written yet
                // goes first: a goodbye ahead of it would leave the board
                // calling finished work uncertain.
                let mut flushed = Ok(());
                while flushed.is_ok() {
                    let reply = match local.try_recv() {
                        Ok(reply) => reply,
                        Err(_) => match replies.try_recv() {
                            Ok(reply) => reply,
                            Err(_) => break,
                        },
                    };
                    flushed = relay(&mut writer, reply, &tokens).await;
                }
                if flushed.is_ok() {
                    let reason = stop.told().unwrap_or(GoodbyeReason::Shutdown);
                    let _ = write(&mut writer, &ServerFrame::Goodbye { reason }).await;
                }
                done.cancel();
                break;
            }
            () = done.cancelled() => break,
            reply = replies.recv(), if replies_open => match reply {
                Some(reply) => relay(&mut writer, reply, &tokens).await,
                // A draining controller has answered everything it will:
                // the goodbye follows.
                None if stop.draining() => {
                    replies_open = false;
                    Ok(())
                }
                // The hub detached this terminal (it stopped reading).
                None => {
                    done.cancel();
                    break;
                }
            },
            Some(reply) = local.recv() => relay(&mut writer, reply, &tokens).await,
            changed = boards.changed(), if boards_open => {
                if changed.is_err() {
                    // The board source stopped with the engine's scope.
                    boards_open = false;
                    continue;
                }
                let bytes = boards.borrow_and_update().clone();
                match bytes {
                    Some(bytes) => writer.write_all(&bytes).await,
                    None => Ok(()),
                }
            }
        };
        if written.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn relay(
    writer: &mut OwnedWriteHalf,
    reply: UiReply,
    tokens: &Tokens,
) -> std::io::Result<()> {
    if is_final(&reply)
        && let Some(id) = reply.operation_id
    {
        lock(tokens).remove(&id);
    }
    // The pending change behind this reply settles on a read that starts
    // after it; that read may change only stamps, which this process must
    // then still publish.
    if matches!(
        reply.outcome,
        Some(wt_tui::ReplyOutcome::Accepted(_) | wt_tui::ReplyOutcome::Uncertain)
    ) {
        wt_runtime::hold_for_settlement(SETTLEMENT_WINDOW);
    }
    write(writer, &ServerFrame::Reply(reply.into())).await
}

#[cfg(test)]
#[path = "terminal_server_tests.rs"]
mod tests;
