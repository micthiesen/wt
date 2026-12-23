//! A board's connection to the wt service. It presents what it hears as the
//! same `SourceHandle<Board>` and `UiActions` an in-process board gets, so
//! the terminal loop cannot tell the difference: a relay source that
//! publishes every board frame, and actions pumped over the socket. Nothing
//! on the terminal's input path may wait on the socket.
//!
//! The connection (`Link`) is separate from what the board is owed
//! (`Session`): a reconnect hands the same session a new link, keeping the
//! handles the board holds. How it reconnects is
//! `wt_app_core::service_lifecycle::Reconnect`.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wt_app_core::service_lifecycle::{Attempt, Loss, Next, Reconnect, Skew, SkewInput, Target};
use wt_app_core::terminal_protocol::{
    Channel, ClientFrame, ClientHello, Control, ControlFrame, ControlHello, ControlReply,
    ControlStatus, GoodbyeReason, ServerFrame, ServiceHello, TERMINAL_PROTOCOL, encode, is_final,
    read,
};
use wt_runtime::{RelayPublisher, RelaySnapshots, SourceHandle, TaskScope};
use wt_tui::{
    ActionController, Board, ControllerClock, HandoffStep, UiAction, UiActions, UiReply, UiRequest,
};

/// How long the service has to answer a hello.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a quitting board may take to send what it had queued.
const FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

/// What a board tells the person when it cannot reach the service.
pub const NOT_CONNECTED: &str = "the wt service is not connected";

/// One reconnect attempt, run while the session keeps answering the board.
type Attempting = Pin<Box<dyn Future<Output = (Attempt, Option<Link>)> + Send>>;

const RELAY_REASON: &str = "a relay of the wt service's board; the service's own sources restore and persist what may be cached";

#[derive(Debug)]
pub enum ConnectError {
    /// Nothing listens on the socket.
    Absent(io::Error),
    /// The service answered and will not serve this board; it describes
    /// itself when the refusal is about its build or configuration.
    Refused(String, Option<ServiceHello>),
    Failed(anyhow::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent(error) => write!(formatter, "no wt service is running ({error})"),
            Self::Refused(reason, _) => {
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
    /// Fired the first time the connection is lost, after the board has
    /// been told.
    pub lost: CancellationToken,
    /// Fired when the board reconnected to a service on the build `wt`
    /// starts now and is not that build itself (`wt update` ran): the
    /// board should become that build.
    pub relaunch: CancellationToken,
}

impl std::fmt::Debug for Connected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Connected")
            .field("hello", &self.hello)
            .finish_non_exhaustive()
    }
}

/// What a board needs to get the service back after losing it.
pub struct Lifecycle {
    pub socket: PathBuf,
    /// This board's build, configuration fingerprint and target build.
    /// The target is read at each attempt: an update while the board runs
    /// changes it.
    pub build: String,
    pub config: String,
    pub target: Arc<dyn Fn() -> Target + Send + Sync>,
    pub starter: Arc<dyn ServiceStarter>,
    /// Told of each service the board reconnects to. It must return at
    /// once: it runs on the connection's task.
    pub connected: Option<OnConnected>,
}

/// [`Lifecycle::connected`].
pub type OnConnected = Arc<dyn Fn(&ServiceHello) + Send + Sync>;

/// Starts the service for a board that lost it, unless a process already
/// holds the service's lock. Returns once the process is spawned; the
/// board's next attempts find out whether it serves.
pub trait ServiceStarter: Send + Sync + 'static {
    fn start(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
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
    Ok(attach(scope, link, None))
}

