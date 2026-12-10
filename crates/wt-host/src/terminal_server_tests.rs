//! The terminal socket end to end: a real controller and hub behind a
//! `TerminalServer` on a Unix socket, boards connected with
//! `terminal_client::connect`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use wt_app_core::terminal_protocol::{
    BoardFrame, Channel, ClientFrame, ClientHello, Control, ControlReply, GoodbyeReason,
    ServerFrame, ServiceHello, ServiceManager, TERMINAL_PROTOCOL, encode, read,
};
use wt_core::Domain;
use wt_runtime::{
    Demand, KeyedStamps, RelayPublisher, SourceSnapshot, SourceState, Stamp, TaskScope,
};
use wt_tui::{
    Board, HandoffExit, HandoffStep, SessionTarget, UiAction, UiActions, UiEvent, UiEventKind,
    UiReply, UiRequest, ViewState,
};

use super::*;
use crate::controller::{Controller, start};
use crate::terminal_client::{Connected, NOT_CONNECTED, connect};

/// A controller with a hub, served on a socket. The board the service
/// sends is the test's to publish.
struct Service {
    scope: TaskScope,
    controller: Controller,
    fixture: wt_app_core::test_support::CommandFixture,
    board: RelayPublisher<Board>,
    server: TerminalServer,
    socket: PathBuf,
    stop: CancellationToken,
    served: tokio::task::JoinHandle<anyhow::Result<()>>,
    _dir: tempfile::TempDir,
}

