//! One board over several repositories. Each repository has its own wt
//! service, and a terminal attached to several shows their boards as one
//! (`wt_board::repos::merge`) and sends each request to the service that
//! owns what it names. A row of another repository carries that repository
//! as its host, so the routing is the one a host-qualified key always had
//! (`wt_app_core::host_routing`). Nothing here writes: every request is
//! carried out, and every witness checked, by the owning service.

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Result, bail};
use tokio::sync::mpsc;
use wt_board::{
    ActionController, Board, ReorderStep, Seen, UiAction, UiActions, UiEvent, UiReply, UiRequest,
    ViewState,
    repos::{self, RepoBoard},
};
use wt_core::{WorktreeRef, parse_worktree_ledger_key, remote_worktree_ledger_key};
use wt_runtime::{SourceHandle, SourceState, TaskScope, derived_channel};

use crate::terminal_client::Connected;

/// A repository's name in the configuration and the connection to its
/// service.
pub struct Repository {
    pub name: String,
    pub connected: Connected,
}

/// Another listed repository: its board and where its requests go, whether
/// its service answers yet ([`Peer::late`]) or not.
pub struct Peer {
    pub name: String,
    pub board: SourceHandle<Board>,
    pub actions: UiActions,
}

/// One try at reaching a repository's service.
pub type Attempt = Pin<Box<dyn Future<Output = Result<Connected>> + Send>>;

/// The first wait before trying a repository's service again, doubled
/// after each failure up to [`RETRY_MOST`].
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MOST: Duration = Duration::from_secs(60);

const LATE_REASON: &str = "a relay of another repository's board; that repository's service restores and persists what may be cached";

impl Peer {
    pub fn connected(name: String, connected: Connected) -> Self {
        Self {
            name,
            board: connected.board,
            actions: connected.actions,
        }
    }

    /// A repository whose service did not answer when the board opened.
    /// The board names it with `why` and refuses what is asked of it, while
    /// `retry` is tried again until it connects; from then on it is a
    /// repository like the others.
    pub fn late(
        scope: &TaskScope,
        name: String,
        why: String,
        retry: impl Fn() -> Attempt + Send + 'static,
    ) -> Self {
        let (board, mut publisher) =
            wt_runtime::relay_channel(scope, "repository-board", LATE_REASON);
        let (actions, controller) = wt_board::action_channel();
        let stop = scope.token();
        let repository = name.clone();
        scope.spawn(async move {
            let snapshots = publisher.snapshots();
            let ActionController {
                mut requests,
                mut background,
                mut views,
                replies,
                mut events,
            } = controller;
            let refuse = |request: UiRequest, why: &str| UiReply {
                operation_id: Some(request.id),
                ui_generation: Some(request.generation),
                ..UiReply::failure(format!("{why}; wt keeps trying"))
            };
            let mut why = why;
            snapshots.fail(why.clone());
            let mut wait = RETRY_FIRST;
            let mut attempt: Option<Attempt> = None;
            let mut sleep = Box::pin(tokio::time::sleep(wait));
            let connected = loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = &mut sleep, if attempt.is_none() => attempt = Some(retry()),
                    result = running(&mut attempt) => {
                        attempt = None;
                        match result {
                            Ok(connected) => break connected,
                            Err(error) => {
                                why = format!("{error:#}");
                                snapshots.fail(why.clone());
                                wait = (wait * 2).min(RETRY_MOST);
                                sleep = Box::pin(tokio::time::sleep(wait));
                            }
                        }
                    }
                    request = requests.recv() => match request {
                        Some(request) => { let _ = replies.send(refuse(request, &why)).await; }
                        None => return,
                    },
                    request = background.recv() => match request {
                        Some(request) => { let _ = replies.send(refuse(request, &why)).await; }
                        None => return,
                    },
                    asked = publisher.requested() => {
                        if asked.is_none() { return; }
                        publisher.take_demand();
                    }
                    event = events.recv() => if event.is_none() { return },
                }
            };
            tracing::info!(%repository, "a listed repository joined the board");
            let UiActions {
                requests: to_requests,
                background: to_background,
                views: to_views,
                replies: mut from_replies,
                events: to_events,
                clock: _,
            } = connected.actions;
            let theirs = connected.board;
            let mut updates = theirs.subscribe();
            updates.mark_changed();
            to_views.send_replace(views.borrow_and_update().clone());
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    changed = updates.changed() => {
                        if changed.is_err() { return; }
                        let snapshot = updates.borrow_and_update().clone();
                        snapshots.publish(
                            snapshot.data().cloned(),
                            snapshot.state().clone(),
                            snapshot.domains().clone(),
                        );
                    }
                    asked = publisher.requested() => {
                        if asked.is_none() { return; }
                        theirs.forward(&publisher.take_demand());
                    }
                    request = requests.recv() => match request {
                        Some(request) => { let _ = to_requests.send(request).await; }
                        None => return,
                    },
                    request = background.recv() => match request {
                        Some(request) => { let _ = to_background.send(request).await; }
                        None => return,
                    },
                    changed = views.changed() => {
                        if changed.is_err() { return; }
                        to_views.send_replace(views.borrow_and_update().clone());
                    }
                    event = events.recv() => match event {
                        Some(event) => { let _ = to_events.send(event); }
                        None => return,
                    },
                    reply = from_replies.recv() => match reply {
                        Some(reply) => { let _ = replies.send(reply).await; }
                        None => return,
                    },
                }
            }
        });
        Self {
            name,
            board,
            actions,
        }
    }
}

