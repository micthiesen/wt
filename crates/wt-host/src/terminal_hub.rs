//! One controller, several terminals. The hub gives each terminal (the
//! in-process board included, so there is one code path) its own
//! [`wt_tui::UiActions`] endpoint, and carries the terminal's identity with
//! everything it sends and everything the controller emits for it. Request
//! and operation ids are the terminal's own and collide across terminals;
//! they are never rewritten, so a terminal sees exactly the ids it sent.
//!
//! The controller runs with any number of terminals attached, none included.
//! A terminal's endpoint holds nothing of the controller but channels, so a
//! socket server can hold one for a remote board (see docs/architecture.md).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_util::sync::CancellationToken;
use wt_tui::{ActionController, UiActions, UiReply, UiRequest, ViewState};

use crate::controller::EventRouter;

/// A terminal attached to the hub. Never reused while the hub lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TerminalId(u64);

impl TerminalId {
    pub fn get(self) -> u64 {
        self.0
    }

    #[cfg(test)]
    pub(crate) const fn test(id: u64) -> Self {
        Self(id)
    }
}

impl fmt::Display for TerminalId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "terminal {}", self.0)
    }
}

/// What the controller does when a terminal has not read its replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyBound {
    /// The controller waits for room, as it always has for the in-process
    /// board: that board shares the controller's process, so a board that
    /// stopped reading has stopped the process with it. Only for a terminal
    /// that is alone on its controller; it holds up every other terminal
    /// while it is full.
    Wait,
    /// At most this many replies wait unread. The reply that finds them all
    /// waiting detaches the terminal, as if it had left: its unaccepted
    /// requests are cancelled and what it is still owed goes unheard (see
    /// [`TerminalHub::attach`]). Progress lines are dropped instead.
    Detach(usize),
}

/// Room a client terminal has for unread replies. Replies are small and the
/// endpoint's writer drains them as fast as its transport takes them, so a
/// full queue means a stuck client, not a burst.
pub const CLIENT_REPLIES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachOptions {
    pub replies: ReplyBound,
    /// The terminal's process exits with the controller, and the person
    /// reads its stderr after the board closes: replies that arrive after
    /// the terminal left are printed there, as the in-process board always
    /// did on quit.
    pub report_to_stderr: bool,
}

impl AttachOptions {
    /// The board that runs in the controller's own process.
    pub fn in_process() -> Self {
        Self {
            replies: ReplyBound::Wait,
            report_to_stderr: true,
        }
    }

    /// A terminal the controller must not wait for, such as a socket client.
    pub fn client() -> Self {
        Self {
            replies: ReplyBound::Detach(CLIENT_REPLIES),
            report_to_stderr: false,
        }
    }
}

/// An attached terminal's endpoint. Dropping `actions` (or only its reply
/// receiver) detaches the terminal.
pub struct Attached {
    pub id: TerminalId,
    pub actions: UiActions,
}

/// Attaches terminals to one controller. Cheap to clone; every clone
/// attaches to the same controller.
#[derive(Clone)]
pub struct TerminalHub {
    input: mpsc::UnboundedSender<HubInput>,
    next: Arc<AtomicU64>,
    /// Fired when the controller begins to shut down: no terminal attaches
    /// after it, and attached ones stop sending requests.
    closing: CancellationToken,
    views: Arc<Views>,
    /// Requests the controller holds, queued or running, as of its last
    /// turn. A service that may leave when idle reads it.
    in_flight: Arc<AtomicUsize>,
}

/// The controller's side of the hub.
pub(crate) struct HubPort {
    pub(crate) input: mpsc::UnboundedReceiver<HubInput>,
    /// Every attached terminal's views, merged.
    pub(crate) views: watch::Receiver<ViewState>,
}

pub(crate) enum HubInput {
    Attach {
        link: Arc<TerminalLink>,
        port: ActionController,
    },
    Request(Box<Incoming>),
    /// The terminal's request channels are closed and drained: shutdown
    /// waits for nothing more from it.
    StreamsClosed(TerminalId),
    /// The terminal left. Sent after every request it sent.
    Detached(TerminalId),
}