impl Service {
    async fn start() -> Self {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let host = Arc::new(crate::host_service::HostService::start(
            &scope,
            fixture.ctx.clone(),
            CancellationToken::new(),
        ));
        let fleet = crate::remote_board::start(&scope, &fixture.ctx, host);
        let controller = start(&scope, fixture.ctx.clone(), fleet);
        let (handle, board) = wt_runtime::relay_channel(&scope, "test-service-board", "a test");
        let frames = board_frames(&scope, handle.clone());
        let server = TerminalServer::new(
            controller.hub().clone(),
            handle,
            frames,
            ServiceIdentity {
                config: "fingerprint".into(),
                started_at_ms: 0,
                keep_running: true,
                manager: ServiceManager::None,
                install_root: None,
                environment: None,
            },
        );
        let dir = private_tempdir();
        let socket = dir.path().join("t.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let stop = CancellationToken::new();
        let served = tokio::spawn(server.clone().serve(listener, stop.clone()));
        Self {
            scope,
            controller,
            fixture,
            board,
            server,
            socket,
            stop,
            served,
            _dir: dir,
        }
    }

    fn publish(&self, board: Board) {
        self.board.snapshots().publish(
            Some(Arc::new(board)),
            SourceState::Ready,
            Default::default(),
        );
    }

    async fn finish(self) {
        self.stop.cancel();
        self.served.await.unwrap().unwrap();
        self.scope.cancel();
        self.controller.shutdown().await.unwrap();
        let _ = self.scope.shutdown(Duration::from_secs(5)).await;
        self.fixture.close().await.unwrap();
    }
}

/// A board trusts only a socket in a directory private to this user.
fn private_tempdir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn hello() -> ClientHello {
    ClientHello {
        protocol: TERMINAL_PROTOCOL,
        build: wt_app_core::build_info::build_id().to_owned(),
        config: "fingerprint".into(),
        starting: true,
        pid: std::process::id(),
    }
}

async fn board_client(scope: &TaskScope, socket: &Path) -> Connected {
    connect(scope, socket, hello()).await.unwrap()
}

fn request(id: u64, generation: u64, action: UiAction) -> UiRequest {
    UiRequest {
        id,
        generation,
        action,
        cancellation: None,
    }
}

fn fold(key: &str) -> UiAction {
    UiAction::FoldSection {
        key: key.into(),
        folded: true,
    }
}

async fn next_reply(actions: &mut UiActions) -> UiReply {
    tokio::time::timeout(Duration::from_secs(30), actions.replies.recv())
        .await
        .expect("the service answers")
        .expect("the board's endpoint is open")
}

/// The final reply to operation `id`, skipping progress lines.
async fn answer(actions: &mut UiActions, id: u64) -> UiReply {
    loop {
        let reply = next_reply(actions).await;
        if reply.operation_id == Some(id) && wt_app_core::terminal_protocol::is_final(&reply) {
            return reply;
        }
    }
}

async fn handoff_step(actions: &mut UiActions, id: u64) -> HandoffStep {
    loop {
        let reply = next_reply(actions).await;
        if reply.operation_id == Some(id)
            && let Some(step) = reply.handoff
        {
            return step;
        }
        assert!(
            reply.operation_id != Some(id) || reply.progress.is_some(),
            "operation {id} ended before its handoff: {reply:?}"
        );
    }
}

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Runs each command a handoff hands it and exits with the next scripted
/// code, as the attach client would when the person pressed a session key.
struct FakeRunner {
    exits: RefCell<VecDeque<i32>>,
    ran: RefCell<Vec<wt_tui::HandoffCommand>>,
}

impl wt_tui::SessionRunner for FakeRunner {
    fn run(
        &self,
        command: wt_tui::HandoffCommand,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<HandoffExit, String>>>> {
        self.ran.borrow_mut().push(command);
        let code = self.exits.borrow_mut().pop_front().unwrap_or(0);
        Box::pin(async move {
            Ok(HandoffExit {
                code: Some(code),
                status: format!("exit status: {code}"),
                stderr: String::new(),
                term: None,
            })
        })
    }
}

/// Two boards count from 1 and each hears only its own answers, under the
/// ids and generations it sent; the board each one sees is the service's.
#[tokio::test]
async fn requests_with_colliding_ids_reach_their_own_board() {
    let service = Service::start().await;
    let client = TaskScope::new();
    let mut a = board_client(&client, &service.socket).await;
    let mut b = board_client(&client, &service.socket).await;
    assert_eq!(a.hello.clock_epoch, Stamp::process_epoch());
    assert_eq!(a.actions.clock.epoch(), a.hello.clock_epoch);
    a.actions
        .requests
        .send(request(1, 10, fold("left")))
        .await
        .unwrap();
    b.actions
        .requests
        .send(request(1, 20, fold("right")))
        .await
        .unwrap();
    assert_eq!(answer(&mut a.actions, 1).await.ui_generation, Some(10));
    assert_eq!(answer(&mut b.actions, 1).await.ui_generation, Some(20));
    service.publish(Board {
        section_order: vec!["published".into()],
        ..Board::default()
    });
    for board in [&a.board, &b.board] {
        eventually("the service's board", || {
            board
                .snapshot()
                .data()
                .is_some_and(|data| data.section_order == ["published"])
        })
        .await;
    }
    // Shutdown says goodbye; each board shows why it lost the service.
    let lost = a.lost.clone();
    service.finish().await;
    tokio::time::timeout(Duration::from_secs(5), lost.cancelled())
        .await
        .unwrap();
    let state = a.board.snapshot().state().clone();
    assert!(
        matches!(&state, SourceState::Failed(reason) if reason.contains("was stopped")),
        "{state:?}"
    );
    // The last board stays on screen under the failure.
    assert!(a.board.snapshot().data().is_some());
    a.actions
        .requests
        .send(request(2, 10, fold("after")))
        .await
        .unwrap();
    let refused = answer(&mut a.actions, 2).await;
    assert!(
        refused.failed && refused.message.starts_with(NOT_CONNECTED),
        "{refused:?}"
    );
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;
}

/// A cancelled token crosses as a cancel frame, and the service's own
/// token stops the request.
#[tokio::test]
async fn a_cancel_frame_stops_its_request() {
    let service = Service::start().await;
    let client = TaskScope::new();
    let mut a = board_client(&client, &service.socket).await;
    let cancellation = CancellationToken::new();
    a.actions
        .requests
        .send(UiRequest {
            cancellation: Some(cancellation.clone()),
            ..request(
                4,
                1,
                UiAction::Session {
                    key: None,
                    target: SessionTarget::Manager,
                },
            )
        })
        .await
        .unwrap();
    assert!(matches!(
        handoff_step(&mut a.actions, 4).await,
        HandoffStep::Run(_)
    ));
    cancellation.cancel();
    let reply = answer(&mut a.actions, 4).await;
    assert_eq!(reply.message, "Request cancelled");
    service.finish().await;
}

/// A whole session over the socket: the command runs, its exit code picks
/// the next session, and the handoff ends when that one exits.
#[tokio::test]
async fn a_handoff_runs_navigates_and_ends() {
    let service = Service::start().await;
    let client = TaskScope::new();
    let mut a = board_client(&client, &service.socket).await;
    let runner = FakeRunner {
        // 111: the diff of the same worktree.
        exits: RefCell::new([111, 0].into()),
        ran: RefCell::default(),
    };
    a.actions
        .requests
        .send(request(
            7,
            1,
            UiAction::Session {
                key: Some("one".into()),
                target: SessionTarget::Shell,
            },
        ))
        .await
        .unwrap();
    loop {
        match handoff_step(&mut a.actions, 7).await {
            HandoffStep::Run(command) => {
                let exit = wt_tui::SessionRunner::run(&runner, command).await.unwrap();
                a.actions
                    .events
                    .send(UiEvent {
                        operation_id: 7,
                        kind: UiEventKind::HandoffExited(exit),
                    })
                    .unwrap();
            }
            HandoffStep::End { error } => {
                assert_eq!(error, None);
                break;
            }
        }
    }
    // Named for where the navigation ended: the diff of worktree "one".
    let returned = answer(&mut a.actions, 7).await.message;
    assert!(
        returned.starts_with("Returned from ") && returned.ends_with(" one · diff"),
        "{returned}"
    );
    let ran = runner.ran.take();
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert_ne!(ran[0].args, ran[1].args, "navigation ran the same session");
    // What the command needs from the service's environment comes with it.
    assert!(
        Path::new(&ran[0].program).is_absolute(),
        "{:?}",
        ran[0].program
    );
    assert!(ran[0].env.iter().any(|(name, _)| name == "TMUX_TMPDIR"));
    service.finish().await;
}

async fn create(actions: &mut UiActions, id: u64, input: &str, bind: bool) -> UiReply {
    actions
        .requests
        .send(request(
            id,
            1,
            UiAction::Create {
                placement: None,
                input: input.into(),
            },
        ))
        .await
        .unwrap();
    loop {
        let mut reply = next_reply(actions).await;
        if reply.operation_id != Some(id) || reply.progress.is_some() {
            continue;
        }
        if let Some(prepared) = reply.creation_prepared.take() {
            assert_eq!(prepared.key, input);
            let kind = if bind {
                UiEventKind::CreationBound
            } else {
                UiEventKind::CreationDeclined
            };
            actions
                .events
                .send(UiEvent {
                    operation_id: id,
                    kind,
                })
                .unwrap();
            continue;
        }
        if reply.creation_placement.is_some() {
            continue;
        }
        break reply;
    }
}

/// A creation's ticket crosses the socket and the board's answer comes
/// back: declined creates nothing, bound goes ahead.
#[tokio::test]
async fn a_creation_is_bound_or_declined_from_the_board() {
    let service = Service::start().await;
    let client = TaskScope::new();
    let mut a = board_client(&client, &service.socket).await;
    let declined = create(&mut a.actions, 1, "declined-tree", false).await;
    assert_eq!(
        declined.message,
        "Creation cancelled before checkout started"
    );
    let root = service.fixture.ctx.config.paths.worktree_root.clone();
    assert!(!root.join("declined-tree").exists());
    // Bound, it goes on to Git, which this fixture's branch prefix makes
    // refuse the name: the checkout step ran.
    let bound = create(&mut a.actions, 2, "bound-tree", true).await;
    assert_ne!(bound.message, declined.message);
    assert!(
        bound.message.contains("bound-tree") && bound.message.contains("git"),
        "{bound:?}"
    );
    service.finish().await;
}

/// Views from two boards merge in the hub; a view change sent as a request
/// is folded in, not run around the merge.
#[tokio::test]
async fn views_from_two_boards_merge() {
    let service = Service::start().await;
    let client = TaskScope::new();
    let mut a = board_client(&client, &service.socket).await;
    let b = board_client(&client, &service.socket).await;
    b.actions.views.send_replace(ViewState {
        perf: true,
        ..ViewState::default()
    });
    a.actions
        .requests
        .send(request(5, 1, UiAction::SetHistoryActive { active: true }))
        .await
        .unwrap();
    let folded = answer(&mut a.actions, 5).await;
    assert_eq!(folded.outcome, Some(wt_tui::ReplyOutcome::NoChange));
    let hub = service.controller.hub().clone();
    eventually("both views merged", || {
        let merged = hub.merged_views();
        merged.history && merged.perf
    })
    .await;
    drop(b);
    service.finish().await;
}

/// What the board asks of its source reaches the service's board source.
#[tokio::test]
async fn demand_reaches_the_service_board() {
    let mut service = Service::start().await;
    let client = TaskScope::new();
    let a = board_client(&client, &service.socket).await;
    let demand = Demand {
        whole: Some(wt_runtime::Request::Refresh),
        keys: [("one".to_owned(), wt_runtime::Request::Direct)].into(),
        ..Demand::default()
    };
    a.board.forward(&demand);
    tokio::time::timeout(Duration::from_secs(10), service.board.requested())
        .await
        .unwrap();
    assert_eq!(service.board.take_demand(), demand);
    service.finish().await;
}

/// A board that stops reading holds up neither the board frames nor the
/// replies of another.
#[tokio::test]
async fn a_slow_board_delays_no_other() {
    let service = Service::start().await;
    let client = TaskScope::new();
    let mut fast = board_client(&client, &service.socket).await;
    let mut slow = UnixStream::connect(&service.socket).await.unwrap();
    slow.write_all(&encode(&ClientFrame::Hello(hello())).unwrap())
        .await
        .unwrap();
    let rounds = 40;
    for round in 0..rounds {
        let mut board = wt_tui::testing::busy_board(60);
        board.section_order = vec![round.to_string()];
        service.publish(board);
        tokio::task::yield_now().await;
    }
    let last = (rounds - 1).to_string();
    let board = fast.board.clone();
    eventually("the latest board on the fast board", || {
        board
            .snapshot()
            .data()
            .is_some_and(|data| data.section_order == [last.as_str()])
    })
    .await;
    fast.actions
        .requests
        .send(request(1, 1, fold("fast")))
        .await
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), answer(&mut fast.actions, 1)).await;
    assert!(reply.is_ok(), "the slow board held up the fast one's reply");
    drop(slow);
    service.finish().await;
}