/// The attempt under way, or never when there is none.
async fn running(attempt: &mut Option<Attempt>) -> Result<Connected> {
    match attempt {
        Some(attempt) => attempt.await,
        None => std::future::pending().await,
    }
}

/// The primary repository's connection, showing `others` on the same board.
/// The service lifecycle a board follows (relaunch, loss) is the primary's.
pub fn join(scope: &TaskScope, primary: Repository, others: Vec<Peer>) -> Connected {
    if others.is_empty() {
        return primary.connected;
    }
    let Connected {
        hello,
        board,
        actions,
        lost,
        relaunch,
    } = primary.connected;
    let mut links = Vec::new();
    let mut inboxes = Vec::new();
    let clock = actions.clock.clone();
    let (link, replies) = Link::of(None, board.clone(), actions);
    links.push(link);
    inboxes.push(replies);
    let mut boards = Vec::new();
    for other in others {
        boards.push((other.name.clone(), other.board.clone()));
        let (link, replies) = Link::of(Some(other.name), other.board, other.actions);
        links.push(link);
        inboxes.push(replies);
    }
    let merged = merged_board(scope, primary.name, board, boards);
    let (mut actions, controller) = wt_board::action_channel();
    // Accept stamps of the primary's own writes are on its service's clock;
    // another repository's are told apart by not being on it.
    actions.clock = clock;
    let ActionController {
        requests,
        background,
        views,
        replies,
        events,
    } = controller;
    let router = Arc::new(Router {
        links,
        replies,
        owners: Mutex::default(),
        copies: Mutex::default(),
        next_copy: Mutex::new(COPY_IDS),
    });
    for (index, inbox) in inboxes.into_iter().enumerate() {
        let router = router.clone();
        scope.spawn(async move { router.forward_replies(index, inbox).await });
    }
    let stop = scope.token();
    scope.spawn(async move {
        let (mut requests, mut background, mut views, mut events) =
            (requests, background, views, events);
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                event = events.recv() => match event {
                    Some(event) => router.event(event),
                    None => break,
                },
                changed = views.changed() => {
                    if changed.is_err() { break; }
                    let state = views.borrow_and_update().clone();
                    router.views(&state);
                }
                request = requests.recv() => match request {
                    Some(request) => router.request(request, false).await,
                    None => break,
                },
                request = background.recv() => match request {
                    Some(request) => router.request(request, true).await,
                    None => break,
                },
            }
        }
    });
    Connected {
        hello,
        board: merged,
        actions,
        lost,
        relaunch,
    }
}

