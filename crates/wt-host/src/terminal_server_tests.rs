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
    BoardFrame, Channel, ClientFrame, ClientHello, ServerFrame, ServiceHello, ServiceManager,
    TERMINAL_PROTOCOL, encode, read,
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
            "fingerprint".into(),
            0,
        );
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("t.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let stop = CancellationToken::new();
        let served = tokio::spawn(server.serve(listener, stop.clone()));
        Self {
            scope,
            controller,
            fixture,
            board,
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
        matches!(&state, SourceState::Failed(reason) if reason.contains("shut down")),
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
        refused.failed && refused.message == NOT_CONNECTED,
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
                    target: SessionTarget::Main,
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
    assert_eq!(
        answer(&mut a.actions, 7).await.message,
        "Returned from session"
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
                build: wt_app_core::build_info::build_id().to_owned(),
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
    let dir = tempfile::tempdir().unwrap();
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
    assert!(refused.failed && refused.message == NOT_CONNECTED);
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
    .err()
    .expect("refused");
    let crate::terminal_client::ConnectError::Refused(reason) = error else {
        panic!("{error}");
    };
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
    let mut endpoint = Endpoint {
        requests,
        background,
        views,
        events,
        view: ViewState::default(),
        tokens: Arc::default(),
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
    assert_eq!(user.recv().await.unwrap().id, 1);
    assert_eq!(reads.recv().await.unwrap().id, 11);
    let busy = refused.try_recv().unwrap();
    assert_eq!(busy.operation_id, Some(2));
    assert!(busy.failed && busy.message == BUSY);
    assert!(
        refused.try_recv().is_err(),
        "a background read was answered"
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
    let dir = tempfile::tempdir().unwrap();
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