/// A service written by hand, to say exactly what a board hears.
struct FakeService {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

impl FakeService {
    async fn accept(listener: &UnixListener, clock_epoch: u64) -> Self {
        Self::accept_as(listener, clock_epoch, wt_app_core::build_info::build_id()).await
    }

    async fn accept_as(listener: &UnixListener, clock_epoch: u64, build: &str) -> Self {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, writer) = stream.into_split();
        let mut service = Self {
            reader: BufReader::new(read_half),
            writer,
        };
        assert!(matches!(service.next().await, Some(ClientFrame::Hello(_))));
        service
            .send(&ServerFrame::Hello(ServiceHello {
                protocol: TERMINAL_PROTOCOL,
                build: build.to_owned(),
                pid: 1,
                config: "fingerprint".into(),
                clock_epoch,
                keep_running: true,
                manager: ServiceManager::None,
                started_at_ms: 0,
            }))
            .await;
        service
    }

    async fn next(&mut self) -> Option<ClientFrame> {
        tokio::time::timeout(Duration::from_secs(10), read(&mut self.reader))
            .await
            .expect("the board sends a frame")
            .unwrap()
    }

    /// The next request frame, skipping views and demand.
    async fn request(&mut self) -> (u64, UiAction) {
        loop {
            if let Some(ClientFrame::Request { id, action, .. }) = self.next().await {
                return (id, action);
            }
        }
    }

    async fn send(&mut self, frame: &ServerFrame) {
        self.writer
            .write_all(&encode(frame).unwrap())
            .await
            .unwrap();
    }
}