/// Carry a board over `link`. With a lifecycle the board reconnects after
/// a loss, under the same handles; without one it stays disconnected.
pub fn attach(scope: &TaskScope, link: Link, lifecycle: Option<Lifecycle>) -> Connected {
    let service = link.service.clone();
    let (board, publisher) = wt_runtime::relay_channel(scope, "service-board", RELAY_REASON);
    let (actions, controller) = wt_tui::action_channel();
    // Accept stamps and board stamps arrive on the service's clock.
    actions.clock.set(service.clock_epoch);
    let lost = CancellationToken::new();
    let relaunch = CancellationToken::new();
    let session = Session {
        snapshots: publisher.snapshots(),
        publisher,
        controller,
        owed: Owed::default(),
        cancels: mpsc::unbounded_channel(),
        clock: actions.clock.clone(),
        relaunch: relaunch.clone(),
    };
    let stop = scope.token();
    let signal = lost.clone();
    scope.spawn(async move {
        let mut session = session;
        let mut link = link;
        loop {
            let Some(ended) = session.run(link, &stop).await else {
                return;
            };
            let loss = match &ended {
                Ended::Goodbye(GoodbyeReason::Restart) => Loss::Restarting,
                Ended::Goodbye(GoodbyeReason::Shutdown) => Loss::Stopped,
                Ended::Lost(_) => Loss::Crashed,
            };
            let reason = ended.describe();
            tracing::warn!(%reason, "the wt service connection was lost");
            let Some(lifecycle) = &lifecycle else {
                let notice = format!("{NOT_CONNECTED}: {reason}");
                session.lose(&notice).await;
                signal.cancel();
                session.serve_disconnected(&stop, &notice).await;
                return;
            };
            let policy = Reconnect::new(loss, Duration::ZERO);
            session.lose(policy.notice()).await;
            signal.cancel();
            match session.reconnect(lifecycle, policy, &stop).await {
                Some(next) => {
                    tracing::info!(
                        service_pid = next.service.pid,
                        "reconnected to the wt service"
                    );
                    session.clock.set(next.service.clock_epoch);
                    if let Some(connected) = &lifecycle.connected {
                        connected(&next.service);
                    }
                    link = next;
                }
                None => return,
            }
        }
    });
    Connected {
        hello: service,
        board,
        actions,
        lost,
        relaunch,
    }
}

/// Ask the service at `socket` one control request and read its answer.
/// Works with a service of any build (`terminal_protocol::CONTROL_PROTOCOL`).
pub async fn control(socket: &Path, control: Control) -> Result<ControlReply, ConnectError> {
    let stream = open_stream(socket).await?;
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut bytes =
        encode(&ControlFrame::Hello(ControlHello::new())).map_err(ConnectError::Failed)?;
    bytes.extend(encode(&ControlFrame::Request(control)).map_err(ConnectError::Failed)?);
    writer
        .write_all(&bytes)
        .await
        .map_err(|error| ConnectError::Failed(error.into()))?;
    let answer = tokio::time::timeout(HELLO_TIMEOUT, read::<ControlReply, _>(&mut reader))
        .await
        .map_err(|_| {
            ConnectError::Failed(anyhow::anyhow!(
                "the service did not answer within {HELLO_TIMEOUT:?}"
            ))
        })?
        .map_err(ConnectError::Failed)?;
    answer.ok_or_else(|| {
        ConnectError::Failed(anyhow::anyhow!(
            "the service closed the connection without an answer"
        ))
    })
}

/// Connect to `socket`, trusting it only when this user owns it: its
/// directory is this user's own and private, and the peer runs as this
/// user. A socket under a shared directory (the short fallback under
/// /tmp) could otherwise be another user's, answering hellos and handing
/// this board commands to run.
async fn open_stream(socket: &Path) -> Result<UnixStream, ConnectError> {
    let parent = socket.parent().unwrap_or(Path::new("/"));
    match private_directory(parent) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ConnectError::Absent(error));
        }
        Err(error) => return Err(ConnectError::Failed(error.into())),
    }
    let stream = UnixStream::connect(socket)
        .await
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                ConnectError::Absent(error)
            }
            _ => ConnectError::Failed(error.into()),
        })?;
    if !crate::terminal_server::same_user(&stream) {
        return Err(ConnectError::Failed(anyhow::anyhow!(
            "{} is served by another user; refusing it",
            socket.display()
        )));
    }
    Ok(stream)
}

/// `dir` is a directory (not a link to one) this user owns, that no other
/// user can enter or write.
pub fn private_directory(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = std::fs::symlink_metadata(dir)?;
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a private directory of this user", dir.display()),
        ));
    }
    Ok(())
}

