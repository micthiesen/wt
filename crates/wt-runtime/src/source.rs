//! Push-driven sources. A leaf source fetches one domain and is the only kind
//! that can publish live data or produce a `Confirmed` value. A derived source
//! combines other sources and inherits their provenance.
use std::collections::BTreeMap;
use std::fmt::Display;
use std::future::Future;
use std::ops::Deref;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::cache::{CacheSlot, DiskCache};
use crate::snapshot::{DomainMap, DomainMeta, KeyedStamps};
use crate::{Confirmed, SourceSnapshot, SourceState, Stamp, TaskScope};
use wt_core::Domain;

#[derive(Clone, Copy, Debug, Default)]
pub struct RefreshPolicy {
    /// Measured from the preceding fetch's start, so slow fetches consume it.
    pub minimum_interval: Duration,
    /// Coalesce the initial burst without extending it for every later event.
    pub debounce: Duration,
}

/// Every leaf states whether its last good data survives a restart.
pub enum Persistence<T> {
    /// Restored at start as `Provenance::Restored`, saved after live fetches.
    Disk(DiskCache<T>),
    /// Never restored; the reason is part of the declaration. For whatever
    /// reads SQLite, logs or live process state: the original is at hand, and
    /// a saved copy could only disagree with it.
    Never(&'static str),
}

/// Required to construct a leaf source.
pub struct SourceSpec<T> {
    pub name: &'static str,
    pub domain: Domain,
    pub persistence: Persistence<T>,
    pub policy: RefreshPolicy,
}

/// What a scope's sources declared, for the registry test and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceInfo {
    pub name: &'static str,
    pub kind: SourceKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Leaf {
        domain: Domain,
        persisted: bool,
        never_reason: Option<&'static str>,
    },
    Derived,
    /// Another process's source, shown as that process publishes it
    /// ([`relay_channel`]). Never persisted.
    Relay {
        never_reason: &'static str,
    },
}

#[derive(Clone, Default)]
pub(crate) struct Registry(Arc<Mutex<Vec<SourceInfo>>>);

impl Registry {
    fn record(&self, info: SourceInfo) {
        if let Ok(mut entries) = self.0.lock() {
            entries.push(info);
        }
    }

    pub(crate) fn entries(&self) -> Vec<SourceInfo> {
        self.0.lock().map(|e| e.clone()).unwrap_or_default()
    }
}

/// The one place board data gets a watch channel; everything else goes
/// through the constructors below.
#[expect(
    clippy::disallowed_methods,
    reason = "wt-runtime owns the source channels the lint protects"
)]
fn snapshot_channel<T>(
    initial: SourceSnapshot<T>,
) -> (
    watch::Sender<SourceSnapshot<T>>,
    watch::Receiver<SourceSnapshot<T>>,
) {
    watch::channel(initial)
}

/// Why a source was asked to fetch, weakest first. Requests that coalesce
/// into one fetch merge to the strongest, so a hint that shares a fetch with a
/// refresh never weakens it.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[repr(u8)]
pub enum Request {
    /// Something the source watches may have changed; the fetch may find
    /// nothing worth reading.
    Recheck = 1,
    /// Read again. What `refresh` asks for.
    Refresh,
    /// Read the origin itself, not an intermediate copy of it.
    Direct,
}

/// The strongest request made of a source since its last fetch started.
#[derive(Clone, Default)]
struct Strongest(Arc<AtomicU8>);

impl Strongest {
    fn raise(&self, request: Request) {
        self.0.fetch_max(request as u8, Ordering::AcqRel);
    }

    fn take(&self) -> Option<Request> {
        match self.0.swap(0, Ordering::AcqRel) {
            0 => None,
            1 => Some(Request::Recheck),
            2 => Some(Request::Refresh),
            _ => Some(Request::Direct),
        }
    }
}

/// What a leaf has been asked to read since it last looked. Serializable
/// so a relay can ask the process whose source it shows (the terminal
/// protocol's demand frame).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Demand {
    /// Read everything.
    pub whole: Option<Request>,
    /// One of the whole requests was a `Recheck`, whatever `whole`, the
    /// strongest of them, is. A recheck reports a change at a moment, so a
    /// leaf that folds repeated refreshes together must not fold it away
    /// with them.
    pub recheck: bool,
    /// The key set may have changed: list the keys again.
    pub index: Option<Request>,
    /// Read these keys again.
    pub keys: BTreeMap<String, Request>,
    /// Read these domains again, and only these: what a stage asks of its
    /// inputs when it knows what is missing (a menu that lacks GitHub data,
    /// say). Each leaf below serves the entry for its own domain and none
    /// other; `whole` asks every leaf.
    pub scoped: BTreeMap<Domain, Scoped>,
}

/// One domain's part of a scoped request.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Scoped {
    pub request: Request,
    /// The rows (for Git, checkout keys) to read; `None` is the whole domain.
    pub rows: Option<std::collections::BTreeSet<String>>,
}

impl Demand {
    /// The one request a leaf that reads its domain whole serves.
    pub fn strongest(&self) -> Option<Request> {
        self.keys
            .values()
            .copied()
            .chain(self.whole)
            .chain(self.index)
            .max()
    }
}

