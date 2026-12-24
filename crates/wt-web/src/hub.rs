//! One view of the manager for every open page: its conversation, what it is
//! doing, and how far each message from a phone has come. Files are read only
//! while a page is open or a message is on its way.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use wt_app_core::{context::AppContext, harness::AppHarness};
use wt_board::{Board, SessionTarget};
use wt_core::session_state::{Activity, AskKind, Pending, WorkKind};
use wt_harness::{
    SlotConversation,
    claude_conversation::{Conversation, Follower, Item, Polled, PromptEvidence, SentPrompt},
};
use wt_runtime::SourceHandle;
use wt_store::{WebMessage, WebMessageState as State};

const LOOK: Duration = Duration::from_millis(250);
/// How often the slot's process and conversation are looked up again.
const LOCATE: Duration = Duration::from_secs(1);
/// `wt web revoke` and other processes write the table too.
const MESSAGES_REREAD: Duration = Duration::from_secs(2);
/// How long a session must have been at rest, with a message handed over
/// and not in its conversation, before that message reads as uncertain.
/// A turn starts within a second or two of a prompt.
const SETTLE: Duration = Duration::from_secs(30);
/// How long after a prompt left the queue unread it counts as taken out, in
/// ms: the record of its entering can follow in the next line.
const REMOVED_SHOWS: i64 = 5_000;
/// How long a message whose hand-over a dead process began may take to show.
const ORPHAN_GRACE: Duration = Duration::from_secs(20);

/// What the manager is doing, in the page's terms.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub state: SessionWord,
    /// What it asks, or the error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    /// Share of the context window in use, percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<u64>,
    /// Background tasks that will start a turn when they end.
    pub background: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionWord {
    #[default]
    Unknown,
    Starting,
    Working,
    Compacting,
    Asking,
    Idle,
    Failed,
    /// No live process; a message starts one.
    Stopped,
    /// Not on Claude Code: nothing can be shown or sent.
    Unsupported,
}

impl SessionWord {
    /// No turn is running that could still take a queued message.
    fn at_rest(self) -> bool {
        matches!(self, Self::Idle | Self::Failed | Self::Stopped)
    }
}

/// What the page shows. Replaced as a whole on every change.
#[derive(Clone, Debug, Default)]
pub struct View {
    /// Changes when the items held before no longer say anything: another
    /// conversation, or another wt process.
    pub epoch: String,
    pub rev: u64,
    pub items: Vec<Arc<Item>>,
    pub truncated: bool,
    pub session: Session,
    pub messages: Arc<Vec<WebMessage>>,
    /// The conversation item each message became, by item.
    pub marks: Arc<Marks>,
}

pub struct Hub {
    pub context: AppContext,
    board: SourceHandle<Board>,
    harness: AppHarness,
    /// `None` until the first look is done.
    view: watch::Sender<Option<Arc<View>>>,
    viewers: AtomicUsize,
    pub accepted: Notify,
    look: Notify,
    /// The message this process is handing over now. Set before its row
    /// says `delivering`, so no look takes it for a dead process's.
    in_flight: Mutex<InFlight>,
    process: String,
}

#[derive(Clone, Default, PartialEq, Eq)]
enum InFlight {
    #[default]
    None,
    Beginning,
    Message(String),
}

/// Keeps the files read while a page is open.
pub struct Viewer(Arc<Hub>);

impl Drop for Viewer {
    fn drop(&mut self) {
        self.0.viewers.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Hub {
    #[allow(
        clippy::disallowed_methods,
        reason = "one conversation for this process's own phone streams; no board shows it"
    )]
    pub fn new(context: AppContext, board: SourceHandle<Board>) -> Self {
        Self {
            harness: AppHarness::new(&context),
            context,
            board,
            view: watch::channel(None).0,
            viewers: AtomicUsize::new(0),
            accepted: Notify::new(),
            look: Notify::new(),
            in_flight: Mutex::default(),
            process: crate::auth::new_token().unwrap_or_default()[..16].to_owned(),
        }
    }

    pub fn open(self: &Arc<Self>) -> (Viewer, watch::Receiver<Option<Arc<View>>>) {
        if self.viewers.fetch_add(1, Ordering::AcqRel) == 0 {
            // Nothing was read since the last page closed.
            self.view.send_replace(None);
        }
        self.look.notify_one();
        (Viewer(self.clone()), self.view.subscribe())
    }

    pub fn view(&self) -> Option<Arc<View>> {
        self.view.borrow().clone()
    }

    pub fn messages_changed(&self) {
        self.look.notify_one();
    }