/// One socket to the service, past its hello.
pub struct Link {
    service: ServiceHello,
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Link {
    pub async fn open(socket: &Path, hello: ClientHello) -> Result<Self, ConnectError> {
        let stream = open_stream(socket).await?;
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let hello_build = hello.build.clone();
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
            })?;
        let answer = match answer {
            Ok(answer) => answer,
            // A newer build's hello or refusal this build cannot read (a
            // field or value it does not know). Its control status is the
            // one surface every build reads: the board still learns which
            // build serves, and so whether to relaunch or restart it.
            Err(error) => {
                return Err(match control(socket, Control::Status).await {
                    Ok(ControlReply::Status(status)) if status.build != hello_build => {
                        ConnectError::Refused(
                            format!(
                                "this board cannot read the hello of the wt service (wt {}, build {})",
                                status.version, status.build
                            ),
                            Some(hello_of(&status)),
                        )
                    }
                    _ => ConnectError::Failed(error),
                });
            }
        };
        match answer {
            Some(ServerFrame::Hello(service)) => Ok(Self {
                service,
                reader,
                writer,
            }),
            Some(ServerFrame::Refuse { reason, service }) => {
                Err(ConnectError::Refused(reason, service))
            }
            Some(ServerFrame::Goodbye { reason }) => {
                Err(ConnectError::Refused(reason.describe().to_owned(), None))
            }
            Some(_) => Err(ConnectError::Failed(anyhow::anyhow!(
                "the service spoke before its hello"
            ))),
            None => Err(ConnectError::Failed(anyhow::anyhow!(
                "the service closed the connection during hello"
            ))),
        }
    }

    pub fn service(&self) -> &ServiceHello {
        &self.service
    }
}

/// What a board needs of a service's hello to decide about it, from the
/// service's control status: its build, configuration and manager. Never
/// used to talk to it.
fn hello_of(status: &ControlStatus) -> ServiceHello {
    ServiceHello {
        protocol: status.protocol,
        build: status.build.clone(),
        pid: status.pid,
        config: status.config.clone(),
        clock_epoch: 0,
        keep_running: status.keep_running,
        manager: status
            .manager
            .unwrap_or(wt_app_core::terminal_protocol::ServiceManager::None),
        started_at_ms: status.started_at_ms,
    }
}

/// The hello a board sends.
pub fn hello(build: &str, config: &str, starting: bool) -> ClientHello {
    ClientHello {
        protocol: TERMINAL_PROTOCOL,
        build: build.to_owned(),
        config: config.to_owned(),
        starting,
        pid: std::process::id(),
    }
}

/// How a link ended.
enum Ended {
    Goodbye(GoodbyeReason),
    Lost(String),
}

impl Ended {
    fn describe(&self) -> String {
        match self {
            Self::Goodbye(reason) => reason.describe().to_owned(),
            Self::Lost(reason) => reason.clone(),
        }
    }
}

/// Requests the board sent that have no final reply yet, by the board's id.
#[derive(Clone, Default)]
struct Owed(Arc<Mutex<HashMap<u64, OwedRequest>>>);

struct OwedRequest {
    generation: u64,
    action: UiAction,
    /// The request handed the terminal a session that has not ended.
    handoff: bool,
    /// Ends the watch on the request's cancellation token.
    settled: CancellationToken,
}

impl Owed {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, OwedRequest>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn observe(&self, reply: &UiReply) {
        let Some(id) = reply.operation_id else {
            return;
        };
        if is_final(reply) {
            if let Some(owed) = self.lock().remove(&id) {
                owed.settled.cancel();
            }
            return;
        }
        if let Some(step) = &reply.handoff
            && let Some(owed) = self.lock().get_mut(&id)
        {
            owed.handoff = matches!(step, HandoffStep::Run(_));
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
    clock: ControllerClock,
    relaunch: CancellationToken,
}

impl Session {
    /// Carry the board over `link` until it is lost (`Some`) or the board
    /// or process is done with it (`None`).
    async fn run(&mut self, link: Link, stop: &CancellationToken) -> Option<Ended> {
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
                    Ok(ended) => ended,
                    Err(error) => Ended::Lost(format!("the connection reader stopped: {error}")),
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
            if let Err(error) = send(&mut writer, &frame).await {
                // A service that said goodbye and closed fails the next
                // write before the reader reports the goodbye; how the
                // reader ended is the truer account of a stop or restart.
                let lost = Ended::Lost(format!("writing to the service failed: {error}"));
                break Some(
                    match tokio::time::timeout(FLUSH_TIMEOUT, &mut reading).await {
                        Ok(Ok(Ended::Goodbye(reason))) => Ended::Goodbye(reason),
                        _ => lost,
                    },
                );
            }
        };
        if ended.is_none() {
            // The board is done: what it queued before it quit (a write
            // pressed just before `q`, how a session it ran ended) still
            // goes out, as the in-process controller drains it.
            let _ = tokio::time::timeout(FLUSH_TIMEOUT, self.flush(&mut writer)).await;
            let _ = writer.shutdown().await;
        }
        reading.abort();
        ended
    }