/// A connection that drops: what could have written is uncertain, a menu
/// read failed, the board says why, and what follows fails at once.
#[tokio::test]
async fn a_lost_service_leaves_owed_writes_uncertain() {
    let dir = private_tempdir();
    let socket = dir.path().join("t.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = TaskScope::new();
    let (connected, mut service) = tokio::join!(
        board_client(&client, &socket),
        FakeService::accept(&listener, Stamp::process_epoch())
    );
    let mut a = connected;
    let menu = UiAction::PrepareGithub {
        key: "one".into(),
        ship: false,
    };
    assert!(menu.is_preparation());
    a.actions
        .requests
        .send(request(
            3,
            1,
            UiAction::SetTitle {
                key: "one".into(),
                title: "new".into(),
            },
        ))
        .await
        .unwrap();
    a.actions.requests.send(request(4, 1, menu)).await.unwrap();
    assert_eq!(service.request().await.0, 3);
    assert_eq!(service.request().await.0, 4);
    drop(service);
    let mut replies = [
        next_reply(&mut a.actions).await,
        next_reply(&mut a.actions).await,
    ];
    replies.sort_by_key(|reply| reply.operation_id);
    let [write, menu] = replies;
    assert_eq!(write.operation_id, Some(3));
    assert_eq!(write.ui_generation, Some(1));
    assert_eq!(write.outcome, Some(wt_tui::ReplyOutcome::Uncertain));
    assert!(write.message.contains(NOT_CONNECTED), "{write:?}");
    assert_eq!(menu.operation_id, Some(4));
    assert!(menu.failed, "{menu:?}");
    a.lost.cancelled().await;
    assert!(matches!(
        a.board.snapshot().state(),
        SourceState::Failed(reason) if reason.starts_with(NOT_CONNECTED)
    ));
    a.actions
        .requests
        .send(request(5, 1, fold("after")))
        .await
        .unwrap();
    let refused = next_reply(&mut a.actions).await;
    assert_eq!(refused.operation_id, Some(5));
    assert!(refused.failed && refused.message.starts_with(NOT_CONNECTED));
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;
}

/// A service whose hello names another build is refused before anything
/// else is said, naming both builds.
#[tokio::test]
async fn another_build_is_refused() {
    let service = Service::start().await;
    let client = TaskScope::new();
    let error = connect(
        &client,
        &service.socket,
        ClientHello {
            build: "another-build".into(),
            ..hello()
        },
    )
    .await
    .expect_err("refused");
    let crate::terminal_client::ConnectError::Refused(reason, Some(described)) = error else {
        panic!("{error}");
    };
    // The refusal describes the service, so the board can decide about it.
    assert_eq!(described.build, wt_app_core::build_info::build_id());
    assert!(reason.contains("another-build"), "{reason}");
    assert!(
        reason.contains(wt_app_core::build_info::build_id()),
        "{reason}"
    );
    service.finish().await;
}

/// The routing a connection does on its own: a user request that finds its
/// queue full is refused aloud, a background read is dropped.
#[tokio::test]
async fn a_full_queue_refuses_user_requests_and_drops_background_reads() {
    let scope = TaskScope::new();
    let (board, _publisher) = wt_runtime::relay_channel::<Board>(&scope, "routing-board", "a test");
    let (requests, mut user) = mpsc::channel(1);
    let (background, mut reads) = mpsc::channel(1);
    #[expect(
        clippy::disallowed_methods,
        reason = "a test endpoint's view channel, not board data"
    )]
    let (views, _seen) = watch::channel(ViewState::default());
    let (events, _events) = mpsc::unbounded_channel();
    #[expect(
        clippy::disallowed_methods,
        reason = "a test endpoint's lifecycle signal, not board data"
    )]
    let ((stopping, _), (heard, _)) = (watch::channel(None), watch::channel(None));
    let mut endpoint = Endpoint {
        requests,
        background,
        views,
        events,
        view: ViewState::default(),
        tokens: Arc::default(),
        stop: StopView {
            stopping: stopping.subscribe(),
            heard: heard.subscribe(),
        },
    };
    let (local, mut refused) = mpsc::unbounded_channel();
    let frame = |id, channel| ClientFrame::Request {
        id,
        generation: 1,
        action: fold("x"),
        channel,
    };
    for id in [1, 2] {
        assert!(
            endpoint
                .route(frame(id, Channel::User), &board, &local)
                .is_continue()
        );
        assert!(
            endpoint
                .route(frame(id + 10, Channel::Background), &board, &local)
                .is_continue()
        );
    }
    // A warm-up read (id 0) expects nothing back.
    assert!(
        endpoint
            .route(frame(0, Channel::Background), &board, &local)
            .is_continue()
    );
    assert_eq!(user.recv().await.unwrap().id, 1);
    assert_eq!(reads.recv().await.unwrap().id, 11);
    let busy = refused.try_recv().unwrap();
    assert_eq!(busy.operation_id, Some(2));
    assert!(busy.failed && busy.message == BUSY);
    // A dropped background read with an id (a log refresh) is answered, so
    // the board stops holding it in flight; a warm-up is not.
    let dropped = refused.try_recv().unwrap();
    assert_eq!(dropped.operation_id, Some(12));
    assert!(!dropped.failed);
    assert_eq!(dropped.outcome, Some(wt_tui::ReplyOutcome::NoChange));
    assert!(refused.try_recv().is_err(), "a warm-up read was answered");

    // A draining service runs nothing new and answers what has an id.
    stopping.send_replace(Some(GoodbyeReason::Restart));
    for (id, channel) in [
        (5, Channel::User),
        (15, Channel::Background),
        (0, Channel::Background),
    ] {
        assert!(
            endpoint
                .route(frame(id, channel), &board, &local)
                .is_continue()
        );
    }
    let user_refusal = refused.try_recv().unwrap();
    assert_eq!(user_refusal.operation_id, Some(5));
    assert!(user_refusal.failed && user_refusal.message == "the wt service is restarting");
    let read_refusal = refused.try_recv().unwrap();
    assert_eq!(read_refusal.operation_id, Some(15));
    assert!(!read_refusal.failed);
    assert!(refused.try_recv().is_err());
    assert!(user.try_recv().is_err() && reads.try_recv().is_err());
}

/// A write that fails ends only the writing: the connection's reader still
/// takes what the board sent before it left.
#[tokio::test]
async fn a_failed_write_does_not_end_the_reading() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    drop(theirs);
    let (_read_half, writer) = ours.into_split();
    let (_replies_in, replies) = mpsc::channel(1);
    let (local_in, local) = mpsc::unbounded_channel();
    #[expect(
        clippy::disallowed_methods,
        reason = "test frames and lifecycle signal, not board data"
    )]
    let ((_frames_in, frames), (_stopping_in, stopping), (_heard_in, heard)) = (
        watch::channel(None),
        watch::channel(None),
        watch::channel(None),
    );
    local_in
        .send(UiReply {
            operation_id: Some(1),
            ..UiReply::no_change("")
        })
        .unwrap();
    let done = CancellationToken::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        write_loop(
            writer,
            replies,
            local,
            BoardFrames(frames),
            CancellationToken::new(),
            done.clone(),
            Arc::default(),
            StopView { stopping, heard },
        ),
    )
    .await
    .expect("a failed write ends the writer");
    assert!(!done.is_cancelled(), "a failed write ended the reading");
}