    fn flight(&self) -> std::sync::MutexGuard<'_, InFlight> {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn begin_delivery(&self) -> anyhow::Result<Option<WebMessage>> {
        *self.flight() = InFlight::Beginning;
        let begun = self
            .context
            .database
            .call(|store| Ok(store.web_begin_delivery()?))
            .await;
        *self.flight() = match &begun {
            Ok(Some(message)) => InFlight::Message(message.id.clone()),
            _ => InFlight::None,
        };
        begun
    }

    pub fn end_delivery(&self) {
        *self.flight() = InFlight::None;
    }

    fn session(&self) -> Session {
        session(self.board.snapshot().data().map(AsRef::as_ref))
    }

    /// Why the manager cannot take a message now.
    pub fn holds_messages(&self) -> Option<&'static str> {
        match self.session().state {
            SessionWord::Asking => Some("The manager is waiting for an answer in its terminal"),
            SessionWord::Unsupported => Some("The manager does not run on Claude Code"),
            _ => None,
        }
    }

    pub async fn watch(self: Arc<Self>, token: CancellationToken) {
        let mut board = self.board.subscribe();
        let mut watcher = Watcher::new(&self);
        loop {
            if let Err(error) = watcher.look().await {
                tracing::warn!(error = %format!("{error:#}"), "cannot read the manager's conversation");
            }
            let active = self.viewers.load(Ordering::Acquire) > 0 || watcher.on_its_way();
            tokio::select! {
                biased;
                () = token.cancelled() => return,
                () = self.look.notified() => watcher.messages_read = None,
                _ = board.changed(), if active => {}
                () = tokio::time::sleep(LOOK), if active => {}
            }
        }
    }
}

struct Watcher<'a> {
    hub: &'a Hub,
    follower: Option<Follower>,
    slot: Option<SlotConversation>,
    located: Option<Instant>,
    /// How many times what was read before became void.
    resets: u64,
    messages: Arc<Vec<WebMessage>>,
    marks: Arc<Marks>,
    messages_read: Option<Instant>,
    /// Since when the session has been at rest.
    rest: Option<Instant>,
    started: Instant,
}

impl<'a> Watcher<'a> {
    fn new(hub: &'a Hub) -> Self {
        Self {
            hub,
            follower: None,
            slot: None,
            located: None,
            resets: 0,
            messages: Arc::default(),
            marks: Arc::default(),
            messages_read: None,
            rest: None,
            started: Instant::now(),
        }
    }

    /// A message was handed over and has not shown where it ended.
    fn on_its_way(&self) -> bool {
        self.messages.iter().any(|message| {
            matches!(
                message.state,
                State::Delivering | State::Submitted | State::Queued
            )
        })
    }

    async fn look(&mut self) -> anyhow::Result<()> {
        let session = self.hub.session();
        if session.state.at_rest() {
            self.rest.get_or_insert_with(Instant::now);
        } else {
            self.rest = None;
        }
        let moved = self.read_conversation().await?;
        let due = |at: Option<Instant>, every| at.is_none_or(|at| at.elapsed() >= every);
        if moved || due(self.messages_read, MESSAGES_REREAD) {
            self.read_messages().await?;
        }
        let conversation = self.follower.as_ref().map(Follower::conversation);
        let view = View {
            epoch: format!("{}-{}", self.hub.process, self.resets),
            rev: conversation.map_or(0, |conversation| conversation.rev()),
            items: Vec::new(),
            truncated: conversation.is_some_and(|conversation| conversation.truncated()),
            session,
            messages: self.messages.clone(),
            marks: self.marks.clone(),
        };
        self.hub.view.send_if_modified(|shown| {
            let same = shown.as_ref().is_some_and(|shown| {
                shown.epoch == view.epoch
                    && shown.rev == view.rev
                    && shown.session == view.session
                    && shown.messages == view.messages
                    && shown.marks == view.marks
            });
            if !same {
                *shown = Some(Arc::new(View {
                    items: conversation
                        .map(|conversation| conversation.items().cloned().collect())
                        .unwrap_or_default(),
                    ..view
                }));
            }
            !same
        });
        Ok(())
    }