fn merged_board(
    scope: &TaskScope,
    primary_name: String,
    primary: SourceHandle<Board>,
    others: Vec<(String, SourceHandle<Board>)>,
) -> SourceHandle<Board> {
    let (output, mut publisher) = derived_channel(scope, "repositories");
    let (changed, mut changes) = mpsc::channel(1);
    for (_, board) in &others {
        let mut updates = board.subscribe();
        let changed = changed.clone();
        let stop = scope.token();
        scope.spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    next = updates.changed() => {
                        if next.is_err() { break; }
                        updates.borrow_and_update();
                        let _ = changed.try_send(());
                    }
                }
            }
        });
    }
    let stop = scope.token();
    scope.spawn(async move {
        let mut updates = primary.subscribe();
        updates.mark_changed();
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    let demand = publisher.take_demand();
                    primary.forward(&demand);
                    for (_, board) in &others {
                        board.forward(&demand);
                    }
                    continue;
                }
                update = updates.changed() => {
                    if update.is_err() { break; }
                    updates.borrow_and_update();
                }
                _ = changes.recv() => {}
            }
            let base = updates.borrow().clone();
            let Some(data) = base.data().cloned() else {
                publisher.publish(base);
                continue;
            };
            let snapshots: Vec<_> = others
                .iter()
                .map(|(name, board)| (name, board.snapshot()))
                .collect();
            let errors: Vec<Option<String>> = snapshots
                .iter()
                .map(|(_, snapshot)| match snapshot.state() {
                    SourceState::Failed(error) => Some(error.to_string()),
                    _ => None,
                })
                .collect();
            let others: Vec<RepoBoard<'_>> = snapshots
                .iter()
                .zip(&errors)
                .map(|((name, snapshot), error)| RepoBoard {
                    name: name.as_str(),
                    board: snapshot.data().map(Arc::as_ref),
                    domains: Some(snapshot.domains()),
                    error: error.as_deref(),
                })
                .collect();
            let merged = repos::merge(&data, &primary_name, &others);
            publisher.publish(base.with_data(Some(Arc::new(merged))));
        }
    });
    output
}

/// The first id of the copies and shares this router sends on its own.
/// A terminal counts its requests up from one, so the ranges never meet.
const COPY_IDS: u64 = 1 << 62;

/// How many requests the router remembers the owner of, for the events a
/// terminal answers a handoff or a creation with.
const OWNERS_KEPT: usize = 256;

struct Link {
    /// `None` for the primary repository.
    name: Option<String>,
    board: SourceHandle<Board>,
    requests: mpsc::Sender<UiRequest>,
    background: mpsc::Sender<UiRequest>,
    views: tokio::sync::watch::Sender<ViewState>,
    events: mpsc::UnboundedSender<UiEvent>,
}

impl Link {
    fn of(
        name: Option<String>,
        board: SourceHandle<Board>,
        actions: UiActions,
    ) -> (Self, mpsc::Receiver<UiReply>) {
        let UiActions {
            requests,
            background,
            views,
            replies,
            events,
            clock: _,
        } = actions;
        (
            Self {
                name,
                board,
                requests,
                background,
                views,
                events,
            },
            replies,
        )
    }

    fn has_section(&self, name: &str) -> bool {
        self.board.snapshot().data().is_some_and(|board| {
            board
                .sections
                .iter()
                .chain(&board.later)
                .any(|section| section.key == name)
                || board
                    .rows
                    .iter()
                    .any(|row| row.filed_in.as_deref() == Some(name))
        })
    }
}

/// What the router does with the answer to a request it sent on its own.
#[derive(Clone, Copy)]
enum Copy {
    /// The same request, repeated for a repository that also has the thing:
    /// the answer the person reads is the first repository's, and this one
    /// only when it refused or failed.
    Silent,
    /// A request every repository gets with nothing to report (a refresh,
    /// the feed's seen mark).
    Quiet,
    /// One repository's part of a request over several: its answer is shown
    /// as a notice under its name.
    Share,
}

struct Router {
    links: Vec<Link>,
    replies: mpsc::Sender<UiReply>,
    owners: Mutex<BTreeMap<u64, usize>>,
    copies: Mutex<BTreeMap<u64, Copy>>,
    next_copy: Mutex<u64>,
}

impl Router {
    fn link(&self, owner: Option<&str>) -> Option<usize> {
        self.links
            .iter()
            .position(|link| link.name.as_deref() == owner)
    }

    fn section_owners(&self, name: &str) -> Vec<Option<String>> {
        self.links
            .iter()
            .filter(|link| link.has_section(name))
            .map(|link| link.name.clone())
            .collect()
    }