    async fn flush(&mut self, writer: &mut OwnedWriteHalf) {
        loop {
            let frame = if let Ok(event) = self.controller.events.try_recv() {
                ClientFrame::Event(event)
            } else if let Ok(request) = self.controller.requests.try_recv() {
                self.request(request, Channel::User)
            } else if let Ok(request) = self.controller.background.try_recv() {
                self.request(request, Channel::Background)
            } else {
                return;
            };
            if send(writer, &frame).await.is_err() {
                return;
            }
        }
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
                handoff: false,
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

    /// The connection is gone: the board shows `notice`, and each request
    /// still owed an answer gets one. A request that could have written is
    /// uncertain, since the service may have run it; a menu read failed.
    /// A session the terminal runs is the person's: its handoff ends
    /// quietly and the session goes on until they leave it.
    async fn lose(&mut self, notice: &str) {
        self.snapshots.fail(notice.to_owned());
        let owed: Vec<_> = self.owed.lock().drain().collect();
        for (id, owed) in owed {
            owed.settled.cancel();
            let mut replies = Vec::new();
            let reply = if owed.handoff {
                replies.push(UiReply {
                    operation_id: Some(id),
                    handoff: Some(HandoffStep::End { error: None }),
                    ..UiReply::default()
                });
                UiReply::no_change("")
            } else if owed.action.is_preparation() {
                UiReply::failure(notice.to_owned())
            } else {
                UiReply::uncertain(format!("{notice}; whether it finished is unknown"))
            };
            replies.push(UiReply {
                operation_id: Some(id),
                ui_generation: Some(owed.generation),
                ..reply
            });
            for reply in replies {
                if self.controller.replies.send(reply).await.is_err() {
                    return;
                }
            }
        }
    }

    /// Get the service back under `policy`, answering the board meanwhile.
    /// `None` when the board or process is done, or the board stays
    /// disconnected for good (the reason is on the board).
    async fn reconnect(
        &mut self,
        lifecycle: &Lifecycle,
        mut policy: Reconnect,
        stop: &CancellationToken,
    ) -> Option<Link> {
        let began = Instant::now();
        let mut notice = policy.notice();
        let mut attempt: Option<Attempting> = Some(Box::pin(try_once(lifecycle_probe(lifecycle))));
        let retry = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(retry);
        let mut retrying = false;
        loop {
            let request = tokio::select! {
                biased;
                () = stop.cancelled() => return None,
                found = async { attempt.as_mut().expect("guarded").await }, if attempt.is_some() => {
                    attempt = None;
                    let (found, link) = found;
                    match policy.after(found, began.elapsed()) {
                        Next::Adopt => return link,
                        Next::Retry { after, start } => {
                            if start {
                                tracing::info!(loss = ?policy.loss(), "starting the wt service again");
                                lifecycle.starter.start().await;
                            }
                            retry.as_mut().reset(tokio::time::Instant::now() + after);
                            retrying = true;
                        }
                        Next::Relaunch(text) => {
                            tracing::info!("the wt service runs the build wt starts now; this board should become it");
                            notice = text;
                            self.snapshots.fail(text.to_owned());
                            self.relaunch.cancel();
                            self.serve_disconnected(stop, notice).await;
                            return None;
                        }
                        Next::Stay(text) => {
                            tracing::warn!(reason = text, "staying disconnected from the wt service");
                            notice = text;
                            self.snapshots.fail(text.to_owned());
                            self.serve_disconnected(stop, notice).await;
                            return None;
                        }
                    }
                    continue;
                }
                () = &mut retry, if retrying => {
                    retrying = false;
                    attempt = Some(Box::pin(try_once(lifecycle_probe(lifecycle))));
                    continue;
                }
                request = self.controller.requests.recv() => match request {
                    Some(request) => request,
                    None => return None,
                },
                Some(request) = self.controller.background.recv() => request,
                Some(_) = self.controller.events.recv() => continue,
                Some(()) = self.publisher.requested() => {
                    self.publisher.take_demand();
                    continue;
                }
            };
            if !self.refuse(request, notice).await {
                return None;
            }
        }
    }

    /// Answer the board while there is no service: every request fails.
    async fn serve_disconnected(&mut self, stop: &CancellationToken, notice: &str) {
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
            if !self.refuse(request, notice).await {
                return;
            }
        }
    }