/// Requests made of a source since its last fetch started, coalesced: the
/// strongest whole request, and the strongest request per key.
#[derive(Clone, Default)]
struct Intake {
    whole: Strongest,
    recheck: Arc<std::sync::atomic::AtomicBool>,
    keyed: Arc<Mutex<Keyed>>,
}

#[derive(Default)]
struct Keyed {
    index: Option<Request>,
    keys: BTreeMap<String, Request>,
    scoped: BTreeMap<Domain, Scoped>,
}

impl Intake {
    fn raise_keys(&self, request: Request, keys: impl IntoIterator<Item = String>, index: bool) {
        let mut keyed = self
            .keyed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index {
            keyed.index = keyed.index.max(Some(request));
        }
        for key in keys {
            let entry = keyed.keys.entry(key).or_insert(request);
            *entry = (*entry).max(request);
        }
    }

    fn raise_scoped(&self, request: Request, domain: Domain, rows: Option<Vec<String>>) {
        let mut keyed = self
            .keyed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = keyed.scoped.entry(domain).or_insert_with(|| Scoped {
            request,
            rows: Some(Default::default()),
        });
        entry.request = entry.request.max(request);
        match (&mut entry.rows, rows) {
            (Some(known), Some(rows)) => known.extend(rows),
            (known, _) => *known = None,
        }
    }

    fn take(&self) -> Demand {
        let Keyed {
            index,
            keys,
            scoped,
        } = std::mem::take(
            &mut *self
                .keyed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        // Read before `whole`: a recheck raised between the two reads is
        // then left for the next demand with its own `whole`.
        let recheck = self.recheck.swap(false, Ordering::AcqRel);
        Demand {
            whole: self.whole.take().or(recheck.then_some(Request::Recheck)),
            recheck,
            index,
            keys,
            scoped,
        }
    }
}

/// Display access to a source. It has no way to produce a `Confirmed` value.
pub struct SourceHandle<T> {
    requests: mpsc::Sender<()>,
    intake: Intake,
    snapshots: watch::Receiver<SourceSnapshot<T>>,
    /// A leaf's domain; `None` for a derived source, which passes scoped
    /// requests on to its inputs.
    domain: Option<Domain>,
}

impl<T> Clone for SourceHandle<T> {
    fn clone(&self) -> Self {
        Self {
            requests: self.requests.clone(),
            intake: self.intake.clone(),
            snapshots: self.snapshots.clone(),
            domain: self.domain,
        }
    }
}

impl<T> SourceHandle<T> {
    /// Mark the source dirty. Full means a refresh is already queued, not an
    /// error. This queue carries invalidations, never commands or writes.
    pub fn refresh(&self) -> bool {
        self.request(Request::Refresh)
    }

    /// `refresh` with its reason, for a source whose fetch distinguishes them
    /// (`start_requested_source`).
    pub fn request(&self, request: Request) -> bool {
        // Recorded before the wake-up, so a fetch never runs without it.
        self.intake.whole.raise(request);
        if request == Request::Recheck {
            self.intake.recheck.store(true, Ordering::Release);
        }
        self.wake()
    }

    /// Ask a leaf that reads its rows independently (`start_keyed_source`)
    /// to list its keys again and re-read only the named ones. No keys means
    /// only the key set may have changed. A leaf that reads its domain whole
    /// serves this as `request`.
    pub fn request_keys(
        &self,
        request: Request,
        keys: impl IntoIterator<Item = impl Into<String>>,
    ) -> bool {
        self.intake
            .raise_keys(request, keys.into_iter().map(Into::into), true);
        self.wake()
    }

    /// Like `request_keys` without listing the keys again: for a reader that
    /// only doubts what it has read of rows it knows. A row read this way
    /// keeps the stamp of the listing it was last listed by, so the domain
    /// claims no more than its last listing.
    pub fn request_rows(
        &self,
        request: Request,
        keys: impl IntoIterator<Item = impl Into<String>>,
    ) -> bool {
        self.intake
            .raise_keys(request, keys.into_iter().map(Into::into), false);
        self.wake()
    }

    /// Ask for one domain (and, where known, its rows) to be read again. A
    /// leaf of another domain ignores it; a leaf of this one serves it as
    /// `request_keys` for the rows or `request` for the whole domain; a
    /// derived source hands it to its inputs (`forward`).
    pub fn request_domain(
        &self,
        request: Request,
        domain: Domain,
        rows: Option<Vec<String>>,
    ) -> bool {
        match self.domain {
            Some(own) if own != domain => true,
            Some(_) => match rows {
                Some(rows) => self.request_keys(request, rows),
                None => self.request(request),
            },
            None => {
                self.intake.raise_scoped(request, domain, rows);
                self.wake()
            }
        }
    }