    async fn request(&self, request: UiRequest, background: bool) {
        let refuse = |message: String| UiReply {
            operation_id: Some(request.id),
            ui_generation: Some(request.generation),
            ..UiReply::failure(message)
        };
        let shares = match shares(request.action.clone(), &|name| self.section_owners(name)) {
            Ok(shares) => shares,
            Err(error) => {
                let _ = self.replies.send(refuse(format!("{error:#}"))).await;
                return;
            }
        };
        let everywhere = matches!(
            request.action,
            UiAction::HardRefresh | UiAction::SetAttentionSeen { .. }
        );
        for (position, share) in shares.into_iter().enumerate() {
            let Some(index) = self.link(share.owner.as_deref()) else {
                if position == 0 {
                    let name = share.owner.unwrap_or_default();
                    let _ = self
                        .replies
                        .send(refuse(format!("repository {name} is not on this board")))
                        .await;
                }
                continue;
            };
            let id = if position == 0 {
                self.owned(request.id, index);
                request.id
            } else {
                self.copy(if share.silent {
                    Copy::Silent
                } else {
                    Copy::Share
                })
            };
            let sent = self.send(
                index,
                UiRequest {
                    id,
                    generation: request.generation,
                    action: share.action,
                    cancellation: request.cancellation.clone(),
                },
                background,
            );
            if !sent {
                let reply = if position == 0 {
                    refuse("wt is busy; try again".into())
                } else {
                    self.copies.lock().expect("copies").remove(&id);
                    let name = self.links[index].name.clone().unwrap_or_default();
                    UiReply {
                        notice: true,
                        ..refuse(format!("{name}: wt is busy; its part was not sent"))
                    }
                };
                let _ = self.replies.send(reply).await;
            }
        }
        if everywhere {
            for index in 1..self.links.len() {
                let id = self.copy(Copy::Quiet);
                self.send(
                    index,
                    UiRequest {
                        id,
                        generation: request.generation,
                        action: request.action.clone(),
                        cancellation: None,
                    },
                    true,
                );
            }
        }
    }

    fn send(&self, index: usize, request: UiRequest, background: bool) -> bool {
        let link = &self.links[index];
        let queue = if background {
            &link.background
        } else {
            &link.requests
        };
        queue.try_send(request).is_ok()
    }

    fn owned(&self, id: u64, index: usize) {
        let mut owners = self.owners.lock().expect("owners");
        owners.insert(id, index);
        while owners.len() > OWNERS_KEPT {
            owners.pop_first();
        }
    }

    fn copy(&self, kind: Copy) -> u64 {
        let mut next = self.next_copy.lock().expect("copy ids");
        *next += 1;
        self.copies.lock().expect("copies").insert(*next, kind);
        *next
    }

    fn event(&self, event: UiEvent) {
        let owner = self
            .owners
            .lock()
            .expect("owners")
            .get(&event.operation_id)
            .copied()
            .unwrap_or(0);
        let _ = self.links[owner].events.send(event);
    }

    fn views(&self, state: &ViewState) {
        for link in &self.links {
            let mut state = state.clone();
            state.selected = state.selected.and_then(|mut row| {
                if row.host != link.name {
                    return None;
                }
                row.key = local(&row.key, &link.name)?;
                row.host = None;
                Some(row)
            });
            link.views.send_if_modified(|current| {
                let changed = *current != state;
                *current = state;
                changed
            });
        }
    }

    async fn forward_replies(&self, index: usize, mut inbox: mpsc::Receiver<UiReply>) {
        let name = self.links[index].name.clone();
        while let Some(mut reply) = inbox.recv().await {
            let copy = reply.operation_id.and_then(|id| {
                let mut copies = self.copies.lock().expect("copies");
                let kind = copies.get(&id).copied();
                if reply.progress.is_none() {
                    copies.remove(&id);
                }
                kind
            });
            match copy {
                Some(Copy::Quiet) => continue,
                Some(kind) => {
                    let wrong = reply.failed
                        || reply.stale
                        || matches!(reply.outcome, Some(wt_board::ReplyOutcome::Uncertain));
                    if reply.progress.is_some()
                        || reply.message.is_empty()
                        || (matches!(kind, Copy::Silent) && !wrong)
                    {
                        continue;
                    }
                    reply = UiReply {
                        message: match &name {
                            Some(name) => format!("{name}: {}", reply.message),
                            None => reply.message,
                        },
                        failed: reply.failed,
                        notice: true,
                        ..UiReply::default()
                    };
                }
                None => {}
            }
            if let Some(host) = &name {
                qualify_reply(&mut reply, host);
            }
            if self.replies.send(reply).await.is_err() {
                return;
            }
        }
    }
}