    /// Fail one request at once; false once the board stopped listening.
    async fn refuse(&mut self, request: UiRequest, notice: &str) -> bool {
        if request.id == 0 {
            return true;
        }
        let reply = UiReply {
            operation_id: Some(request.id),
            ui_generation: Some(request.generation),
            ..UiReply::failure(notice.to_owned())
        };
        self.controller.replies.send(reply).await.is_ok()
    }
}

/// What one reconnect attempt needs, owned so the attempt can run while
/// the session answers the board.
struct Probe {
    socket: PathBuf,
    build: String,
    config: String,
    target: Target,
}

fn lifecycle_probe(lifecycle: &Lifecycle) -> Probe {
    Probe {
        socket: lifecycle.socket.clone(),
        build: lifecycle.build.clone(),
        config: lifecycle.config.clone(),
        target: (lifecycle.target)(),
    }
}

async fn try_once(probe: Probe) -> (Attempt, Option<Link>) {
    let skew = |service: &ServiceHello| {
        wt_app_core::service_lifecycle::decide(SkewInput {
            board_build: &probe.build,
            service_build: &service.build,
            target: &probe.target,
            starting: false,
            board_config: &probe.config,
            service_config: &service.config,
            manager: service.manager,
        })
    };
    match Link::open(&probe.socket, hello(&probe.build, &probe.config, false)).await {
        Ok(link) => match skew(&link.service) {
            Skew::Connect => (Attempt::Answered(Skew::Connect), Some(link)),
            other => (Attempt::Answered(other), None),
        },
        Err(ConnectError::Refused(_, Some(service))) => (Attempt::Answered(skew(&service)), None),
        Err(ConnectError::Absent(_)) => (Attempt::Absent, None),
        Err(ConnectError::Refused(_, None) | ConnectError::Failed(_)) => (Attempt::Busy, None),
    }
}

async fn send(writer: &mut OwnedWriteHalf, frame: &ClientFrame) -> io::Result<()> {
    match encode(frame) {
        Ok(bytes) => writer.write_all(&bytes).await,
        Err(error) => {
            tracing::error!(%error, "terminal frame not sent to the service");
            Ok(())
        }
    }
}

/// Decode what the service sends until the connection ends; how it ended.
async fn read_loop(
    mut reader: BufReader<OwnedReadHalf>,
    snapshots: RelaySnapshots<Board>,
    replies: mpsc::Sender<UiReply>,
    owed: Owed,
) -> Ended {
    loop {
        let frame = match read::<ServerFrame, _>(&mut reader).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ended::Lost("the service closed the connection".into()),
            Err(error) => {
                return Ended::Lost(format!("reading from the service failed: {error:#}"));
            }
        };
        match frame {
            ServerFrame::Board(frame) => snapshots.publish(frame.data, frame.state, frame.domains),
            ServerFrame::BoardFailed { reason } => snapshots.fail(reason),
            ServerFrame::Reply(reply) => {
                let reply = UiReply::from(reply);
                owed.observe(&reply);
                // As in process: a progress line the board has no room for
                // is dropped, everything else waits for room.
                if reply.progress.is_some() {
                    let _ = replies.try_send(reply);
                } else if replies.send(reply).await.is_err() {
                    return Ended::Lost("the board stopped reading".into());
                }
            }
            ServerFrame::Goodbye { reason } => return Ended::Goodbye(reason),
            ServerFrame::Refuse { reason, .. } => return Ended::Lost(reason),
            ServerFrame::Hello(_) => return Ended::Lost("the service said hello twice".into()),
        }
    }
}