    /// Pass what a derived stage was asked on to one of its inputs, no
    /// wider: a whole request stays whole, a scoped one reaches only the
    /// leaves of its domains, and named checkouts (the Git leaf's keys)
    /// reach only the Git leaf.
    pub fn forward(&self, demand: &Demand) {
        if let Some(request) = demand.whole {
            self.request(request);
            if demand.recheck && request != Request::Recheck {
                self.request(Request::Recheck);
            }
        }
        for (domain, scoped) in &demand.scoped {
            self.request_domain(
                scoped.request,
                *domain,
                scoped
                    .rows
                    .as_ref()
                    .map(|rows| rows.iter().cloned().collect()),
            );
        }
        if self.domain.is_some_and(|domain| domain != Domain::Git) {
            return;
        }
        let mut by_request = BTreeMap::<Request, Vec<String>>::new();
        for (key, request) in &demand.keys {
            by_request.entry(*request).or_default().push(key.clone());
        }
        if let Some(index) = demand.index {
            by_request.entry(index).or_default();
        }
        for (request, keys) in by_request {
            if demand.index.is_some() {
                self.request_keys(request, keys);
            } else {
                self.request_rows(request, keys);
            }
        }
    }

    fn wake(&self) -> bool {
        match self.requests.try_send(()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(())) => true,
            Err(mpsc::error::TrySendError::Closed(())) => false,
        }
    }

    pub fn snapshot(&self) -> SourceSnapshot<T> {
        self.snapshots.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<SourceSnapshot<T>> {
        self.snapshots.clone()
    }

    /// A source that never changes, for disabled features and fixtures.
    pub fn constant(snapshot: SourceSnapshot<T>) -> Self {
        let (requests, _) = mpsc::channel(1);
        let (_, snapshots) = snapshot_channel(snapshot);
        Self {
            requests,
            intake: Intake::default(),
            snapshots,
            domain: None,
        }
    }
}

/// A leaf source: fetched data for one domain.
pub struct LeafHandle<T> {
    handle: SourceHandle<T>,
    domain: Domain,
}

impl<T> Clone for LeafHandle<T> {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            domain: self.domain,
        }
    }
}

impl<T> Deref for LeafHandle<T> {
    type Target = SourceHandle<T>;
    fn deref(&self) -> &SourceHandle<T> {
        &self.handle
    }
}

impl<T> LeafHandle<T> {
    pub fn domain(&self) -> Domain {
        self.domain
    }

    /// Display-only handle for derived sources.
    pub fn view(&self) -> SourceHandle<T> {
        self.handle.clone()
    }

    /// The last data this process fetched live. `None` while the source is
    /// empty or still showing restored cache data.
    pub fn confirmed(&self) -> Option<Confirmed<T>> {
        confirm(&self.handle.snapshots.borrow(), self.domain)
    }

    /// Confirm a snapshot previously read from this leaf.
    pub fn confirm(&self, snapshot: &SourceSnapshot<T>) -> Option<Confirmed<T>> {
        confirm(snapshot, self.domain)
    }
}

fn confirm<T>(snapshot: &SourceSnapshot<T>, domain: Domain) -> Option<Confirmed<T>> {
    let meta = snapshot.domains().get(&domain)?;
    if !meta.is_live() || snapshot.domains().len() != 1 {
        return None;
    }
    snapshot
        .data()
        .map(|data| Confirmed::from_meta(data.clone(), meta))
}

/// Publishes a leaf's own fetches. Live data enters the system only here.
pub struct LeafPublisher<T> {
    sender: Arc<watch::Sender<SourceSnapshot<T>>>,
    requests: mpsc::Receiver<()>,
    intake: Intake,
    domain: Domain,
    name: &'static str,
    /// The failure last written to the log since the lane was ready, so a
    /// lane that keeps failing the same way logs it once.
    logged_failure: Mutex<Option<Arc<str>>>,
}

impl<T> LeafPublisher<T> {
    /// Data fetched by this process; `observed` is when the fetch started.
    pub fn publish_live(&self, data: T, observed: Stamp) {
        self.publish_live_with_state(data, observed, SourceState::Ready);
    }

    /// Live data whose lane reports a non-ready state, such as a remote host
    /// that is reachable but still refreshing.
    pub fn publish_live_with_state(&self, data: T, observed: Stamp, state: SourceState) {
        self.log_failure(&state);
        let meta = DomainMeta::live(observed, state);
        publish_live(&self.sender, self.domain, Arc::new(data), meta);
    }

    /// Live rows read at different moments, each with the start of its own
    /// read. The domain is stamped with the oldest of them.
    pub fn publish_live_keyed(&self, data: Arc<T>, stamps: KeyedStamps, state: SourceState) {
        self.log_failure(&state);
        let meta = DomainMeta::live_keyed(stamps, state);
        publish_live(&self.sender, self.domain, data, meta);
    }

    /// Everything asked of this leaf since the last call, for a leaf that
    /// serves whole and per-key requests differently.
    pub fn take_demand(&mut self) -> Demand {
        // A wake-up already queued belongs to the demand taken here.
        while self.requests.try_recv().is_ok() {}
        self.intake.take()
    }

    /// Change the lane state while keeping the last data and its provenance.
    pub fn set_state(&self, state: SourceState) {
        self.log_failure(&state);
        set_state(&self.sender, self.domain, state);
    }

    /// A failure reaches the pane titles as "<domain> failed"; the log keeps
    /// its cause.
    fn log_failure(&self, state: &SourceState) {
        let mut logged = self
            .logged_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(error) = failure_to_log(&mut logged, state) {
            tracing::warn!(
                source = self.name,
                domain = self.domain.label(),
                %error,
                "source failed"
            );
        }
    }

    pub async fn requested(&mut self) -> Option<()> {
        self.requests.recv().await
    }
}