/// A request and the terminal that sent it.
pub(crate) struct Incoming {
    pub(crate) link: Arc<TerminalLink>,
    pub(crate) request: UiRequest,
    pub(crate) background: bool,
    /// Its place in the terminal's queue bound; released when the request
    /// leaves the controller's queue. `None` for what a departed terminal
    /// had already sent.
    pub(crate) permit: Option<OwnedSemaphorePermit>,
}

/// How many of one terminal's requests wait in the controller's queue,
/// beyond those its own channels hold. Per terminal, so one terminal's
/// backlog never keeps another's requests from being read.
const QUEUED_FOREGROUND: usize = 32;
const QUEUED_BACKGROUND: usize = 8;

impl TerminalHub {
    pub(crate) fn new() -> (Self, HubPort) {
        let (input, incoming) = mpsc::unbounded_channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "which views the terminals have open is a control signal, not board data"
        )]
        let (merged, views) = watch::channel(ViewState::default());
        (
            Self {
                input,
                next: Arc::new(AtomicU64::new(1)),
                closing: CancellationToken::new(),
                views: Arc::new(Views {
                    merged,
                    merge: Mutex::default(),
                }),
                in_flight: Arc::default(),
            },
            HubPort {
                input: incoming,
                views,
            },
        )
    }

    /// Attach a terminal. Its requests, events and views reach the
    /// controller under its own id, and only it hears the replies to them.
    /// `None` once the controller is shutting down or gone.
    ///
    /// When the terminal leaves (drops its endpoint, or overflows a
    /// [`ReplyBound::Detach`] bound): its queued preparations, menu reads,
    /// background reads and session entries are cancelled, as are those
    /// running; every handoff or creation waiting for its answer is
    /// declined; its accepted writes run to the end. A failure among them
    /// reaches the attention feed, as every failed request does.
    pub fn attach(&self, options: AttachOptions) -> Option<Attached> {
        if self.closing.is_cancelled() {
            return None;
        }
        let id = TerminalId(self.next.fetch_add(1, Ordering::Relaxed));
        let (actions, port) = match options.replies {
            ReplyBound::Wait => wt_tui::action_channel(),
            ReplyBound::Detach(bound) => wt_tui::action_channel_with_replies(bound.max(1)),
        };
        let link = Arc::new(TerminalLink::new(
            id,
            port.replies.clone(),
            options.replies,
            options.report_to_stderr,
        ));
        self.input.send(HubInput::Attach { link, port }).ok()?;
        Some(Attached { id, actions })
    }

    /// Requests the controller holds, queued or running.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    pub(crate) fn set_in_flight(&self, count: usize) {
        self.in_flight.store(count, Ordering::Relaxed);
    }

    /// Every attached terminal's views, merged, as the sources follow them.
    #[cfg(test)]
    pub(crate) fn merged_views(&self) -> ViewState {
        self.views.merged.borrow().clone()
    }

    /// Stop admitting terminals, and stop reading requests from the
    /// attached ones once their channels are drained.
    pub(crate) fn close(&self) {
        self.closing.cancel();
    }

    /// Carry one attached terminal until it leaves.
    pub(crate) fn pump(
        &self,
        link: Arc<TerminalLink>,
        port: ActionController,
        router: EventRouter,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        pump(
            link,
            port,
            router,
            self.views.clone(),
            self.input.clone(),
            self.closing.clone(),
        )
    }
}

/// The controller's handle on one terminal: where its replies go, and
/// whether it is still there.
pub(crate) struct TerminalLink {
    pub(crate) id: TerminalId,
    /// Taken when the terminal leaves, so its endpoint sees its replies end
    /// even while requests that answered it are still running.
    replies: Mutex<Option<mpsc::Sender<UiReply>>>,
    bound: ReplyBound,
    pub(crate) report_to_stderr: bool,
    gone: CancellationToken,
}