    /// Whether anything was appended or replaced.
    async fn read_conversation(&mut self) -> anyhow::Result<bool> {
        if self.located.is_none_or(|at| at.elapsed() >= LOCATE) {
            self.located = Some(Instant::now());
            if let Some(manager) = self.hub.harness.slot_agent(SessionTarget::Manager) {
                // Two processes in one slot is an error a send reports; what
                // was shown stays until it clears.
                let slot = self
                    .hub
                    .harness
                    .claude_conversation(&manager, &self.hub.context)
                    .await?;
                let path = slot.transcript.as_deref();
                if path != self.follower.as_ref().map(Follower::path) {
                    self.follower = path.map(Follower::new);
                    self.resets += 1;
                }
                self.slot = Some(slot);
            }
        }
        let Some(mut follower) = self.follower.take() else {
            return Ok(false);
        };
        let (follower, polled) = tokio::task::spawn_blocking(move || {
            let polled = follower.poll();
            (follower, polled)
        })
        .await?;
        self.follower = Some(follower);
        let polled = polled?;
        if polled == Polled::Reset {
            self.resets += 1;
        }
        Ok(polled != Polled::Same)
    }

    async fn read_messages(&mut self) -> anyhow::Result<()> {
        let read = || {
            self.hub
                .context
                .database
                .call(|store| Ok(store.web_messages()?))
        };
        let mut messages = read().await?;
        self.messages_read = Some(Instant::now());
        let facts = Facts {
            now_ms: wt_app_core::feeds::epoch_ms() as i64,
            process_started: self
                .slot
                .as_ref()
                .and_then(|slot| slot.process.as_ref())
                .map(|process| process.started_at),
            resting: self.rest.is_some_and(|since| since.elapsed() >= SETTLE),
            in_flight: self.hub.flight().clone(),
            orphans_due: self.started.elapsed() >= ORPHAN_GRACE,
        };
        let conversation = self.follower.as_ref().map(Follower::conversation);
        let (moves, marks) = settle(&messages, conversation, &facts);
        if !moves.is_empty() {
            self.hub
                .context
                .database
                .call(move |store| {
                    for step in moves {
                        store.web_advance(&step.id, &[step.from], step.to, step.detail)?;
                    }
                    Ok(())
                })
                .await?;
            messages = read().await?;
        }
        if *self.messages != messages {
            self.messages = Arc::new(messages);
        }
        if *self.marks != marks {
            self.marks = Arc::new(marks);
        }
        Ok(())
    }
}

/// What a message's next state rests on, beside the transcript.
struct Facts {
    now_ms: i64,
    /// When the slot's live process started; `None` without one.
    process_started: Option<i64>,
    /// The session has been at rest for [`SETTLE`].
    resting: bool,
    /// The message this process is handing over, if any.
    in_flight: InFlight,
    /// A hand-over by an earlier process had its time to show.
    orphans_due: bool,
}

/// The messages each conversation item is: more than one when Claude Code
/// joined what was queued into one prompt.
type Marks = BTreeMap<String, Vec<String>>;

struct Move {
    id: String,
    from: State,
    to: State,
    detail: Option<&'static str>,
}

/// Where the transcript says each message is, and the conversation item each
/// one became.
fn settle(
    messages: &[WebMessage],
    conversation: Option<&Conversation>,
    facts: &Facts,
) -> (Vec<Move>, Marks) {
    let mut moves = Vec::new();
    let mut marks: Marks = BTreeMap::new();
    let mut sent: Vec<_> = messages
        .iter()
        .filter(|message| !matches!(message.state, State::Accepted | State::Cancelled))
        .filter_map(|message| Some((message, message.started_at?)))
        .collect();
    // Records are claimed in this order. One given up on claims last: the
    // same words sent again after it are what a new record shows.
    sent.sort_by_key(|(message, _)| {
        (
            matches!(message.state, State::Uncertain | State::Dismissed),
            message.seq,
        )
    });
    let prompts: Vec<_> = sent
        .iter()
        .map(|(message, started)| SentPrompt {
            text: &message.text,
            since_ms: *started,
            // The same words sent later are not this one's.
            until_ms: (message.state == State::Entered).then_some(message.updated_at),
        })
        .collect();
    let evidence = conversation.map_or_else(
        || vec![PromptEvidence::None; sent.len()],
        |conversation| conversation.evidence(&prompts),
    );
    for ((message, _), evidence) in sent.iter().zip(evidence) {
        if let PromptEvidence::Entered { item } = &evidence {
            marks
                .entry(item.clone())
                .or_default()
                .push(message.id.clone());
        }
        let Some((to, detail)) = next(message, &evidence, facts) else {
            continue;
        };
        if to != message.state {
            moves.push(Move {
                id: message.id.clone(),
                from: message.state,
                to,
                detail,
            });
        }
    }
    (moves, marks)
}