/// The failure a lane entering `state` should log: one it has not logged
/// since it was last ready.
fn failure_to_log(logged: &mut Option<Arc<str>>, state: &SourceState) -> Option<Arc<str>> {
    match state {
        SourceState::Failed(error) if logged.as_ref() != Some(error) => {
            *logged = Some(error.clone());
            Some(error.clone())
        }
        SourceState::Ready => {
            *logged = None;
            None
        }
        _ => None,
    }
}

fn publish_live<T>(
    sender: &watch::Sender<SourceSnapshot<T>>,
    domain: Domain,
    data: Arc<T>,
    meta: DomainMeta,
) {
    sender.send_modify(|snapshot| {
        let revision = snapshot.revision().wrapping_add(1);
        let state = meta.state().clone();
        snapshot.set_data(Some(data));
        snapshot.set_meta(domain, meta);
        *snapshot = std::mem::take(snapshot).with_state(state);
        snapshot.set_revision(revision);
    });
}

fn set_state<T>(sender: &watch::Sender<SourceSnapshot<T>>, domain: Domain, state: SourceState) {
    sender.send_if_modified(|snapshot| {
        if *snapshot.state() == state
            && snapshot
                .domains()
                .get(&domain)
                .is_some_and(|meta| *meta.state() == state)
        {
            return false;
        }
        let revision = snapshot.revision().wrapping_add(1);
        let meta = match snapshot.domains().get(&domain) {
            Some(meta) => meta.with_state(state.clone()),
            // A lane with no data yet still reports its state per domain, so
            // a first-fetch failure is visible. It cannot confirm anything.
            None => DomainMeta::live(Stamp::unordered(), state.clone()),
        };
        snapshot.set_meta(domain, meta);
        *snapshot = std::mem::take(snapshot).with_state(state);
        snapshot.set_revision(revision);
        true
    });
}

/// Publishes combinations of other sources.
pub struct DerivedPublisher<T> {
    sender: watch::Sender<SourceSnapshot<T>>,
    requests: mpsc::Receiver<()>,
    intake: Intake,
    last: Mutex<Option<SourceSnapshot<T>>>,
}

impl<T> DerivedPublisher<T> {
    /// Publish unconditionally, e.g. a failure state that must reach the
    /// pane. Ordinary results use `publish_if_changed`; this also resets its
    /// memory so the next ordinary result is always published.
    pub fn publish(&self, snapshot: SourceSnapshot<T>) {
        if let Ok(mut last) = self.last.lock() {
            *last = None;
        }
        self.send(snapshot);
    }

    /// Publish only when it changes what anyone sees (`SourceSnapshot::
    /// same_view`), so an input that woke without a visible change does not
    /// ripple through later stages or redraw the TUI. Returns whether it
    /// published.
    /// Everything asked of this stage since the last call, for a stage that
    /// passes a request for named rows on to the leaf that can serve it
    /// rather than refreshing all its inputs.
    pub fn take_demand(&mut self) -> Demand {
        while self.requests.try_recv().is_ok() {}
        self.intake.take()
    }

    pub fn publish_if_changed(&self, snapshot: SourceSnapshot<T>) -> bool
    where
        T: PartialEq,
    {
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.as_ref().is_some_and(|last| last.same_view(&snapshot)) {
            return false;
        }
        *last = Some(snapshot.clone());
        drop(last);
        self.send(snapshot);
        true
    }

    fn send(&self, snapshot: SourceSnapshot<T>) {
        self.sender.send_modify(|current| {
            let revision = current.revision().wrapping_add(1);
            *current = snapshot;
            current.set_revision(revision);
        });
    }

    pub async fn requested(&mut self) -> Option<()> {
        self.requests.recv().await
    }
}

/// A derived source. Its data must come from snapshots it read, so its
/// provenance is theirs (`SourceSnapshot::derive` / `with_input`).
pub fn derived_channel<T>(
    scope: &TaskScope,
    name: &'static str,
) -> (SourceHandle<T>, DerivedPublisher<T>) {
    scope.registry().record(SourceInfo {
        name,
        kind: SourceKind::Derived,
    });
    let (requests, pending) = mpsc::channel(1);
    let (sender, snapshots) = snapshot_channel(SourceSnapshot::default());
    let intake = Intake::default();
    (
        SourceHandle {
            requests,
            intake: intake.clone(),
            snapshots,
            domain: None,
        },
        DerivedPublisher {
            intake,
            sender,
            requests: pending,
            last: Mutex::new(None),
        },
    )
}

/// A hand-driven leaf. Disk persistence restores and saves automatically.
pub fn leaf_channel<T: Send + Sync + 'static>(
    scope: &TaskScope,
    spec: SourceSpec<T>,
) -> (LeafHandle<T>, LeafPublisher<T>) {
    let (requests, pending) = mpsc::channel(1);
    let (sender, snapshots) = snapshot_channel(SourceSnapshot::default());
    let sender = Arc::new(sender);
    let domain = spec.domain;
    let intake = Intake::default();
    register_leaf(scope, &spec);
    if let Persistence::Disk(cache) = spec.persistence {
        attach_cache(scope, spec.name, domain, cache.slot(), sender.clone());
    }
    (
        LeafHandle {
            handle: SourceHandle {
                requests,
                intake: intake.clone(),
                snapshots,
                domain: Some(domain),
            },
            domain,
        },
        LeafPublisher {
            sender,
            requests: pending,
            intake,
            domain,
            name: spec.name,
            logged_failure: Mutex::new(None),
        },
    )
}