/// What another repository's service said, in this board's terms: keys it
/// names are that repository's, and so is every action its modal leads to.
fn qualify_reply(reply: &mut UiReply, host: &str) {
    if reply.modal.is_some() {
        reply.modal_host = Some(host.to_owned());
    }
    if let Some(key) = &mut reply.select_when_visible {
        *key = remote_worktree_ledger_key(host, key);
    }
    if let Some(prepared) = &mut reply.creation_prepared {
        prepared.key = remote_worktree_ledger_key(host, &prepared.key);
    }
    if let Some(placed) = &mut reply.creation_placement {
        placed.key = remote_worktree_ledger_key(host, &placed.key);
        if let Some(after) = &mut placed.placement.after {
            *after = remote_worktree_ledger_key(host, after);
        }
    }
    if matches!(reply.message.as_str(), "") || reply.operation_id.is_some() {
        return;
    }
    reply.message = format!("{host}: {}", reply.message);
}

/// One repository's part of a request.
#[derive(Debug, PartialEq)]
struct Share {
    owner: Option<String>,
    action: UiAction,
    /// The same request repeated for another owner of the thing it names.
    silent: bool,
}

fn host_of(key: &str) -> Option<String> {
    match parse_worktree_ledger_key(key) {
        Some(WorktreeRef::Remote { host, .. }) => Some(host),
        _ => None,
    }
}

/// `key` as `owner`'s own service knows it, when it is that repository's.
fn local(key: &str, owner: &Option<String>) -> Option<String> {
    match (parse_worktree_ledger_key(key)?, owner) {
        (WorktreeRef::Remote { host, slug }, Some(owner)) if host == *owner => Some(slug),
        (WorktreeRef::Local { slug }, None) => Some(slug),
        _ => None,
    }
}

const OTHER_REPOSITORY: &str =
    "rows of different repositories keep their own order; move within one repository";