fn next(
    message: &WebMessage,
    evidence: &PromptEvidence,
    facts: &Facts,
) -> Option<(State, Option<&'static str>)> {
    if message.state == State::Dismissed {
        return None;
    }
    // Claude Code keeps its queue in memory: only the process that queued a
    // prompt still has it.
    let queued = match (evidence, facts.process_started) {
        (PromptEvidence::Entered { .. }, _) => return Some((State::Entered, None)),
        (PromptEvidence::Queued { at }, Some(started)) if started > *at => {
            return Some((
                State::Uncertain,
                Some("The session restarted while this was queued"),
            ));
        }
        (PromptEvidence::Queued { .. }, Some(_)) => true,
        _ => false,
    };
    let old = |state_ms| facts.now_ms - state_ms >= SETTLE.as_millis() as i64;
    match message.state {
        State::Delivering => {
            let ours = match &facts.in_flight {
                InFlight::None => false,
                InFlight::Beginning => true,
                InFlight::Message(id) => *id == message.id,
            };
            if queued {
                Some((State::Queued, None))
            } else if !ours && facts.orphans_due {
                Some((
                    State::Uncertain,
                    Some("wt stopped while it was sending this"),
                ))
            } else {
                None
            }
        }
        State::Submitted | State::Queued if matches!(evidence, PromptEvidence::Removed { at } if facts.now_ms - at >= REMOVED_SHOWS) => {
            Some((
                State::Uncertain,
                Some("It was taken out of the queue before it was read"),
            ))
        }
        State::Submitted | State::Queued if facts.resting && old(message.updated_at) => Some((
            State::Uncertain,
            Some(match evidence {
                PromptEvidence::Queued { .. } if facts.process_started.is_none() => {
                    "The session stopped while this was queued"
                }
                _ => "It was handed over, but the conversation does not show it",
            }),
        )),
        State::Submitted => queued.then_some((State::Queued, None)),
        State::Uncertain if !facts.resting => queued.then_some((State::Queued, None)),
        _ => None,
    }
}