/// A source that shows another process's source exactly as that process
/// published it: its data, its state, and every domain's provenance and
/// fetch-start stamps, which stay on that process's clock. It fetches
/// nothing. Its owner publishes each snapshot it receives, never comparing
/// stamps on its own clock, and passes on to the other process what is asked
/// of the handle (`RelayPublisher::take_demand`). The handle reads like a
/// derived source's: scoped requests stay scoped, for the other process's
/// leaves to serve. It can never produce a `Confirmed` value.
pub fn relay_channel<T: Send + Sync + 'static>(
    scope: &TaskScope,
    name: &'static str,
    never_reason: &'static str,
) -> (SourceHandle<T>, RelayPublisher<T>) {
    scope.registry().record(SourceInfo {
        name,
        kind: SourceKind::Relay { never_reason },
    });
    let (requests, pending) = mpsc::channel(1);
    let (sender, snapshots) = snapshot_channel(SourceSnapshot::default());
    let intake = Intake::default();
    (
        SourceHandle {
            requests,
            intake: intake.clone(),
            snapshots,
            domain: None,
        },
        RelayPublisher {
            snapshots: RelaySnapshots(Arc::new(sender)),
            requests: pending,
            intake,
        },
    )
}

/// The publishing side of a [`relay_channel`].
pub struct RelayPublisher<T> {
    snapshots: RelaySnapshots<T>,
    requests: mpsc::Receiver<()>,
    intake: Intake,
}

impl<T> RelayPublisher<T> {
    /// Where received snapshots are published; a decoder task holds a clone.
    pub fn snapshots(&self) -> RelaySnapshots<T> {
        self.snapshots.clone()
    }

    /// Everything asked of the handle since the last call.
    pub fn take_demand(&mut self) -> Demand {
        while self.requests.try_recv().is_ok() {}
        self.intake.take()
    }

    pub async fn requested(&mut self) -> Option<()> {
        self.requests.recv().await
    }
}

/// Publishes what another process's source published.
pub struct RelaySnapshots<T>(Arc<watch::Sender<SourceSnapshot<T>>>);

impl<T> Clone for RelaySnapshots<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> RelaySnapshots<T> {
    /// Show a snapshot as the other process published it. Always published:
    /// whether a stamp-only change matters is that process's decision, made
    /// before it sent the snapshot.
    pub fn publish(&self, data: Option<Arc<T>>, state: SourceState, domains: DomainMap) {
        self.0.send_modify(|snapshot| {
            let revision = snapshot.revision().wrapping_add(1);
            snapshot.set_data(data);
            snapshot.set_domains(domains);
            *snapshot = std::mem::take(snapshot).with_state(state);
            snapshot.set_revision(revision);
        });
    }

    /// The other process can no longer be heard. The last data stays
    /// displayed under a failed state that says why.
    pub fn fail(&self, reason: impl Into<Arc<str>>) {
        let state = SourceState::Failed(reason.into());
        self.0.send_modify(|snapshot| {
            let revision = snapshot.revision().wrapping_add(1);
            *snapshot = std::mem::take(snapshot).with_state(state);
            snapshot.set_revision(revision);
        });
    }
}

fn register_leaf<T>(scope: &TaskScope, spec: &SourceSpec<T>) {
    let (persisted, never_reason) = match &spec.persistence {
        Persistence::Disk(_) => (true, None),
        Persistence::Never(reason) => (false, Some(*reason)),
    };
    scope.registry().record(SourceInfo {
        name: spec.name,
        kind: SourceKind::Leaf {
            domain: spec.domain,
            persisted,
            never_reason,
        },
    });
}

/// A fetch running longer than this shows its lane as refreshing.
pub(crate) const REFRESHING_AFTER: Duration = Duration::from_millis(100);

/// Minimum spacing between cache writes of one source.
const WRITE_INTERVAL: Duration = Duration::from_secs(10);
/// Bound on the final write at shutdown. A skipped write loses only a cache.
const FLUSH_BUDGET: Duration = Duration::from_secs(1);