/// Replies the drain queued but the writer has not written yet go out
/// before the goodbye, so the board hears how its work ended.
#[tokio::test]
async fn queued_replies_are_written_before_the_goodbye() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let (_read_half, writer) = ours.into_split();
    let (replies_in, replies) = mpsc::channel(4);
    let (local_in, local) = mpsc::unbounded_channel();
    #[expect(
        clippy::disallowed_methods,
        reason = "test frames and lifecycle signal, not board data"
    )]
    let ((_frames_in, frames), (_stopping_in, stopping), (_heard_in, heard)) = (
        watch::channel(None),
        watch::channel(Some(GoodbyeReason::Restart)),
        watch::channel(None),
    );
    replies_in
        .send(UiReply {
            operation_id: Some(1),
            ..UiReply::no_change("done")
        })
        .await
        .unwrap();
    local_in
        .send(UiReply {
            operation_id: Some(2),
            ..UiReply::failure("the wt service is restarting")
        })
        .unwrap();
    let goodbye = CancellationToken::new();
    goodbye.cancel();
    tokio::time::timeout(
        Duration::from_secs(5),
        write_loop(
            writer,
            replies,
            local,
            BoardFrames(frames),
            goodbye,
            CancellationToken::new(),
            Arc::default(),
            StopView { stopping, heard },
        ),
    )
    .await
    .expect("the writer ends after its goodbye");
    let mut reader = BufReader::new(theirs);
    let mut heard_ids = Vec::new();
    loop {
        match read::<ServerFrame, _>(&mut reader).await.unwrap() {
            Some(ServerFrame::Reply(reply)) => heard_ids.push(reply.operation_id),
            Some(ServerFrame::Goodbye { reason }) => {
                assert_eq!(reason, GoodbyeReason::Restart);
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    heard_ids.sort();
    assert_eq!(heard_ids, [Some(1), Some(2)]);
}

/// `Control::Replace` (`wt service restart` from a shell) stops the
/// process while boards hear a restart; a real stop still wins.
#[tokio::test]
async fn a_replaced_service_stops_while_boards_hear_a_restart() {
    let service = Service::start().await;
    let client = TaskScope::new();
    let mut a = board_client(&client, &service.socket).await;
    let replace = || Control::Replace {
        reason: "a test".into(),
    };
    assert_eq!(
        crate::terminal_client::control(&service.socket, replace())
            .await
            .unwrap(),
        ControlReply::Goodbye {
            reason: GoodbyeReason::Shutdown
        }
    );
    let asked = tokio::time::timeout(Duration::from_secs(5), service.server.stop_requested())
        .await
        .unwrap();
    assert_eq!(asked, GoodbyeReason::Shutdown);
    service.server.begin_drain(asked);
    assert_eq!(service.server.stopping(), Some(GoodbyeReason::Shutdown));
    a.actions
        .requests
        .send(request(1, 1, fold("late")))
        .await
        .unwrap();
    let refused = answer(&mut a.actions, 1).await;
    assert_eq!(
        refused.message, "the wt service is restarting",
        "{refused:?}"
    );
    let lost = a.lost.clone();
    service.finish().await;
    lost.cancelled().await;
    let handle = a.board.clone();
    eventually("the restart notice", || {
        failed_with(&handle, "the wt service is restarting")
    })
    .await;
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;

    assert_eq!(
        heard(Some(GoodbyeReason::Shutdown), Some(GoodbyeReason::Restart)),
        Some(GoodbyeReason::Restart)
    );
    let mut told = Some(GoodbyeReason::Restart);
    assert!(upgrade(&mut told, GoodbyeReason::Shutdown));
    assert_eq!(
        heard(Some(GoodbyeReason::Shutdown), told),
        Some(GoodbyeReason::Shutdown)
    );
    assert_eq!(
        heard(Some(GoodbyeReason::Restart), Some(GoodbyeReason::Restart)),
        Some(GoodbyeReason::Restart)
    );
}

/// A board too large for a frame reaches boards as a failure that names the
/// cause; they keep their last board under it until one that fits arrives.
#[tokio::test]
async fn a_board_too_large_to_send_fails_on_the_boards() {
    let snapshot =
        SourceSnapshot::test_live(Some(Board::default()), SourceState::Ready, Domain::Metadata);
    let small = board_bytes(&snapshot, 1 << 20).expect("a frame");
    assert!(matches!(
        serde_json::from_slice::<ServerFrame>(&small).unwrap(),
        ServerFrame::Board(_)
    ));
    let failed = board_bytes(&snapshot, 16).expect("a frame");
    let ServerFrame::BoardFailed { reason } = serde_json::from_slice(&failed).unwrap() else {
        panic!("{}", String::from_utf8_lossy(&failed));
    };
    assert!(reason.contains("exceeds"), "{reason}");

    let dir = private_tempdir();
    let socket = dir.path().join("t.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = TaskScope::new();
    let (connected, mut service) = tokio::join!(
        board_client(&client, &socket),
        FakeService::accept(&listener, Stamp::process_epoch())
    );
    service
        .send(&ServerFrame::Board(BoardFrame::of(&snapshot)))
        .await;
    let handle = connected.board.clone();
    eventually("the first board", || handle.snapshot().data().is_some()).await;
    service
        .send(&ServerFrame::BoardFailed {
            reason: "the wt service cannot send its board: too big".into(),
        })
        .await;
    eventually("the failure", || {
        failed_with(&handle, "the wt service cannot send its board: too big")
    })
    .await;
    assert!(handle.snapshot().data().is_some(), "the last board stays");
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;
}

/// A board that cannot read a newer build's hello learns that build from
/// the control status every build reads, and decides about it as about a
/// refusal; it does not take the service for busy forever.
#[tokio::test]
async fn an_unreadable_hello_falls_back_to_the_control_status() {
    let dir = private_tempdir();
    let socket = dir.path().join("t.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let serving = tokio::spawn(async move {
        // The board: a hello with a manager this build does not know.
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let _ = read::<serde_json::Value, _>(&mut reader).await;
        writer
            .write_all(
                br#"{"hello":{"protocol":2,"build":"newer","pid":7,"config":"c","clock_epoch":1,"keep_running":true,"manager":"runit","started_at_ms":5,"later":1}}
"#,
            )
            .await
            .unwrap();
        // Its control status, as a newer build writes it.
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let _ = read::<serde_json::Value, _>(&mut reader).await;
        let _ = read::<serde_json::Value, _>(&mut reader).await;
        writer
            .write_all(
                br#"{"status":{"control_protocol":3,"build":"newer","version":"v9","pid":7,"started_at_ms":5,"config":"c","manager":"runit","later":true}}
"#,
            )
            .await
            .unwrap();
    });
    let refused = crate::terminal_client::Link::open(&socket, hello())
        .await
        .err()
        .expect("an unreadable hello is not a connection");
    let crate::terminal_client::ConnectError::Refused(reason, Some(service)) = refused else {
        panic!("{refused:?}");
    };
    assert!(reason.contains("newer"), "{reason}");
    assert_eq!(service.build, "newer");
    assert_eq!(service.manager, ServiceManager::None);
    serving.await.unwrap();
}

/// A board that quits sends what it queued just before: a write pressed
/// before `q`, and how a session it ran ended.
#[tokio::test]
async fn a_quitting_board_sends_what_it_queued() {
    let dir = private_tempdir();
    let socket = dir.path().join("t.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = TaskScope::new();
    let (connected, mut service) = tokio::join!(
        board_client(&client, &socket),
        FakeService::accept(&listener, Stamp::process_epoch())
    );
    connected
        .actions
        .events
        .send(UiEvent {
            operation_id: 7,
            kind: UiEventKind::CreationBound,
        })
        .unwrap();
    connected
        .actions
        .requests
        .send(request(8, 1, fold("last")))
        .await
        .unwrap();
    client.cancel();
    let mut seen = Vec::new();
    while let Ok(Some(frame)) = tokio::time::timeout(
        Duration::from_secs(5),
        read::<ClientFrame, _>(&mut service.reader),
    )
    .await
    .unwrap()
    {
        seen.push(frame);
    }
    assert!(
        seen.iter()
            .any(|frame| matches!(frame, ClientFrame::Event(event) if event.operation_id == 7)),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|frame| matches!(frame, ClientFrame::Request { id: 8, .. })),
        "{seen:?}"
    );
    let _ = client.shutdown(Duration::from_secs(5)).await;
}

/// A socket in a directory other users can reach is never trusted: it
/// could be another user's, handing the board commands to run.
#[tokio::test]
async fn a_socket_in_a_shared_directory_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = private_tempdir();
    let shared = dir.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    let socket = shared.join("t.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    let client = TaskScope::new();
    let error = connect(&client, &socket, hello())
        .await
        .expect_err("refused");
    assert!(
        matches!(&error, crate::terminal_client::ConnectError::Failed(reason) if reason.to_string().contains("private")),
        "{error}"
    );
    let error = crate::terminal_client::control(&socket, Control::Status)
        .await
        .expect_err("refused");
    assert!(
        matches!(error, crate::terminal_client::ConnectError::Failed(_)),
        "{error}"
    );
}

/// The clock audit over a socket: an optimistic change the service accepted
/// for a remote row settles on the service's own read that started after
/// the accept, and not on an older one. Both are on the service's clock,
/// which is not this process's.
#[tokio::test]
async fn a_change_settles_on_the_service_s_confirming_read() {
    let epoch = Stamp::process_epoch() ^ 0x5a5a;
    let at = |offset| Stamp::on_clock_for_test(epoch, offset);
    let dir = private_tempdir();
    let socket = dir.path().join("t.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = TaskScope::new();
    let (connected, mut service) = tokio::join!(
        board_client(&client, &socket),
        FakeService::accept(&listener, epoch)
    );
    let mut model = wt_tui::Model::default();
    wt_tui::testing::set_clock(&mut model, connected.actions.clock.clone());
    let mut updates = connected.board.subscribe();
    let mut actions = connected.actions;
    let key = "@box/one";
    let board = |filed: bool| Board {
        rows: vec![wt_tui::BoardRow {
            key: key.into(),
            host: Some("box".into()),
            slug: "one".into(),
            title: "one".into(),
            filed_in: filed.then(|| "Later".to_owned()),
            ..wt_tui::BoardRow::default()
        }],
        sections: vec![wt_tui::BoardSection {
            key: "Later".into(),
            title: "Later".into(),
            rows: if filed { vec![0] } else { Vec::new() },
            ..Default::default()
        }],
        ..Board::default()
    };
    let read_at = |offset| {
        SourceSnapshot::test_live(Some(()), SourceState::Ready, Domain::Git)
            .test_keyed(
                Domain::Metadata,
                KeyedStamps::new(at(offset), [(key.to_owned(), at(offset))].into()),
            )
            .domains()
            .clone()
    };
    let mut frame = async |service: &mut FakeService, filed: bool, offset: i64| {
        service
            .send(&ServerFrame::Board(BoardFrame {
                data: Some(Arc::new(board(filed))),
                state: SourceState::Ready,
                domains: read_at(offset),
            }))
            .await;
        tokio::time::timeout(Duration::from_secs(10), updates.changed())
            .await
            .unwrap()
            .unwrap();
        updates.borrow_and_update().clone()
    };
    model.apply(frame(&mut service, false, 10).await);
    let action = UiAction::MoveSection {
        key: key.into(),
        section: Some("Later".into()),
        seen: None,
    };
    wt_tui::testing::begin(&mut model, 1, &action);
    assert!(wt_tui::testing::is_pending(&model, 1));
    service
        .send(&ServerFrame::Reply(
            UiReply {
                operation_id: Some(1),
                ..UiReply::accepted("Moved", at(100))
            }
            .into(),
        ))
        .await;
    let reply = next_reply(&mut actions).await;
    assert_eq!(reply.outcome, Some(wt_tui::ReplyOutcome::Accepted(at(100))));
    model.reply(reply);
    assert!(wt_tui::testing::is_pending(&model, 1));
    // Shows the move, but from a read that started before the accept.
    model.apply(frame(&mut service, true, 50).await);
    assert!(
        wt_tui::testing::is_pending(&model, 1),
        "settled on a read older than the accept"
    );
    model.apply(frame(&mut service, true, 150).await);
    assert!(
        !wt_tui::testing::is_pending(&model, 1),
        "the service's confirming read did not settle it"
    );
    drop(service);
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;
}

/// Counts the times a board asked to start the service.
#[derive(Default)]
struct CountingStarter(std::sync::atomic::AtomicUsize);

impl CountingStarter {
    fn count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::terminal_client::ServiceStarter for CountingStarter {
    fn start(&self) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {})
    }
}

/// A board that reconnects, its service's first hello on `epoch`.
async fn reconnecting_board(
    scope: &TaskScope,
    socket: &Path,
    listener: &UnixListener,
    epoch: u64,
    starter: Arc<CountingStarter>,
) -> (Connected, FakeService) {
    let (link, service) = tokio::join!(
        crate::terminal_client::Link::open(socket, hello()),
        FakeService::accept(listener, epoch)
    );
    let lifecycle = crate::terminal_client::Lifecycle {
        socket: socket.to_owned(),
        build: wt_app_core::build_info::build_id().to_owned(),
        config: "fingerprint".into(),
        target: Arc::new(|| wt_app_core::service_lifecycle::Target::Development),
        starter,
        connected: None,
    };
    (
        crate::terminal_client::attach(scope, link.unwrap(), Some(lifecycle)),
        service,
    )
}

fn failed_with(board: &wt_runtime::SourceHandle<Board>, text: &str) -> bool {
    matches!(board.snapshot().state(), SourceState::Failed(reason) if reason.contains(text))
}

/// A service that crashed is started again by the board, which then
/// adopts the new service's clock and works under the same handles.
#[tokio::test]
async fn after_a_crash_the_board_starts_the_service_and_reconnects() {
    let dir = private_tempdir();
    let socket = dir.path().join("t.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = TaskScope::new();
    let starter = Arc::new(CountingStarter::default());
    let (mut board, service) = reconnecting_board(
        &client,
        &socket,
        &listener,
        Stamp::process_epoch(),
        starter.clone(),
    )
    .await;
    drop(service);
    drop(listener);
    std::fs::remove_file(&socket).unwrap();
    board.lost.cancelled().await;
    let handle = board.board.clone();
    eventually("the crash notice", || {
        failed_with(&handle, "stopped unexpectedly")
    })
    .await;
    eventually("the board starts the service", || starter.count() == 1).await;
    // Meanwhile a request fails at once, saying why.
    board
        .actions
        .requests
        .send(request(2, 1, fold("meanwhile")))
        .await
        .unwrap();
    let refused = answer(&mut board.actions, 2).await;
    assert!(
        refused.failed && refused.message.contains("stopped unexpectedly"),
        "{refused:?}"
    );
    let listener = UnixListener::bind(&socket).unwrap();
    let epoch = Stamp::process_epoch() ^ 0x77;
    let mut service = FakeService::accept(&listener, epoch).await;
    let clock = board.actions.clock.clone();
    eventually("the new clock", || clock.epoch() == epoch).await;
    service
        .send(&ServerFrame::Board(BoardFrame {
            data: Some(Arc::new(Board::default())),
            state: SourceState::Ready,
            domains: Default::default(),
        }))
        .await;
    let handle = board.board.clone();
    eventually("a live board again", || {
        matches!(handle.snapshot().state(), SourceState::Ready)
    })
    .await;
    board
        .actions
        .requests
        .send(request(3, 1, fold("after")))
        .await
        .unwrap();
    assert_eq!(service.request().await.0, 3);
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;
}

/// A stopped service is never started by a board, which says how to
/// start it and comes back when someone does.
#[tokio::test]
async fn a_stopped_service_stays_stopped_until_started() {
    let dir = private_tempdir();
    let socket = dir.path().join("t.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = TaskScope::new();
    let starter = Arc::new(CountingStarter::default());
    let (board, mut service) = reconnecting_board(
        &client,
        &socket,
        &listener,
        Stamp::process_epoch(),
        starter.clone(),
    )
    .await;
    service
        .send(&ServerFrame::Goodbye {
            reason: GoodbyeReason::Shutdown,
        })
        .await;
    drop(service);
    drop(listener);
    std::fs::remove_file(&socket).unwrap();
    board.lost.cancelled().await;
    let handle = board.board.clone();
    eventually("the stopped notice", || {
        failed_with(&handle, "the wt service was stopped (wt service start)")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(starter.count(), 0, "a board started a stopped service");
    let listener = UnixListener::bind(&socket).unwrap();
    let epoch = Stamp::process_epoch() ^ 0x99;
    let _service = FakeService::accept(&listener, epoch).await;
    let clock = board.actions.clock.clone();
    eventually("the restarted service's clock", || clock.epoch() == epoch).await;
    assert_eq!(starter.count(), 0);
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;
}

/// After a restart goodbye a reconnecting board on the target build that
/// finds another build serving stays away from it.
#[tokio::test]
async fn a_board_stays_away_from_another_build() {
    let dir = private_tempdir();
    let socket = dir.path().join("t.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = TaskScope::new();
    let starter = Arc::new(CountingStarter::default());
    let (board, mut service) = reconnecting_board(
        &client,
        &socket,
        &listener,
        Stamp::process_epoch(),
        starter.clone(),
    )
    .await;
    service
        .send(&ServerFrame::Goodbye {
            reason: GoodbyeReason::Restart,
        })
        .await;
    drop(service);
    board.lost.cancelled().await;
    let handle = board.board.clone();
    eventually("the restart notice", || failed_with(&handle, "restarting")).await;
    let other =
        FakeService::accept_as(&listener, Stamp::process_epoch() ^ 5, "another-build").await;
    let handle = board.board.clone();
    eventually("the other-build notice", || {
        failed_with(&handle, "the wt service runs another build; restart wt")
    })
    .await;
    drop(other);
    assert_eq!(board.actions.clock.epoch(), Stamp::process_epoch());
    assert_eq!(starter.count(), 0);
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;
}

/// A session the board runs when the service goes away is left alone: its
/// handoff ends quietly instead of failing, so returning shows no error.
#[tokio::test]
async fn a_lost_service_ends_a_running_handoff_quietly() {
    let dir = private_tempdir();
    let socket = dir.path().join("t.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = TaskScope::new();
    let starter = Arc::new(CountingStarter::default());
    let (mut board, mut service) =
        reconnecting_board(&client, &socket, &listener, Stamp::process_epoch(), starter).await;
    board
        .actions
        .requests
        .send(request(
            4,
            1,
            UiAction::Session {
                key: None,
                target: SessionTarget::Shell,
            },
        ))
        .await
        .unwrap();
    assert_eq!(service.request().await.0, 4);
    service
        .send(&ServerFrame::Reply(
            UiReply {
                operation_id: Some(4),
                handoff: Some(HandoffStep::Run(wt_tui::HandoffCommand {
                    program: "true".into(),
                    args: Vec::new(),
                    cwd: "/".into(),
                    env: Vec::new(),
                })),
                ..UiReply::default()
            }
            .into(),
        ))
        .await;
    assert!(matches!(
        handoff_step(&mut board.actions, 4).await,
        HandoffStep::Run(_)
    ));
    drop(service);
    let end = next_reply(&mut board.actions).await;
    assert_eq!(end.operation_id, Some(4));
    assert!(
        matches!(end.handoff, Some(HandoffStep::End { error: None })),
        "{end:?}"
    );
    let last = next_reply(&mut board.actions).await;
    assert_eq!(last.operation_id, Some(4));
    assert!(!last.failed && last.message.is_empty(), "{last:?}");
    assert_eq!(last.outcome, Some(wt_tui::ReplyOutcome::NoChange));
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;
}

/// Send a control connection's two frames as raw lines and read the line
/// that answers them.
async fn raw_control(socket: &std::path::Path, hello: &str, request: &str) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    stream
        .write_all(format!("{hello}\n{request}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::io::BufReader::new(stream)
        .read_line(&mut line)
        .await
        .unwrap();
    line
}

/// A stop that arrives while a restart drains wins: the service will not
/// run again, the stopping client is told so, and a later restart request
/// is told it will stop.
#[tokio::test]
async fn a_stop_during_a_restart_drain_wins() {
    let service = Service::start().await;
    let control = |request| crate::terminal_client::control(&service.socket, request);
    let restart = || Control::Restart {
        reason: "a test".into(),
    };
    assert_eq!(
        control(restart()).await.unwrap(),
        ControlReply::Goodbye {
            reason: GoodbyeReason::Restart
        }
    );
    service.server.begin_stop(GoodbyeReason::Restart);
    assert_eq!(service.server.stopping(), Some(GoodbyeReason::Restart));
    assert_eq!(
        control(Control::Shutdown).await.unwrap(),
        ControlReply::Goodbye {
            reason: GoodbyeReason::Shutdown
        }
    );
    assert_eq!(service.server.stopping(), Some(GoodbyeReason::Shutdown));
    assert_eq!(
        control(restart()).await.unwrap(),
        ControlReply::Goodbye {
            reason: GoodbyeReason::Shutdown
        }
    );
    // A signal during the drain upgrades the same way.
    service.server.begin_stop(GoodbyeReason::Restart);
    assert_eq!(service.server.stopping(), Some(GoodbyeReason::Shutdown));
    service.finish().await;
}

/// A drain refuses new requests with its reason while the replies of what
/// it accepted still arrive, then says goodbye; status and stop requests
/// come over their own connections.
#[tokio::test]
async fn control_requests_and_a_drain() {
    let service = Service::start().await;
    let client = TaskScope::new();
    let mut a = board_client(&client, &service.socket).await;
    let status = crate::terminal_client::control(&service.socket, Control::Status)
        .await
        .unwrap();
    let ControlReply::Status(status) = status else {
        panic!("{status:?}");
    };
    assert_eq!(status.boards, 1);
    assert_eq!(status.stopping, None);
    assert_eq!(status.build, wt_app_core::build_info::build_id());
    // A control client of another build is served; a board of one is not.
    let reply = raw_control(
        &service.socket,
        r#"{"hello":{"role":"control","control_protocol":9,"build":"doctored-build","pid":1,"later":true}}"#,
        r#"{"request":"status"}"#,
    )
    .await;
    assert!(reply.starts_with(r#"{"status":"#), "{reply}");
    let unknown = raw_control(
        &service.socket,
        r#"{"hello":{"role":"control","build":"doctored-build"}}"#,
        r#"{"request":"reload"}"#,
    )
    .await;
    assert!(unknown.starts_with(r#"{"refuse":"#), "{unknown}");
    let doctored = connect(
        &client,
        &service.socket,
        ClientHello {
            build: "doctored-build".into(),
            ..hello()
        },
    )
    .await
    .expect_err("another build's board is refused");
    assert!(
        doctored.to_string().contains("doctored-build"),
        "{doctored}"
    );
    let restart = crate::terminal_client::control(
        &service.socket,
        Control::Restart {
            reason: "a test".into(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        restart,
        ControlReply::Goodbye {
            reason: GoodbyeReason::Restart
        }
    ));
    let asked = tokio::time::timeout(Duration::from_secs(5), service.server.stop_requested())
        .await
        .unwrap();
    assert_eq!(asked, GoodbyeReason::Restart);
    service.server.begin_stop(asked);
    a.actions
        .requests
        .send(request(1, 1, fold("late")))
        .await
        .unwrap();
    let refused = answer(&mut a.actions, 1).await;
    assert!(
        refused.failed && refused.message == "the wt service is restarting",
        "{refused:?}"
    );
    // New boards are refused while it drains.
    let error = connect(&client, &service.socket, hello())
        .await
        .expect_err("refused");
    assert!(error.to_string().contains("restarting"), "{error}");
    let lost = a.lost.clone();
    service.finish().await;
    lost.cancelled().await;
    let handle = a.board.clone();
    eventually("the restart goodbye", || {
        failed_with(&handle, "the wt service is restarting")
    })
    .await;
    client.cancel();
    let _ = client.shutdown(Duration::from_secs(5)).await;
}