/// Split a request by the repository that owns what it names, with every
/// key written the way that repository's service knows it. The first share
/// carries the terminal's request id; the rest are sent beside it.
fn shares(
    action: UiAction,
    section_owners: &dyn Fn(&str) -> Vec<Option<String>>,
) -> Result<Vec<Share>> {
    fn grouped<T>(
        items: Vec<T>,
        key: impl Fn(&T) -> Option<&str>,
    ) -> BTreeMap<Option<String>, Vec<T>> {
        let mut groups = BTreeMap::<_, Vec<T>>::new();
        for item in items {
            let host = key(&item).and_then(host_of);
            groups.entry(host).or_default().push(item);
        }
        groups
    }
    let one = |action: UiAction| -> Result<Share> {
        let (owner, mut action, _) = wt_app_core::host_routing::resolve(action)?;
        // Where a new row goes is a row of the board; only its own
        // repository can place a row after it.
        if let UiAction::PrepareCreate { placement, .. } | UiAction::Create { placement, .. } =
            &mut action
            && let Some(placement) = placement
        {
            placement.after = placement
                .after
                .take()
                .and_then(|after| local(&after, &owner));
        }
        Ok(Share {
            owner,
            action,
            silent: false,
        })
    };
    let each =
        |groups: Vec<UiAction>| -> Result<Vec<Share>> { groups.into_iter().map(one).collect() };
    let owners = |name: &str| {
        let mut owners = section_owners(name);
        if owners.is_empty() {
            owners.push(None);
        }
        owners
    };
    let repeated = |name: &str, action: &UiAction| -> Vec<Share> {
        owners(name)
            .into_iter()
            .enumerate()
            .map(|(position, owner)| Share {
                owner,
                action: action.clone(),
                silent: position > 0,
            })
            .collect()
    };
    match action {
        UiAction::CleanupTargets { targets } => each(
            grouped(targets, |target| Some(target.key.as_str()))
                .into_values()
                .map(|targets| UiAction::CleanupTargets { targets })
                .collect(),
        ),
        UiAction::CloseIdleSessions { sessions } => each(
            grouped(sessions, |session| session.selection.key.as_deref())
                .into_values()
                .map(|sessions| UiAction::CloseIdleSessions { sessions })
                .collect(),
        ),
        UiAction::RestackIdle { units } => each(
            grouped(units, |unit| unit.root().map(|root| root.key.as_str()))
                .into_values()
                .map(|units| UiAction::RestackIdle { units })
                .collect(),
        ),
        // Each repository keeps what is set aside of its own rows.
        UiAction::SetLater { keys, aside } => each(
            grouped(keys, |key| Some(key.as_str()))
                .into_values()
                .map(|keys| UiAction::SetLater { keys, aside })
                .collect(),
        ),
        UiAction::FoldSection { ref key, .. } => Ok(repeated(&key.clone(), &action)),
        UiAction::RenameSection { ref old, .. } => Ok(repeated(&old.clone(), &action)),
        UiAction::PrepareDeleteSection { ref section } => {
            let mut shares = repeated(&section.clone(), &action);
            shares.truncate(1);
            Ok(shares)
        }
        UiAction::DeleteSection { section, seen } => Ok(owners(&section)
            .into_iter()
            .enumerate()
            .map(|(position, owner)| Share {
                action: UiAction::DeleteSection {
                    section: section.clone(),
                    seen: Seen(seen.0.iter().filter_map(|key| local(key, &owner)).collect()),
                },
                owner,
                silent: position > 0,
            })
            .collect()),
        UiAction::Reorder {
            key: None,
            section,
            down,
            step: ReorderStep::Section { past, sections },
        } => {
            // Each repository orders its own sections.
            let owner = owners(&section).remove(0);
            let theirs =
                |name: &str| section_owners(name).contains(&owner) || name == section.as_str();
            if !section_owners(&past).contains(&owner) {
                bail!(
                    "{past} is another repository's section; sections move within one repository"
                );
            }
            Ok(vec![Share {
                action: UiAction::Reorder {
                    key: None,
                    down,
                    step: ReorderStep::Section {
                        past,
                        sections: sections.into_iter().filter(|name| theirs(name)).collect(),
                    },
                    section,
                },
                owner,
                silent: false,
            }])
        }
        UiAction::Reorder {
            key: Some(key),
            section,
            down,
            step,
        } => {
            let owner = host_of(&key);
            let mine = |key: &String| local(key, &owner);
            let must = |key: &String| mine(key).ok_or_else(|| anyhow::anyhow!(OTHER_REPOSITORY));
            let step = match step {
                ReorderStep::Pass { unit, past, units } => ReorderStep::Pass {
                    unit: must(&unit)?,
                    past: must(&past)?,
                    units: units.iter().filter_map(mine).collect(),
                },
                ReorderStep::Cross {
                    unit,
                    rows,
                    units,
                    to,
                    to_units,
                    mut meeting,
                } => {
                    meeting.rows = meeting.rows.iter().filter_map(mine).collect();
                    meeting.onto = meeting.onto.as_ref().and_then(mine);
                    ReorderStep::Cross {
                        unit: must(&unit)?,
                        rows: rows.iter().map(must).collect::<Result<_>>()?,
                        units: units.iter().filter_map(mine).collect(),
                        to,
                        to_units: to_units.iter().filter_map(mine).collect(),
                        meeting,
                    }
                }
                step @ ReorderStep::Section { .. } => step,
            };
            Ok(vec![Share {
                action: UiAction::Reorder {
                    key: Some(must(&key)?),
                    section,
                    down,
                    step,
                },
                owner,
                silent: false,
            }])
        }
        action => Ok(vec![one(action)?]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Vec<Option<String>> {
        Vec::new()
    }

    fn relay(key: &str) -> String {
        remote_worktree_ledger_key("relay", key)
    }

    fn service(
        scope: &TaskScope,
    ) -> (
        Connected,
        wt_runtime::RelayPublisher<Board>,
        ActionController,
    ) {
        let (board, publisher) = wt_runtime::relay_channel(scope, "test-board", "a test");
        let (actions, controller) = wt_board::action_channel();
        let connected = Connected {
            hello: wt_app_core::terminal_protocol::ServiceHello {
                protocol: 0,
                build: "b".into(),
                pid: 1,
                config: String::new(),
                clock_epoch: 0,
                keep_running: false,
                manager: wt_app_core::terminal_protocol::ServiceManager::None,
                started_at_ms: 0,
            },
            board,
            actions,
            lost: Default::default(),
            relaunch: Default::default(),
        };
        (connected, publisher, controller)
    }

    /// A repository whose service did not answer when the board opened is
    /// named with the reason and refuses requests; it joins when a later
    /// try connects, and is served like any other from then on.
    #[tokio::test(start_paused = true)]
    async fn a_repository_that_was_down_joins_the_board_when_its_service_answers() {
        let scope = TaskScope::new();
        let (connected, theirs, mut their_controller) = service(&scope);
        let tries = Arc::new(Mutex::new((0, Some(connected))));
        let retry = {
            let tries = tries.clone();
            move || -> Attempt {
                let tries = tries.clone();
                Box::pin(async move {
                    let mut tries = tries.lock().unwrap();
                    tries.0 += 1;
                    if tries.0 == 1 {
                        bail!("still down");
                    }
                    Ok(tries.1.take().unwrap())
                })
            }
        };
        let mut peer = Peer::late(&scope, "relay".into(), "could not start".into(), retry);
        let mut updates = peer.board.subscribe();
        updates.changed().await.unwrap();
        assert!(
            matches!(updates.borrow_and_update().state(), SourceState::Failed(why) if &**why == "could not start")
        );
        peer.actions
            .requests
            .send(UiRequest {
                id: 7,
                generation: 1,
                action: UiAction::HardRefresh,
                cancellation: Default::default(),
            })
            .await
            .unwrap();
        let refused = peer.actions.replies.recv().await.unwrap();
        assert_eq!(refused.operation_id, Some(7));
        assert!(
            refused.message.contains("could not start; wt keeps trying"),
            "{}",
            refused.message
        );

        // The first try fails and its reason replaces the old one.
        tokio::time::sleep(RETRY_FIRST + Duration::from_millis(10)).await;
        updates.changed().await.unwrap();
        assert!(
            matches!(updates.borrow_and_update().state(), SourceState::Failed(why) if &**why == "still down")
        );
        // The second, twice as long after, connects.
        tokio::time::sleep(RETRY_FIRST * 2 + Duration::from_millis(10)).await;
        theirs.snapshots().publish(
            Some(Arc::new(Board::default())),
            SourceState::Ready,
            Default::default(),
        );
        loop {
            updates.changed().await.unwrap();
            if updates.borrow_and_update().data().is_some() {
                break;
            }
        }
        peer.actions
            .requests
            .send(UiRequest {
                id: 8,
                generation: 1,
                action: UiAction::HardRefresh,
                cancellation: Default::default(),
            })
            .await
            .unwrap();
        assert_eq!(their_controller.requests.recv().await.unwrap().id, 8);
        assert_eq!(tries.lock().unwrap().0, 2);
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    #[test]
    fn a_request_goes_to_the_repository_that_owns_its_row_under_that_repositorys_key() {
        let shares = shares(
            UiAction::SetTitle {
                key: relay("fix"),
                title: "Fix".into(),
            },
            &none,
        )
        .unwrap();
        assert_eq!(
            shares,
            [Share {
                owner: Some("relay".into()),
                action: UiAction::SetTitle {
                    key: "fix".into(),
                    title: "Fix".into()
                },
                silent: false,
            }]
        );
        let primary = super::shares(UiAction::HardRefresh, &none).unwrap();
        assert_eq!(primary[0].owner, None);
        // A creation the chooser aimed at a repository is that repository's,
        // and a row of another one cannot place it.
        let created = super::shares(
            UiAction::OnHost {
                host: Some("relay".into()),
                action: Box::new(UiAction::Create {
                    input: "new".into(),
                    placement: Some(wt_board::CreatePlacement {
                        section: Some("Wave".into()),
                        after: Some("local-row".into()),
                        unfiled: false,
                    }),
                }),
            },
            &none,
        )
        .unwrap();
        assert_eq!(created[0].owner.as_deref(), Some("relay"));
        assert!(matches!(
            &created[0].action,
            UiAction::Create { placement: Some(placement), .. }
                if placement.after.is_none() && placement.section.as_deref() == Some("Wave")
        ));
    }

    #[test]
    fn a_cleanup_over_several_repositories_is_split_and_the_primary_answers_first() {
        let target = |key: String| wt_board::CleanupTarget {
            key,
            path: "/p".into(),
            branch: "b".into(),
            head: "h".into(),
        };
        let shares = shares(
            UiAction::CleanupTargets {
                targets: vec![target(relay("a")), target("b".into()), target(relay("c"))],
            },
            &none,
        )
        .unwrap();
        let keys = |share: &Share| match &share.action {
            UiAction::CleanupTargets { targets } => targets
                .iter()
                .map(|target| target.key.clone())
                .collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        assert_eq!(shares.len(), 2);
        assert_eq!(
            (shares[0].owner.clone(), keys(&shares[0])),
            (None, vec!["b".to_owned()])
        );
        assert_eq!(
            (shares[1].owner.as_deref(), keys(&shares[1])),
            (Some("relay"), vec!["a".to_owned(), "c".to_owned()])
        );
    }

    /// `w` on a folded section holding rows of two repositories: each
    /// repository sets its own rows aside, under its own keys.
    #[test]
    fn rows_set_aside_go_to_the_repositories_that_own_them() {
        let shares = shares(
            UiAction::SetLater {
                keys: vec![relay("a"), "b".into(), relay("c")],
                aside: Some(wt_core::SetAside::Open),
            },
            &none,
        )
        .unwrap();
        let asked = shares
            .iter()
            .map(|share| match &share.action {
                UiAction::SetLater {
                    keys,
                    aside: Some(_),
                } => (share.owner.clone(), keys.clone()),
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            asked,
            [
                (None, vec!["b".to_owned()]),
                (
                    Some("relay".to_owned()),
                    vec!["a".to_owned(), "c".to_owned()]
                ),
            ]
        );
    }

    #[test]
    fn a_section_both_repositories_have_is_folded_and_deleted_in_both() {
        let both = |_: &str| vec![None, Some("relay".to_owned())];
        let folded = shares(
            UiAction::FoldSection {
                key: "Wave".into(),
                folded: true,
            },
            &both,
        )
        .unwrap();
        assert_eq!(
            folded
                .iter()
                .map(|share| (share.owner.as_deref(), share.silent))
                .collect::<Vec<_>>(),
            [(None, false), (Some("relay"), true)]
        );
        let deleted = shares(
            UiAction::DeleteSection {
                section: "Wave".into(),
                seen: Seen(vec!["one".into(), relay("two")]),
            },
            &both,
        )
        .unwrap();
        let seen = |share: &Share| match &share.action {
            UiAction::DeleteSection { seen, .. } => seen.0.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(seen(&deleted[0]), ["one"]);
        assert_eq!(seen(&deleted[1]), ["two"]);
    }

    #[test]
    fn a_row_moves_among_its_own_repositorys_rows_only() {
        let step = |past: String| UiAction::Reorder {
            key: Some(relay("a")),
            section: "Wave".into(),
            down: true,
            step: ReorderStep::Pass {
                unit: relay("a"),
                past,
                units: vec!["mine".into(), relay("a"), relay("b")],
            },
        };
        let moved = shares(step(relay("b")), &none).unwrap();
        assert_eq!(moved[0].owner.as_deref(), Some("relay"));
        assert!(matches!(
            &moved[0].action,
            UiAction::Reorder { key: Some(key), step: ReorderStep::Pass { unit, past, units }, .. }
                if key == "a" && unit == "a" && past == "b" && units == &["a", "b"]
        ));
        let refused = shares(step("mine".into()), &none).unwrap_err();
        assert!(refused.to_string().contains("different repositories"));
    }

    #[test]
    fn another_repositorys_answer_names_its_rows_the_way_this_board_does() {
        let mut reply = UiReply {
            select_when_visible: Some("new".into()),
            creation_prepared: Some(wt_board::CreationPrepared {
                key: "new".into(),
                already_exists: false,
            }),
            ..UiReply::default()
        };
        qualify_reply(&mut reply, "relay");
        assert_eq!(reply.select_when_visible, Some(relay("new")));
        assert_eq!(reply.creation_prepared.unwrap().key, relay("new"));
        assert_eq!(reply.modal_host, None);
    }
}