impl TerminalLink {
    pub(crate) fn new(
        id: TerminalId,
        replies: mpsc::Sender<UiReply>,
        bound: ReplyBound,
        report_to_stderr: bool,
    ) -> Self {
        Self {
            id,
            replies: Mutex::new(Some(replies)),
            bound,
            report_to_stderr,
            gone: CancellationToken::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(id: u64, replies: mpsc::Sender<UiReply>) -> Arc<Self> {
        Arc::new(Self::new(
            TerminalId::test(id),
            replies,
            ReplyBound::Wait,
            false,
        ))
    }

    pub(crate) fn is_gone(&self) -> bool {
        self.gone.is_cancelled()
    }

    /// The terminal is gone: nothing more reaches it.
    pub(crate) fn leave(&self) {
        self.gone.cancel();
        drop(self.sender_slot().take());
    }

    fn sender_slot(&self) -> std::sync::MutexGuard<'_, Option<mpsc::Sender<UiReply>>> {
        self.replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn sender(&self) -> Option<mpsc::Sender<UiReply>> {
        self.sender_slot().clone()
    }

    /// Deliver a reply the terminal is owed. `Err` hands back a reply that
    /// nobody will hear.
    pub(crate) async fn deliver(&self, reply: UiReply) -> Result<(), Box<UiReply>> {
        let Some(replies) = self.sender() else {
            return Err(Box::new(reply));
        };
        match self.bound {
            ReplyBound::Wait => tokio::select! {
                biased;
                () = self.gone.cancelled() => Err(Box::new(reply)),
                permit = replies.reserve() => match permit {
                    Ok(permit) => {
                        permit.send(reply);
                        Ok(())
                    }
                    Err(_) => {
                        self.leave();
                        Err(Box::new(reply))
                    }
                },
            },
            ReplyBound::Detach(bound) => match replies.try_send(reply) {
                Ok(()) => Ok(()),
                Err(mpsc::error::TrySendError::Full(reply)) => {
                    tracing::warn!(
                        terminal = self.id.get(),
                        bound,
                        "terminal stopped reading its replies; detaching it"
                    );
                    self.leave();
                    Err(Box::new(reply))
                }
                Err(mpsc::error::TrySendError::Closed(reply)) => {
                    self.leave();
                    Err(Box::new(reply))
                }
            },
        }
    }

    /// Offer a reply the terminal can do without (a progress line): dropped
    /// when its queue is full, never waited for.
    pub(crate) fn offer(&self, reply: UiReply) {
        if let Some(replies) = self.sender() {
            let _ = replies.try_send(reply);
        }
    }
}

/// Forward one terminal's requests, route its events and fold in its views
/// until it leaves, then tell the controller.
async fn pump(
    link: Arc<TerminalLink>,
    mut port: ActionController,
    router: EventRouter,
    views: Arc<Views>,
    input: mpsc::UnboundedSender<HubInput>,
    closing: CancellationToken,
) {
    views.seat(link.id);
    let foreground = Arc::new(Semaphore::new(QUEUED_FOREGROUND));
    let background = Arc::new(Semaphore::new(QUEUED_BACKGROUND));
    let forward = |request, background, permit| {
        let _ = input.send(HubInput::Request(Box::new(Incoming {
            link: link.clone(),
            request,
            background,
            permit,
        })));
    };
    let (mut requests_open, mut background_open) = (true, true);
    let (mut closing_seen, mut streams_reported) = (false, false);
    loop {
        if !requests_open && !background_open && !streams_reported {
            streams_reported = true;
            let _ = input.send(HubInput::StreamsClosed(link.id));
        }
        tokio::select! {
            biased;
            () = link.gone.cancelled() => break,
            () = closing.cancelled(), if !closing_seen => {
                closing_seen = true;
                port.requests.close();
                port.background.close();
            }
            () = port.replies.closed() => break,
            event = port.events.recv() => match event {
                Some(event) => router.route(link.id, event),
                None => break,
            },
            changed = port.views.changed() => match changed {
                Ok(()) => {
                    let view = port.views.borrow_and_update().clone();
                    views.update(link.id, view);
                }
                Err(_) => break,
            },
            (request, permit) = next_request(&foreground, &mut port.requests), if requests_open => {
                match request {
                    Some(request) => forward(request, false, permit),
                    None => requests_open = false,
                }
            }
            (request, permit) = next_request(&background, &mut port.background), if background_open => {
                match request {
                    Some(request) => forward(request, true, permit),
                    None => background_open = false,
                }
            }
        }
    }
    // Answers the terminal sent before it left (a creation it bound, a
    // session that exited) still count: a socket server hands over every
    // frame it read before dropping the endpoint, and the loop above may
    // have left on a closed reply queue before reading them.
    while let Ok(event) = port.events.try_recv() {
        router.route(link.id, event);
    }
    // Declines every wait before the routes close: a request that subscribes
    // after this sees the terminal gone and waits for nothing.
    link.leave();
    router.close_terminal(link.id);
    views.leave(link.id);
    // What the terminal asked for before it left is still its request; the
    // controller runs the accepted writes among it and drops the rest.
    while let Ok(request) = port.requests.try_recv() {
        forward(request, false, None);
    }
    let _ = input.send(HubInput::Detached(link.id));
}

/// The terminal's next request, once it has room in the controller's queue.
async fn next_request(
    room: &Arc<Semaphore>,
    requests: &mut mpsc::Receiver<UiRequest>,
) -> (Option<UiRequest>, Option<OwnedSemaphorePermit>) {
    let permit = room.clone().acquire_owned().await.ok();
    (requests.recv().await, permit)
}

/// Every attached terminal's views, folded into the one value the sources
/// follow.
pub(crate) struct Views {
    merged: watch::Sender<ViewState>,
    merge: Mutex<ViewMerge>,
}

#[derive(Default)]
struct ViewMerge {
    seats: BTreeMap<TerminalId, Seat>,
    /// Counts selection changes across terminals, so the newest one wins.
    selections: u64,
    /// The merged `perf_revision`: every terminal's bumps, added up.
    revision: u64,
}

struct Seat {
    view: ViewState,
    selected_at: u64,
}

impl Views {
    fn lock(&self) -> std::sync::MutexGuard<'_, ViewMerge> {
        self.merge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A terminal starts with the views every endpoint starts with.
    fn seat(&self, id: TerminalId) {
        self.lock().seats.insert(
            id,
            Seat {
                view: ViewState::default(),
                selected_at: 0,
            },
        );
    }

    fn update(&self, id: TerminalId, view: ViewState) {
        let mut merge = self.lock();
        let ViewMerge {
            seats,
            selections,
            revision,
        } = &mut *merge;
        let Some(seat) = seats.get_mut(&id) else {
            return;
        };
        *revision = revision.wrapping_add(view.perf_revision.wrapping_sub(seat.view.perf_revision));
        if view.selected != seat.view.selected {
            *selections += 1;
            seat.selected_at = *selections;
        }
        seat.view = view;
        self.publish(&merge);
    }

    /// A terminal that left stops counting.
    fn leave(&self, id: TerminalId) {
        let mut merge = self.lock();
        if merge.seats.remove(&id).is_some() {
            self.publish(&merge);
        }
    }

    fn publish(&self, merge: &ViewMerge) {
        let next = merged(merge);
        self.merged.send_if_modified(|current| {
            let changed = *current != next;
            if changed {
                *current = next;
            }
            changed
        });
    }
}

/// History and perf are open while any terminal has them open; a sample
/// any terminal asks for is asked for; the selection is the one a terminal
/// changed most recently, among terminals showing a row. With one terminal
/// this is that terminal's value exactly.
fn merged(merge: &ViewMerge) -> ViewState {
    let seats = || merge.seats.values().map(|seat| &seat.view);
    let perf = seats().any(|view| view.perf);
    ViewState {
        history: seats().any(|view| view.history),
        perf,
        // A terminal whose perf view is closed has no say in how it samples.
        perf_continuous: seats().any(|view| (view.perf || !perf) && view.perf_continuous),
        perf_revision: merge.revision,
        selected: merge
            .seats
            .values()
            .filter(|seat| seat.view.selected.is_some())
            .max_by_key(|seat| seat.selected_at)
            .and_then(|seat| seat.view.selected.clone()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::controller::{Controller, start};
    use wt_runtime::TaskScope;
    use wt_tui::{SessionTarget, UiAction, UiEvent, UiEventKind};

    struct Running {
        scope: TaskScope,
        controller: Controller,
        fixture: wt_app_core::test_support::CommandFixture,
    }

    impl Running {
        async fn new() -> Self {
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
            Self {
                scope,
                controller,
                fixture,
            }
        }

        fn attach(&self) -> Attached {
            self.controller
                .hub()
                .attach(AttachOptions::client())
                .expect("the controller admits terminals")
        }

        async fn finish(self) {
            self.scope.cancel();
            self.controller.shutdown().await.unwrap();
            let _ = self.scope.shutdown(Duration::from_secs(5)).await;
            self.fixture.close().await.unwrap();
        }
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

    fn enter_manager() -> UiAction {
        UiAction::Session {
            key: None,
            target: SessionTarget::Manager,
        }
    }

    fn exited() -> UiEventKind {
        UiEventKind::HandoffExited(wt_tui::HandoffExit {
            code: Some(0),
            status: "exit status: 0".into(),
            stderr: String::new(),
            term: None,
        })
    }

    async fn next_reply(actions: &mut UiActions) -> UiReply {
        tokio::time::timeout(Duration::from_secs(30), actions.replies.recv())
            .await
            .expect("the controller answers")
            .expect("the terminal is attached")
    }

    /// The reply that completes operation `id`, skipping progress lines.
    async fn answer(actions: &mut UiActions, id: u64) -> UiReply {
        loop {
            let reply = next_reply(actions).await;
            if reply.operation_id == Some(id)
                && reply.progress.is_none()
                && reply.handoff.is_none()
                && reply.creation_prepared.is_none()
            {
                return reply;
            }
        }
    }

    async fn handoff_step(actions: &mut UiActions, id: u64) -> wt_tui::HandoffStep {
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

    /// Two terminals count their requests from 1. Each hears only its own
    /// answers, under the ids and generations it sent.
    #[tokio::test]
    async fn colliding_ids_each_reach_their_own_terminal() {
        let running = Running::new().await;
        let mut a = running.attach();
        let mut b = running.attach();
        assert_ne!(a.id, b.id);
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
        let from_a = answer(&mut a.actions, 1).await;
        let from_b = answer(&mut b.actions, 1).await;
        assert_eq!(from_a.ui_generation, Some(10));
        assert_eq!(from_b.ui_generation, Some(20));
        tokio::time::sleep(Duration::from_millis(200)).await;
        for actions in [&mut a.actions, &mut b.actions] {
            while let Ok(reply) = actions.replies.try_recv() {
                assert!(reply.progress.is_some(), "a second answer: {reply:?}");
            }
        }
        running.finish().await;
    }

    /// A terminal sitting in a session holds only its own screen: another
    /// terminal enters a session and writes meanwhile, and cannot answer
    /// for the first terminal's handoff.
    #[tokio::test]
    async fn a_session_in_one_terminal_blocks_nothing_in_another() {
        let running = Running::new().await;
        let mut a = running.attach();
        let mut b = running.attach();
        a.actions
            .requests
            .send(request(5, 1, enter_manager()))
            .await
            .unwrap();
        assert!(matches!(
            handoff_step(&mut a.actions, 5).await,
            wt_tui::HandoffStep::Run(_)
        ));
        // B has no operation 5 yet: its decline is not A's.
        b.actions
            .events
            .send(UiEvent {
                operation_id: 5,
                kind: UiEventKind::HandoffDeclined,
            })
            .unwrap();
        b.actions
            .requests
            .send(request(5, 2, enter_manager()))
            .await
            .unwrap();
        assert!(matches!(
            handoff_step(&mut b.actions, 5).await,
            wt_tui::HandoffStep::Run(_)
        ));
        b.actions
            .requests
            .send(request(6, 2, fold("while-a-is-away")))
            .await
            .unwrap();
        let write = answer(&mut b.actions, 6).await;
        assert!(!write.failed, "{write:?}");
        b.actions
            .events
            .send(UiEvent {
                operation_id: 5,
                kind: exited(),
            })
            .unwrap();
        assert_eq!(
            handoff_step(&mut b.actions, 5).await,
            wt_tui::HandoffStep::End { error: None }
        );
        assert_eq!(
            answer(&mut b.actions, 5).await.message,
            "Returned from manager"
        );
        // A is still in its session: B's decline did not end it.
        while let Ok(reply) = a.actions.replies.try_recv() {
            assert!(reply.progress.is_some(), "A's handoff ended: {reply:?}");
        }
        a.actions
            .events
            .send(UiEvent {
                operation_id: 5,
                kind: exited(),
            })
            .unwrap();
        assert_eq!(
            handoff_step(&mut a.actions, 5).await,
            wt_tui::HandoffStep::End { error: None }
        );
        assert_eq!(
            answer(&mut a.actions, 5).await.message,
            "Returned from manager"
        );
        running.finish().await;
    }

    /// A terminal that leaves: its queued session entry is cancelled before
    /// it starts, its handoff stops waiting, and the write it was owed still
    /// runs, with its failure on the attention feed.
    #[tokio::test]
    async fn a_departed_terminal_s_reads_stop_and_its_writes_finish() {
        let (logging, output) = crate::controller::tests::capture_logs();
        let running = Running::new().await;
        let mut a = running.attach();
        let terminal = a.id.get();
        let (session, queued) = (CancellationToken::new(), CancellationToken::new());
        a.actions
            .requests
            .send(UiRequest {
                cancellation: Some(session.clone()),
                ..request(1, 1, enter_manager())
            })
            .await
            .unwrap();
        assert!(matches!(
            handoff_step(&mut a.actions, 1).await,
            wt_tui::HandoffStep::Run(_)
        ));
        // Both wait for A's session: a second entry, and a session write on
        // the same slots that fails once it runs.
        a.actions
            .requests
            .send(UiRequest {
                cancellation: Some(queued.clone()),
                ..request(2, 1, enter_manager())
            })
            .await
            .unwrap();
        a.actions
            .requests
            .send(request(
                3,
                1,
                UiAction::SetSessionHarness {
                    key: None,
                    target: SessionTarget::Shell,
                    harness: wt_core::HarnessId::Codex,
                },
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!session.is_cancelled() && !queued.is_cancelled());
        drop(a);
        // Another terminal still gets answers once A has left.
        let mut b = running.attach();
        b.actions
            .requests
            .send(request(1, 1, fold("after")))
            .await
            .unwrap();
        answer(&mut b.actions, 1).await;
        let attention = || {
            let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
            logs.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find(|record| {
                    record["fields"]["event_channel"] == "attention"
                        && record["fields"]["terminal"] == terminal
                        && record["fields"]["operation_id"] == 3
                })
        };
        let failure = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(record) = attention() {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the accepted write ran after its terminal left and its failure was reported");
        assert_eq!(failure["fields"]["message"], "action failed", "{failure}");
        assert!(queued.is_cancelled(), "the queued entry was not cancelled");
        assert!(
            session.is_cancelled(),
            "the running entry was not cancelled"
        );
        running.finish().await;
        drop(logging);
    }

    /// The "controller request" record for `terminal`'s operation `id`.
    async fn request_record(
        output: &Arc<Mutex<Vec<u8>>>,
        terminal: u64,
        id: u64,
    ) -> serde_json::Value {
        let find = || {
            let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
            logs.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find(|record| {
                    record["fields"]["message"] == "controller request"
                        && record["fields"]["terminal"] == terminal
                        && record["fields"]["operation_id"] == id
                })
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(record) = find() {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the request was logged")
    }

    /// What a terminal sent just before it left still reaches the request
    /// it answers: a socket server hands over every frame it read, then
    /// drops the endpoint at once.
    #[tokio::test]
    async fn an_answer_sent_just_before_leaving_is_heard() {
        let (logging, output) = crate::controller::tests::capture_logs();
        let running = Running::new().await;
        let mut a = running.attach();
        let terminal = a.id.get();
        a.actions
            .requests
            .send(request(1, 1, enter_manager()))
            .await
            .unwrap();
        assert!(matches!(
            handoff_step(&mut a.actions, 1).await,
            wt_tui::HandoffStep::Run(_)
        ));
        a.actions
            .events
            .send(UiEvent {
                operation_id: 1,
                kind: UiEventKind::HandoffExited(wt_tui::HandoffExit {
                    code: Some(1),
                    status: "exit status: 1".into(),
                    stderr: "lost".into(),
                    term: None,
                }),
            })
            .unwrap();
        drop(a);
        // Unheard, the session would end as if the terminal had only left.
        let record = request_record(&output, terminal, 1).await;
        assert_eq!(record["fields"]["outcome"], "failed", "{record}");
        running.finish().await;
        drop(logging);
    }

    /// A request waiting for its terminal's own screen does not run after
    /// that terminal left, even one that cannot be cancelled.
    #[tokio::test]
    async fn what_waits_for_a_departed_terminal_s_screen_never_runs() {
        let (logging, output) = crate::controller::tests::capture_logs();
        let running = Running::new().await;
        let mut a = running.attach();
        let terminal = a.id.get();
        a.actions
            .requests
            .send(request(1, 1, enter_manager()))
            .await
            .unwrap();
        assert!(matches!(
            handoff_step(&mut a.actions, 1).await,
            wt_tui::HandoffStep::Run(_)
        ));
        let investigate = UiAction::PerfInvestigate {
            report: vec!["slow".into()],
        };
        assert!(!investigate.is_cancellable());
        a.actions
            .requests
            .send(request(2, 1, investigate))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(a);
        let record = request_record(&output, terminal, 2).await;
        assert_eq!(record["fields"]["outcome"], "cancelled", "{record}");
        assert_eq!(record["fields"]["run_ms"], 0, "{record}");
        running.finish().await;
        drop(logging);
    }

    /// A shutdown drops what has not started (here a second session entry
    /// queued behind the first) and says so to the terminal that asked, so a
    /// board of the wt service does not report it as possibly run.
    #[tokio::test]
    async fn a_shutdown_answers_what_it_drops_unstarted() {
        let running = Running::new().await;
        let mut a = running.attach();
        a.actions
            .requests
            .send(request(1, 1, enter_manager()))
            .await
            .unwrap();
        assert!(matches!(
            handoff_step(&mut a.actions, 1).await,
            wt_tui::HandoffStep::Run(_)
        ));
        a.actions
            .requests
            .send(request(2, 1, enter_manager()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let Running {
            scope,
            controller,
            fixture,
        } = running;
        scope.cancel();
        let shutdown = tokio::spawn(controller.shutdown());
        let dropped = answer(&mut a.actions, 2).await;
        assert!(!dropped.failed, "{dropped:?}");
        assert_eq!(dropped.outcome, Some(wt_tui::ReplyOutcome::NoChange));
        assert_eq!(dropped.message, "Not started: wt is shutting down");
        drop(a);
        shutdown.await.unwrap().unwrap();
        let _ = scope.shutdown(Duration::from_secs(5)).await;
        fixture.close().await.unwrap();
    }

    /// The controller outlives its last terminal and serves the next.
    #[tokio::test]
    async fn a_terminal_attaches_after_the_last_one_left() {
        let running = Running::new().await;
        let mut first = running.attach();
        first
            .actions
            .requests
            .send(request(1, 1, fold("first")))
            .await
            .unwrap();
        answer(&mut first.actions, 1).await;
        drop(first);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut next = running.attach();
        next.actions
            .requests
            .send(request(1, 1, fold("next")))
            .await
            .unwrap();
        assert!(!answer(&mut next.actions, 1).await.failed);
        running.finish().await;
    }

    /// A terminal that stops reading is detached at its bound; the other
    /// keeps getting answers, and the stuck one sees its replies end.
    #[tokio::test]
    async fn a_stalled_terminal_does_not_hold_up_another() {
        let running = Running::new().await;
        let mut stuck = running
            .controller
            .hub()
            .attach(AttachOptions {
                replies: ReplyBound::Detach(2),
                report_to_stderr: false,
            })
            .unwrap();
        let mut live = running.attach();
        for id in 1..=6 {
            stuck
                .actions
                .requests
                .send(request(id, 1, fold(&format!("stuck-{id}"))))
                .await
                .unwrap();
        }
        for id in 1..=6 {
            live.actions
                .requests
                .send(request(id, 1, fold(&format!("live-{id}"))))
                .await
                .unwrap();
            assert!(!answer(&mut live.actions, id).await.failed);
        }
        let mut heard = 0;
        while let Some(reply) =
            tokio::time::timeout(Duration::from_secs(30), stuck.actions.replies.recv())
                .await
                .expect("a detached terminal's replies end")
        {
            if reply.progress.is_none() {
                heard += 1;
            }
        }
        assert!(heard <= 2, "{heard} replies past a bound of 2");
        running.finish().await;
    }

    #[tokio::test]
    async fn no_terminal_attaches_once_shutdown_begins() {
        let running = Running::new().await;
        running.scope.cancel();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            running
                .controller
                .hub()
                .attach(AttachOptions::client())
                .is_none()
        );
        running.finish().await;
    }

    fn row(key: &str, input: u64) -> wt_tui::SelectedRow {
        wt_tui::SelectedRow {
            host: None,
            key: key.into(),
            slug: key.into(),
            input,
        }
    }

    #[test]
    fn views_merge_across_terminals_and_one_terminal_is_itself() {
        let (hub, port) = TerminalHub::new();
        let views = &hub.views;
        let merged = || port.views.borrow().clone();
        let (a, b) = (TerminalId(1), TerminalId(2));
        views.seat(a);
        let alone = ViewState {
            history: true,
            perf: false,
            perf_continuous: true,
            perf_revision: 3,
            selected: Some(row("one", 4)),
        };
        views.update(a, alone.clone());
        assert_eq!(merged(), alone, "one terminal's views are its own");

        views.seat(b);
        views.update(
            b,
            ViewState {
                perf: true,
                perf_continuous: false,
                perf_revision: 1,
                selected: Some(row("two", 1)),
                ..ViewState::default()
            },
        );
        let both = merged();
        assert!(both.history && both.perf);
        // Only the terminal showing perf says how it samples.
        assert!(!both.perf_continuous);
        assert_eq!(both.perf_revision, 4, "B's bump is a bump");
        assert_eq!(both.selected, Some(row("two", 1)), "B selected last");

        // A moves: its selection is now the newest.
        views.update(
            a,
            ViewState {
                selected: Some(row("three", 5)),
                ..alone.clone()
            },
        );
        assert_eq!(merged().selected, Some(row("three", 5)));
        // A selects nothing (it entered a session): B's selection counts.
        views.update(
            a,
            ViewState {
                selected: None,
                perf_revision: 4,
                ..alone.clone()
            },
        );
        assert_eq!(merged().selected, Some(row("two", 1)));
        assert_eq!(merged().perf_revision, 5);

        // B leaves: it stops counting, and nothing reads as a new sample.
        views.leave(b);
        let after = merged();
        assert!(!after.perf);
        assert_eq!(after.selected, None);
        assert_eq!(after.perf_revision, 5);
        assert!(after.history);
    }
}