fn session(board: Option<&Board>) -> Session {
    let Some(board) = board else {
        return Session::default();
    };
    let sessions = board
        .slot_sessions
        .get("manager")
        .map(Vec::as_slice)
        .unwrap_or_default();
    let Some(view) = sessions
        .iter()
        .find(|session| session.live)
        .or_else(|| sessions.first())
    else {
        return Session {
            state: SessionWord::Stopped,
            ..Session::default()
        };
    };
    if view.live && !view.harness.eq_ignore_ascii_case("claude") {
        return Session {
            state: SessionWord::Unsupported,
            ..Session::default()
        };
    }
    let state = view.session();
    let (word, detail) = match &state.activity {
        Activity::Starting => (SessionWord::Starting, None),
        Activity::Working {
            work: WorkKind::Compacting,
        } => (SessionWord::Compacting, None),
        Activity::Working { .. } => (SessionWord::Working, None),
        Activity::AwaitingUser { ask } => (
            SessionWord::Asking,
            Some(match ask {
                AskKind::Permission { .. } => "your approval",
                AskKind::Question => "your answer",
                AskKind::Plan => "your approval of a plan",
                AskKind::Dialog => "an answer to a prompt",
            }),
        ),
        Activity::Finished => (SessionWord::Idle, None),
        Activity::Errored { error } => (
            SessionWord::Failed,
            Some(match error {
                wt_core::session_state::ErrorKind::RateLimit => "Usage limit reached",
                wt_core::session_state::ErrorKind::Authentication => "Claude needs a login",
                wt_core::session_state::ErrorKind::Billing => "Billing problem",
                wt_core::session_state::ErrorKind::Server => "Claude's API failed",
                _ => "The last turn failed",
            }),
        ),
        Activity::Unknown { .. } => (SessionWord::Unknown, None),
        Activity::Exited { .. } => (SessionWord::Stopped, None),
    };
    Session {
        state: word,
        detail,
        since: state.as_of,
        context: view.context_percent,
        window: view.context_window,
        background: match &state.pending {
            Pending::Known(work) => work.running(),
            Pending::Unknown { .. } => 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SENT_AT: i64 = 1_800_000_000_000;

    fn message(state: State) -> WebMessage {
        WebMessage {
            seq: 1,
            id: "m".into(),
            device: "d".into(),
            text: "go on".into(),
            steer: false,
            state,
            detail: None,
            accepted_at: SENT_AT,
            started_at: Some(SENT_AT),
            updated_at: SENT_AT,
        }
    }

    fn facts() -> Facts {
        Facts {
            now_ms: SENT_AT + 60_000,
            process_started: Some(SENT_AT - 1000),
            resting: false,
            in_flight: InFlight::None,
            orphans_due: false,
        }
    }

    fn queued() -> Conversation {
        let mut read = Conversation::default();
        read.line(
            &json!({"type": "queue-operation", "operation": "enqueue", "content": "go on",
                "timestamp": "2027-01-15T08:00:01.000Z"})
            .to_string(),
        );
        read
    }

    fn entered() -> Conversation {
        let mut read = Conversation::default();
        read.line(
            &json!({"type": "user", "uuid": "i", "timestamp": "2027-01-15T08:00:01.000Z",
                "message": {"content": "go on"}})
            .to_string(),
        );
        read
    }

    fn after(state: State, read: &Conversation, facts: &Facts) -> State {
        let (moves, _) = settle(&[message(state)], Some(read), facts);
        moves.first().map_or(state, |step| step.to)
    }

    #[test]
    fn a_message_waits_as_long_as_its_turn_runs() {
        let nothing = Conversation::default();
        assert_eq!(
            after(State::Submitted, &nothing, &facts()),
            State::Submitted
        );
        assert_eq!(after(State::Submitted, &queued(), &facts()), State::Queued);
        assert_eq!(after(State::Queued, &queued(), &facts()), State::Queued);
        let resting = Facts {
            resting: true,
            ..facts()
        };
        assert_eq!(
            after(State::Submitted, &nothing, &resting),
            State::Uncertain
        );
        assert_eq!(after(State::Queued, &queued(), &resting), State::Uncertain);
        // Just handed over: the turn it starts has not shown yet.
        let just_now = Facts {
            now_ms: SENT_AT + 1000,
            ..resting
        };
        assert_eq!(
            after(State::Submitted, &nothing, &just_now),
            State::Submitted
        );
    }

    #[test]
    fn a_message_that_entered_leaves_the_same_words_to_the_next_one() {
        // The first one's record is gone: /clear began a new conversation.
        let next = WebMessage {
            seq: 2,
            id: "next".into(),
            ..message(State::Submitted)
        };
        let before = WebMessage {
            started_at: Some(SENT_AT - 9000),
            updated_at: SENT_AT - 8000,
            ..message(State::Entered)
        };
        let (moves, marks) = settle(&[before, next], Some(&entered()), &facts());
        assert_eq!((moves.len(), moves[0].id.as_str()), (1, "next"));
        assert_eq!(marks.get("i"), Some(&vec!["next".to_owned()]));
    }

    #[test]
    fn a_message_taken_out_of_the_queue_says_so_while_the_turn_runs() {
        let mut read = queued();
        read.line(
            &json!({"type": "queue-operation", "operation": "remove", "content": "go on",
                "timestamp": "2027-01-15T08:00:02.000Z"})
            .to_string(),
        );
        assert_eq!(after(State::Queued, &read, &facts()), State::Uncertain);
    }

    #[test]
    fn a_queue_dies_with_its_process() {
        let restarted = Facts {
            process_started: Some(SENT_AT + 5000),
            ..facts()
        };
        assert_eq!(
            after(State::Queued, &queued(), &restarted),
            State::Uncertain
        );
        assert_eq!(
            after(State::Uncertain, &queued(), &restarted),
            State::Uncertain
        );
        // Between the two processes there is none, and nothing has it.
        let gone = Facts {
            process_started: None,
            ..facts()
        };
        assert_eq!(after(State::Uncertain, &queued(), &gone), State::Uncertain);
    }

    #[test]
    fn only_a_dead_process_leaves_a_hand_over_uncertain() {
        let nothing = Conversation::default();
        let due = Facts {
            orphans_due: true,
            ..facts()
        };
        assert_eq!(
            after(State::Delivering, &nothing, &facts()),
            State::Delivering
        );
        assert_eq!(after(State::Delivering, &nothing, &due), State::Uncertain);
        let ours = Facts {
            in_flight: InFlight::Message("m".into()),
            ..due
        };
        assert_eq!(after(State::Delivering, &nothing, &ours), State::Delivering);
    }

    #[test]
    fn the_transcript_settles_even_an_uncertain_message() {
        for state in [
            State::Delivering,
            State::Submitted,
            State::Queued,
            State::Uncertain,
        ] {
            assert_eq!(after(state, &entered(), &facts()), State::Entered);
        }
        // Given up on and sent again: the one record is the second one's.
        let again = WebMessage {
            seq: 2,
            id: "again".into(),
            ..message(State::Submitted)
        };
        let (moves, marks) = settle(
            &[message(State::Dismissed), again],
            Some(&entered()),
            &facts(),
        );
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].id, "again");
        assert_eq!(marks.get("i"), Some(&vec!["again".to_owned()]));
    }
}