fn attach_cache<T: Send + Sync + 'static>(
    scope: &TaskScope,
    name: &'static str,
    domain: Domain,
    cache: Arc<dyn CacheSlot<T>>,
    sender: Arc<watch::Sender<SourceSnapshot<T>>>,
) {
    // Restore off the input path. A live publish that lands first wins.
    {
        let cache = cache.clone();
        let sender = sender.clone();
        let cancel = scope.token();
        scope.spawn(async move {
            let read = tokio::task::spawn_blocking(move || cache.read(name));
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                result = read => result,
            };
            let Ok(Ok((data, saved_at_ms))) = result else {
                return;
            };
            let data = Arc::new(data);
            sender.send_if_modified(|snapshot| {
                // Live data that landed first wins. A lane that has only
                // reported a state (a fetch started, or failed) has no data
                // yet, so the restore still applies and keeps that state.
                if snapshot.data().is_some() {
                    return false;
                }
                let state = match snapshot.domains().get(&domain).map(|meta| meta.state()) {
                    Some(state @ (SourceState::Refreshing | SourceState::Failed(_))) => {
                        state.clone()
                    }
                    _ => SourceState::Refreshing,
                };
                let revision = snapshot.revision().wrapping_add(1);
                snapshot.set_data(Some(data));
                snapshot.set_meta(
                    domain,
                    DomainMeta::restored(saved_at_ms).with_state(state.clone()),
                );
                *snapshot = std::mem::take(snapshot).with_state(state);
                snapshot.set_revision(revision);
                true
            });
        });
    }
    // Save live data, throttled; flush the latest once at shutdown.
    let cancel = scope.token();
    let mut updates = sender.subscribe();
    scope.spawn(async move {
        let mut pending: Option<Arc<T>> = None;
        let mut saved: Option<Arc<T>> = None;
        let mut last_write: Option<Instant> = None;
        loop {
            // The first save happens at once; later ones are spaced.
            let due = last_write.map_or_else(Instant::now, |at| at + WRITE_INTERVAL);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                changed = updates.changed() => {
                    if changed.is_err() { break; }
                    let data = live_data(&updates.borrow_and_update(), domain);
                    if let Some(data) = data
                        && !saved.as_ref().is_some_and(|s| Arc::ptr_eq(s, &data))
                    {
                        pending = Some(data);
                    }
                }
                _ = tokio::time::sleep_until(due), if pending.is_some() => {
                    if let Some(data) = pending.take() {
                        write(cache.clone(), name, data.clone(), None).await;
                        saved = Some(data);
                        last_write = Some(Instant::now());
                    }
                }
            }
        }
        // Cancellation wins the biased select, so a publish that landed just
        // before shutdown may not have been seen yet. Flush the latest.
        if let Some(data) = live_data(&updates.borrow_and_update(), domain)
            && !saved.as_ref().is_some_and(|s| Arc::ptr_eq(s, &data))
        {
            pending = Some(data);
        }
        if let Some(data) = pending.take() {
            write(cache, name, data, Some(FLUSH_BUDGET)).await;
        }
    });
}

fn live_data<T>(snapshot: &SourceSnapshot<T>, domain: Domain) -> Option<Arc<T>> {
    let meta = snapshot.domains().get(&domain)?;
    (meta.is_live() && *meta.state() == SourceState::Ready && meta.observed().is_ordered())
        .then(|| snapshot.data().cloned())
        .flatten()
}

async fn write<T: Send + Sync + 'static>(
    cache: Arc<dyn CacheSlot<T>>,
    name: &'static str,
    data: Arc<T>,
    budget: Option<Duration>,
) {
    let job = tokio::task::spawn_blocking(move || cache.write(name, &data));
    let result = match budget {
        Some(budget) => match tokio::time::timeout(budget, job).await {
            Ok(result) => result,
            Err(_) => {
                tracing::warn!(source = name, "skipped source cache flush at shutdown");
                return;
            }
        },
        None => job.await,
    };
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(source = name, %error, "could not save source cache"),
        Err(error) => tracing::warn!(source = name, %error, "source cache writer panicked"),
    }
}

/// One owner serializes fetches for this source. Requests during a fetch
/// produce at most one trailing refresh. Data is stamped with the fetch start.
pub fn start_source<T, E, F, Fut>(
    scope: &TaskScope,
    spec: SourceSpec<T>,
    mut fetch: F,
) -> LeafHandle<T>
where
    T: Send + Sync + 'static,
    E: Display + Send + 'static,
    F: FnMut(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, E>> + Send + 'static,
{
    start_observed_source(scope, spec, move |token| {
        let started = Stamp::now();
        let future = fetch(token);
        async move { future.await.map(|data| Fetched::new(data, started)) }
    })
}

/// A fetch result with the moment its observation started. Most sources use
/// `start_source`, which stamps the fetch start; a source that reads another
/// process's observation passes that observation's own start.
pub struct Fetched<T> {
    pub data: T,
    pub observed: Stamp,
    keyed: Option<KeyedStamps>,
}

impl<T> Fetched<T> {
    pub fn new(data: T, observed: Stamp) -> Self {
        Self {
            data,
            observed,
            keyed: None,
        }
    }

    /// Data whose parts were read at different moments: a full read with
    /// newer reads of some keys merged in. `stamps` carries the full read's
    /// start as its listing stamp and each merged key's own read start. The
    /// domain is stamped with the oldest of them, so the result confirms no
    /// more of the domain than the full read did.
    pub fn keyed(data: T, stamps: KeyedStamps) -> Self {
        Self {
            data,
            observed: stamps.oldest(),
            keyed: Some(stamps),
        }
    }

    /// The per-key stamps, if the data carries any.
    pub fn stamps(&self) -> Option<&KeyedStamps> {
        self.keyed.as_ref()
    }
}

/// Like `start_source`, but the fetch reports its own observation stamp.
pub fn start_observed_source<T, E, F, Fut>(
    scope: &TaskScope,
    spec: SourceSpec<T>,
    mut fetch: F,
) -> LeafHandle<T>
where
    T: Send + Sync + 'static,
    E: Display + Send + 'static,
    F: FnMut(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Fetched<T>, E>> + Send + 'static,
{
    start_skippable_source(scope, spec, move |token| {
        let future = fetch(token);
        async move { future.await.map(Some) }
    })
}

/// A source whose fetch may decline to observe anything, e.g. because its key
/// set comes from another source that is not yet confirmed: a read of
/// restored keys would be published as live. `Ok(None)` keeps the current
/// data, provenance and state; a later invalidation retries.
pub fn start_skippable_source<T, E, F, Fut>(
    scope: &TaskScope,
    spec: SourceSpec<T>,
    mut fetch: F,
) -> LeafHandle<T>
where
    T: Send + Sync + 'static,
    E: Display + Send + 'static,
    F: FnMut(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Option<Fetched<T>>, E>> + Send + 'static,
{
    start_requested_source(scope, spec, move |_, token| fetch(token))
}

/// Like `start_skippable_source`, but the fetch is told the strongest reason
/// among the requests it serves.
pub fn start_requested_source<T, E, F, Fut>(
    scope: &TaskScope,
    spec: SourceSpec<T>,
    mut fetch: F,
) -> LeafHandle<T>
where
    T: Send + Sync + 'static,
    E: Display + Send + 'static,
    F: FnMut(Request, CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Option<Fetched<T>>, E>> + Send + 'static,
{
    // Nothing recorded means the request that woke this fetch was already
    // taken, at full strength, by the fetch before it.
    start_demanded_source(scope, spec, move |demand, token| {
        fetch(demand.strongest().unwrap_or(Request::Recheck), token)
    })
}

/// Like `start_requested_source`, but the fetch is given everything asked of
/// the source since the last fetch started: the strongest whole request and
/// the strongest request per named key (`SourceHandle::request_keys`). A
/// fetch may then read only the named keys and publish them merged into its
/// last full read with `Fetched::keyed`. A request for keys also sets
/// `Demand::index`; a fetch that has no listing of its own can ignore it.
pub fn start_demanded_source<T, E, F, Fut>(
    scope: &TaskScope,
    spec: SourceSpec<T>,
    mut fetch: F,
) -> LeafHandle<T>
where
    T: Send + Sync + 'static,
    E: Display + Send + 'static,
    F: FnMut(Demand, CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Option<Fetched<T>>, E>> + Send + 'static,
{
    let policy = spec.policy;
    let (handle, mut publisher) = leaf_channel(scope, spec);
    let token = scope.token();
    scope.spawn(async move {
        let mut last_start = None::<Instant>;
        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => break,
                request = publisher.requested() => if request.is_none() { break; },
            }
            let now = Instant::now();
            let due = (now + policy.debounce)
                .max(last_start.map_or(now, |at| at + policy.minimum_interval));
            tokio::select! {
                biased;
                _ = token.cancelled() => break,
                _ = tokio::time::sleep_until(due) => {},
            }
            // Events before the fetch are included in it. Do not carry them
            // forward as a spurious extra refresh.
            let request = publisher.take_demand();
            let previous = publisher.sender.borrow().state().clone();
            let started = Instant::now();
            // Include the factory call inside the protected future: it can
            // panic before producing its future. Keep this lane alive and its
            // last good data visible so the next invalidation can recover.
            let work = AssertUnwindSafe(async { fetch(request, token.child_token()).await })
                .catch_unwind();
            tokio::pin!(work);
            // Only a fetch that takes a while reads as refreshing; a quick
            // fetch or a skip publishes nothing until it has a result.
            let mut announced = false;
            let result = tokio::select! {
                result = &mut work => result,
                _ = tokio::time::sleep(REFRESHING_AFTER) => {
                    announced = true;
                    publisher.set_state(SourceState::Refreshing);
                    work.await
                }
            };
            let result = match result {
                Ok(result) => result.map_err(|error| error.to_string()),
                Err(payload) => {
                    let message = payload
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| payload.downcast_ref::<&str>().copied())
                        .unwrap_or("non-string panic payload");
                    tracing::error!(message, "background source panicked");
                    Err(format!("background source panicked: {message}"))
                }
            };
            if token.is_cancelled() {
                break;
            }
            match result {
                Ok(Some(fetched)) => {
                    last_start = Some(started);
                    match fetched.keyed {
                        Some(stamps) => publisher.publish_live_keyed(
                            Arc::new(fetched.data),
                            stamps,
                            SourceState::Ready,
                        ),
                        None => publisher.publish_live(fetched.data, fetched.observed),
                    }
                }
                // Nothing was fetched, so the rate-limit floor is untouched.
                // Restored data that arrived meanwhile keeps reading as stale.
                Ok(None) if !announced => {}
                Ok(None) => {
                    let has_data = publisher.sender.borrow().data().is_some();
                    publisher.set_state(match previous {
                        SourceState::Empty if has_data => SourceState::Refreshing,
                        state => state,
                    })
                }
                Err(error) => {
                    last_start = Some(started);
                    publisher.set_state(SourceState::Failed(error.into()))
                }
            }
        }
    });
    handle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lane_logs_each_failure_once_until_it_is_ready_again() {
        let mut logged = None;
        let offline = SourceState::Failed("offline".into());
        assert_eq!(
            failure_to_log(&mut logged, &offline).as_deref(),
            Some("offline")
        );
        assert_eq!(failure_to_log(&mut logged, &SourceState::Refreshing), None);
        assert_eq!(failure_to_log(&mut logged, &offline), None);
        let other = SourceState::Failed("rate limited".into());
        assert_eq!(
            failure_to_log(&mut logged, &other).as_deref(),
            Some("rate limited")
        );
        assert_eq!(failure_to_log(&mut logged, &SourceState::Ready), None);
        assert_eq!(
            failure_to_log(&mut logged, &other).as_deref(),
            Some("rate limited")
        );
    }

    fn spec<T>(domain: Domain) -> SourceSpec<T> {
        SourceSpec {
            name: "test",
            domain,
            persistence: Persistence::Never("test fixture"),
            policy: RefreshPolicy::default(),
        }
    }

    #[tokio::test]
    async fn a_scoped_request_reaches_only_the_leaves_of_its_domain() {
        let scope = TaskScope::new();
        let (git, mut git_publisher) = leaf_channel::<u32>(&scope, spec(Domain::Git));
        let (github, mut github_publisher) = leaf_channel::<u32>(&scope, spec(Domain::Github));
        let (board, mut stage) = derived_channel::<u32>(&scope, "stage");
        board.request_domain(Request::Refresh, Domain::Github, None);
        board.request_domain(Request::Refresh, Domain::Git, Some(vec!["one".into()]));
        assert_eq!(stage.requested().await, Some(()));
        let demand = stage.take_demand();
        assert_eq!(demand.whole, None);
        git.forward(&demand);
        github.forward(&demand);
        assert_eq!(github_publisher.requested().await, Some(()));
        let asked = github_publisher.take_demand();
        assert_eq!(asked.whole, Some(Request::Refresh));
        assert!(asked.keys.is_empty());
        assert_eq!(git_publisher.requested().await, Some(()));
        let asked = git_publisher.take_demand();
        assert_eq!(
            asked.whole, None,
            "a request for one row read every checkout"
        );
        assert_eq!(asked.keys, [("one".to_owned(), Request::Refresh)].into());
        // A leaf of another domain is not woken at all.
        github.request_domain(Request::Refresh, Domain::Git, None);
        assert_eq!(github_publisher.take_demand(), Demand::default());
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    /// A relay shows the other process's snapshot as sent, stamps and all,
    /// passes scoped requests on unwidened, and keeps its data when it fails.
    #[tokio::test]
    async fn a_relay_publishes_what_it_is_sent_and_relays_what_it_is_asked() {
        let scope = TaskScope::new();
        let (handle, mut relay) = relay_channel::<u32>(&scope, "relay", "test fixture");
        assert!(matches!(
            &scope.sources()[0].kind,
            SourceKind::Relay {
                never_reason: "test fixture"
            }
        ));
        let foreign = Stamp::on_clock_for_test(Stamp::process_epoch() ^ 2, 40);
        let domains =
            DomainMap::from([(Domain::Git, DomainMeta::live(foreign, SourceState::Ready))]);
        let snapshots = relay.snapshots();
        snapshots.publish(Some(Arc::new(7)), SourceState::Ready, domains.clone());
        // Identical data and a newer stamp still reach the reader.
        let newer = Stamp::on_clock_for_test(Stamp::process_epoch() ^ 2, 50);
        snapshots.publish(
            Some(Arc::new(7)),
            SourceState::Ready,
            DomainMap::from([(Domain::Git, DomainMeta::live(newer, SourceState::Ready))]),
        );
        let shown = handle.snapshot();
        assert_eq!(shown.data().map(|data| **data), Some(7));
        assert_eq!(shown.domains()[&Domain::Git].observed(), newer);
        assert_eq!(shown.revision(), 2);
        handle.request_domain(Request::Refresh, Domain::Github, Some(vec!["one".into()]));
        assert_eq!(relay.requested().await, Some(()));
        let demand = relay.take_demand();
        assert_eq!(demand.whole, None);
        assert_eq!(
            demand.scoped[&Domain::Github].rows,
            Some(["one".to_owned()].into())
        );
        snapshots.fail("the other process left");
        let failed = handle.snapshot();
        assert_eq!(failed.data().map(|data| **data), Some(7));
        assert_eq!(
            failed.state(),
            &SourceState::Failed("the other process left".into())
        );
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    async fn a_whole_request_is_forwarded_whole_and_named_checkouts_only_to_git() {
        let scope = TaskScope::new();
        let (git, mut git_publisher) = leaf_channel::<u32>(&scope, spec(Domain::Git));
        let (metadata, mut metadata_publisher) =
            leaf_channel::<u32>(&scope, spec(Domain::Metadata));
        let keyed = Demand {
            index: Some(Request::Recheck),
            keys: [("one".to_owned(), Request::Recheck)].into(),
            ..Demand::default()
        };
        git.forward(&keyed);
        metadata.forward(&keyed);
        assert_eq!(git_publisher.take_demand().index, Some(Request::Recheck));
        assert_eq!(metadata_publisher.take_demand(), Demand::default());
        let whole = Demand {
            whole: Some(Request::Refresh),
            ..Demand::default()
        };
        metadata.forward(&whole);
        assert_eq!(
            metadata_publisher.take_demand().whole,
            Some(Request::Refresh)
        );
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
    }
}
