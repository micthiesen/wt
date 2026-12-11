//! Host-local tmux inventory and harness session discovery.
//!
//! This source deliberately consumes the already-batched local Git source. It
//! never scans Git per session and makes a single tmux inventory request per
//! refresh. Remote inventory is composed by the host boundary above this module.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wt_core::Domain;
use wt_core::HarnessId;
use wt_harness::{ClaudePaths, HarnessService, HarnessSession, OpenCodePaths};
use wt_runtime::{
    Confirmed, DiskCache, LeafHandle, LeafPublisher, Persistence, RefreshPolicy, SourceHandle,
    SourceSnapshot, SourceSpec, SourceState, Stamp, TaskScope, leaf_channel,
};
use wt_tmux::{SessionInfo, TmuxClient, TmuxServer};
use wt_vcs::WorktreeSnapshot;

use wt_app_core::{context::AppContext, harness::AppHarness};

const INVENTORY_INTERVAL: Duration = Duration::from_secs(5);
pub use wt_app_core::session_discovery::{DiscoveredSession, SessionDiscoveries, SessionKey};

const MAX_DISCOVERY_WORKERS: usize = 4;

/// How often Claude Code's session registry and wt's hook snapshots are
/// looked at for changes. Each look is one directory listing and a stat per
/// file of two small directories; a change asks discovery for just the slot
/// it belongs to, so a session's state reaches the board in about this long
/// plus one discovery, instead of waiting for the 30 s backstop.
const SESSION_FILE_TICK: Duration = Duration::from_millis(250);

/// At most this many files of each watched directory are looked at, by
/// name; changes to the rest wait for the 30 s backstop.
const MAX_WATCHED_FILES: usize = 512;

/// A slot's session files ask for at most one discovery of it this often:
/// hooks write on every tool call of a working session.
const SLOT_FILE_INTERVAL: Duration = Duration::from_secs(1);

/// Discoveries session files asked for, held to one per slot per
/// `SLOT_FILE_INTERVAL`: a change sooner than that after the last ask waits
/// for the interval to pass, and any number of such changes are one ask.
#[derive(Default)]
struct FileAsks {
    asked: BTreeMap<String, tokio::time::Instant>,
    held: BTreeSet<String>,
}

impl FileAsks {
    /// Whether to discover `slug` now; otherwise it is held.
    fn ask(&mut self, slug: String, now: tokio::time::Instant) -> bool {
        let held = &self.held;
        self.asked
            .retain(|slug, at| held.contains(slug) || now.duration_since(*at) < SLOT_FILE_INTERVAL);
        match self.asked.entry(slug) {
            std::collections::btree_map::Entry::Occupied(asked) => {
                self.held.insert(asked.key().clone());
                false
            }
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(now);
                true
            }
        }
    }

    fn next_due(&self) -> Option<tokio::time::Instant> {
        self.held
            .iter()
            .filter_map(|slug| self.asked.get(slug))
            .min()
            .map(|at| *at + SLOT_FILE_INTERVAL)
    }

    /// The held slots whose interval has passed, asked for as of `now`.
    fn due(&mut self, now: tokio::time::Instant) -> Vec<String> {
        let asked = &mut self.asked;
        let mut due = Vec::new();
        self.held.retain(|slug| {
            let ready = asked
                .get(slug)
                .is_none_or(|at| now.duration_since(*at) >= SLOT_FILE_INTERVAL);
            if ready {
                asked.insert(slug.clone(), now);
                due.push(slug.clone());
            }
            !ready
        });
        due
    }
}

/// A file the watcher looks at: a registry entry or a hook snapshot, not
/// the hooks' per-process links (`pid-*.json`), locks or temporary files.
fn watched_file(path: &std::path::Path) -> bool {
    let Some(stem) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".json"))
    else {
        return false;
    };
    !stem.is_empty()
        && !stem.starts_with('.')
        && !stem.starts_with("pid-")
        && !stem.ends_with(".tmp")
        && !stem.ends_with(".lock")
}

/// Changed files under the watched session directories, gathered between
/// looks: a burst of writes to one file is one entry, and a discovery pass
/// that is still running when more arrive takes them all at its end.
#[derive(Clone)]
struct SessionFiles {
    changed: std::sync::Arc<std::sync::Mutex<BTreeSet<std::path::PathBuf>>>,
    notify: std::sync::Arc<tokio::sync::Notify>,
    registry: std::path::PathBuf,
}

impl SessionFiles {
    /// Look at the `*.json` files of `registry` (Claude Code's
    /// `~/.claude/sessions`) and `hooks` (wt's hook snapshots) every
    /// `SESSION_FILE_TICK` on a thread of its own, until `cancel`.
    fn watch(
        cancel: CancellationToken,
        registry: std::path::PathBuf,
        hooks: std::path::PathBuf,
        tick: Duration,
    ) -> Self {
        let files = Self {
            changed: Default::default(),
            notify: Default::default(),
            registry: registry.clone(),
        };
        let shared = files.clone();
        let started = std::thread::Builder::new()
            .name("wt-session-files".into())
            .spawn(move || {
                let mut seen =
                    BTreeMap::<std::path::PathBuf, Option<wt_ops::host_facts::FileSignature>>::new(
                    );
                let mut first = true;
                let mut warned = BTreeSet::new();
                while !cancel.is_cancelled() {
                    let mut now = BTreeMap::new();
                    for dir in [&registry, &hooks] {
                        let mut paths: Vec<_> = std::fs::read_dir(dir)
                            .into_iter()
                            .flatten()
                            .flatten()
                            .map(|entry| entry.path())
                            .filter(|path| watched_file(path))
                            .collect();
                        if paths.len() > MAX_WATCHED_FILES {
                            // By name, so the same files are looked at each time.
                            paths.sort();
                            paths.truncate(MAX_WATCHED_FILES);
                            if warned.insert(dir.clone()) {
                                tracing::warn!(dir = %dir.display(), limit = MAX_WATCHED_FILES, "too many session files to watch; the rest refresh on the 30 s backstop");
                            }
                        }
                        for path in paths {
                            let signature = wt_ops::host_facts::FileSignature::of(&path);
                            now.insert(path, signature);
                        }
                    }
                    let changed: Vec<_> = now
                        .iter()
                        .filter(|(path, signature)| seen.get(*path) != Some(signature))
                        .map(|(path, _)| path.clone())
                        .chain(seen.keys().filter(|path| !now.contains_key(*path)).cloned())
                        .collect();
                    seen = now;
                    if !first && !changed.is_empty() {
                        if let Ok(mut pending) = shared.changed.lock() {
                            pending.extend(changed);
                        }
                        shared.notify.notify_one();
                    }
                    first = false;
                    std::thread::sleep(tick);
                }
            });
        if let Err(error) = started {
            tracing::warn!(%error, "cannot watch Claude session files; sessions refresh on the 30 s backstop");
        }
        files
    }

    fn take(&self) -> BTreeSet<std::path::PathBuf> {
        self.changed
            .lock()
            .map(|mut changed| std::mem::take(&mut *changed))
            .unwrap_or_default()
    }
}

/// What registry entries were last read to name.
#[derive(Default)]
struct RegistrySlots {
    /// The slot each entry named when last read.
    by_file: BTreeMap<std::path::PathBuf, String>,
    /// Entries already logged as naming no slot.
    unmapped: BTreeSet<std::path::PathBuf>,
}

/// The slot whose checkout holds `cwd`: the same path, or the deepest
/// checkout containing it once both are canonical (a symlinked home, a
/// session started in a subdirectory).
fn slot_for_cwd(cwd: &str, worktrees: &[WorktreeSnapshot]) -> Option<String> {
    let slug = |row: &WorktreeSnapshot| row.worktree.target.slug().to_owned();
    if let Some(row) = worktrees.iter().find(|row| row.worktree.target.path == cwd) {
        return Some(slug(row));
    }
    let canonical =
        |path: &std::path::Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let cwd = canonical(std::path::Path::new(cwd));
    worktrees
        .iter()
        .filter_map(|row| {
            let path = canonical(std::path::Path::new(&row.worktree.target.path));
            cwd.starts_with(&path)
                .then(|| (path.components().count(), slug(row)))
        })
        .max()
        .map(|(_, slug)| slug)
}

fn registry_cwd(path: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let entry = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
    entry.get("cwd")?.as_str().map(str::to_owned)
}

/// The Claude slots the changed session files belong to. A registry entry
/// names its checkout by `cwd`; one that is gone (its process exited) is the
/// slot it named when last read. A hook snapshot is named for its
/// conversation, which the last discovery tied to a slot; a conversation
/// discovery has not seen yet (after `/clear` or `/resume`) is tied by the
/// one it replaced or by its process's registry entry. A file nothing ties
/// to a slot asks for nothing: the backstop still reads it.
fn changed_slots(
    paths: &BTreeSet<std::path::PathBuf>,
    registry: &std::path::Path,
    worktrees: &[WorktreeSnapshot],
    discovered: &SessionDiscoveries,
    known: &mut RegistrySlots,
) -> BTreeSet<String> {
    let claude_slots = |id: &str| {
        discovered
            .iter()
            .filter(|entry| {
                entry.key.harness == HarnessId::Claude && entry.session.session_id == id
            })
            .map(|entry| entry.key.slug.clone())
            .collect::<Vec<_>>()
    };
    let mut slots = BTreeSet::new();
    for path in paths {
        if path.parent() == Some(registry) {
            let cwd = registry_cwd(path);
            match cwd.as_deref().and_then(|cwd| slot_for_cwd(cwd, worktrees)) {
                Some(slug) => {
                    known.unmapped.remove(path);
                    known.by_file.insert(path.clone(), slug.clone());
                    slots.insert(slug);
                }
                None => {
                    if let Some(cwd) = &cwd
                        && known.unmapped.insert(path.clone())
                    {
                        tracing::info!(entry = %path.display(), cwd, "a Claude session registry entry names no worktree slot");
                    }
                    if cwd.is_none() {
                        known.unmapped.remove(path);
                    }
                    slots.extend(known.by_file.remove(path));
                }
            }
        } else if let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) {
            let mut found = claude_slots(id);
            if found.is_empty()
                && let Some(snapshot) = path
                    .parent()
                    .and_then(|dir| wt_harness::claude_hooks::read_snapshot(dir, id))
            {
                if let Some(previous) = &snapshot.previous_session_id {
                    found = claude_slots(previous);
                }
                if found.is_empty() && snapshot.pid != 0 {
                    let entry = registry.join(format!("{}.json", snapshot.pid));
                    found.extend(
                        registry_cwd(&entry)
                            .and_then(|cwd| slot_for_cwd(&cwd, worktrees))
                            .or_else(|| known.by_file.get(&entry).cloned()),
                    );
                }
            }
            slots.extend(found);
        }
    }
    slots
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDescriptor {
    pub name: String,
    pub id: String,
    pub created_at: i64,
    pub attached_clients: u32,
    pub window_count: u32,
    pub harness_session_id: Option<String>,
    #[serde(default)]
    pub close_requested_at: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeSlot {
    pub slug: String,
    pub managed_name: Option<String>,
}

/// One tmux snapshot partitioned using the same suffix rules as the existing
/// session-name contract. `all` remains authoritative for exact liveness.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionKinds {
    pub claude: Vec<ClaudeSlot>,
    pub codex: BTreeSet<String>,
    pub opencode: BTreeSet<String>,
    #[serde(default)]
    pub pi: BTreeSet<String>,
    pub diff: BTreeSet<String>,
    pub shell: BTreeSet<String>,
    pub action: BTreeSet<String>,
    pub dev: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInventory {
    pub all: BTreeMap<String, SessionDescriptor>,
    pub kinds: SessionKinds,
    /// Exact resumed UUID by live tmux session name. This must win over a
    /// bounded recent-rollout scan for long-lived Codex sessions.
    pub harness_session_ids: BTreeMap<String, String>,
    /// Normalized terminal activity only; not transcript identity or idle proof.
    #[serde(default)]
    pub pane_activity: BTreeMap<String, String>,
    /// Sessions whose every pane has exited, which tmux keeps so their
    /// output can be read. Nothing runs in them: they are live for no
    /// routing or idleness decision, and are listed so a person can close
    /// one.
    #[serde(default)]
    pub retained: BTreeMap<String, SessionDescriptor>,
    /// Each target's recorded harness and slot conversations (`wt-store`),
    /// read with every poll so the board and discovery name the
    /// conversation a fresh start or back step moved a slot to.
    #[serde(default)]
    pub stored: BTreeMap<String, wt_store::TargetSessions>,
}

impl SessionInventory {
    /// The running tmux sessions, with the identity fields a picker row
    /// witnesses. Built from the one inventory poll the board already holds.
    pub fn live_sessions(&self) -> Vec<wt_tmux::SessionInfo> {
        self.all
            .values()
            .map(|descriptor| wt_tmux::SessionInfo {
                name: descriptor.name.clone(),
                id: descriptor.id.clone(),
                created_at: descriptor.created_at,
                attached_clients: descriptor.attached_clients,
                window_count: descriptor.window_count,
                harness_session_id: descriptor.harness_session_id.clone(),
                close_requested_at: descriptor.close_requested_at,
                close_owner: None,
            })
            .collect()
    }
}

#[derive(Clone)]
pub struct SessionCommands {
    discover: mpsc::Sender<(String, HarnessId)>,
}

impl SessionCommands {
    /// Request a history refresh for one host-local target. Returns false when
    /// the bounded command queue is full; discovery is read-only.
    pub fn discover(&self, slug: impl Into<String>, harness: HarnessId) -> bool {
        match self.discover.try_send((slug.into(), harness)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_) | mpsc::error::TrySendError::Closed(_)) => false,
        }
    }
}

pub struct SessionSources {
    pub inventory: LeafHandle<SessionInventory>,
    pub discoveries: LeafHandle<SessionDiscoveries>,
    pub commands: SessionCommands,
    /// Shared host-local Git facts, passed through without rescanning.
    pub git: SourceHandle<Vec<WorktreeSnapshot>>,
}

/// The prefix of [`wt_core::feed::FeedEvent::TerminalFailed`]'s line that a
/// resolving event names it by.
const TERMINAL_FAILED_PREFIX: &str = "Terminal command failed.";

pub fn start(
    scope: &TaskScope,
    context: &AppContext,
    git: LeafHandle<Vec<WorktreeSnapshot>>,
) -> SessionSources {
    let app = AppHarness::new(context);
    let tmux = TmuxClient::new(
        context.processes.clone(),
        TmuxServer::named(context.config.tmux.socket.clone()).with_cwd(context.home.clone()),
    );
    let (inventory, inventory_publisher) = leaf_channel(
        scope,
        SourceSpec {
            name: "session-inventory",
            domain: Domain::Sessions,
            persistence: Persistence::Never("live process state"),
            policy: RefreshPolicy::default(),
        },
    );
    spawn_inventory(
        scope,
        tmux,
        context.database.clone(),
        context.config.paths.cache_root.join("locks"),
        inventory_publisher,
    );

    // Last known discoveries are shown at launch; automations still require a
    // live discovery pass (`confirmed()`) before treating a slug as idle.
    let (discoveries, publisher) = leaf_channel(
        scope,
        SourceSpec {
            name: "session-discoveries",
            domain: Domain::Sessions,
            persistence: Persistence::Disk(DiskCache::new(&context.caches)),
            policy: RefreshPolicy::default(),
        },
    );
    let (requests, request_rx) = mpsc::channel(32);
    let service = HarnessService::new(
        ClaudePaths::new(&context.home, &context.config.paths.cache_root),
        wt_app_core::harness::codex_paths(&context.home, &context.config.paths.cache_root),
        OpenCodePaths::new(&context.home, &context.config.paths.cache_root),
        wt_app_core::harness::pi_paths(&context.home, &context.config.paths.cache_root),
        context.processes.clone(),
        TmuxClient::new(
            context.processes.clone(),
            TmuxServer::named(context.config.tmux.socket.clone()).with_cwd(context.home.clone()),
        ),
    );
    spawn_discoveries(
        scope,
        app,
        service,
        context.cancellation.clone(),
        DiscoveryInputs {
            git: git.clone(),
            inventory: inventory.clone(),
            files: // Claude Code's registry and wt's own hook snapshots: the two
        // places a Claude session's state changes.
        Some(SessionFiles::watch(
            scope.token(),
            ClaudePaths::new(&context.home, &context.config.paths.cache_root).sessions_dir(),
            wt_harness::claude_hooks::hook_state_dir(&context.config.paths.cache_root),
            SESSION_FILE_TICK,
        )),
        },
        publisher,
        request_rx,
    );

    SessionSources {
        inventory,
        discoveries,
        commands: SessionCommands { discover: requests },
        git: git.view(),
    }
}

fn spawn_inventory(
    scope: &TaskScope,
    tmux: TmuxClient,
    database: wt_app_core::database::Database,
    lock_dir: std::path::PathBuf,
    mut publisher: LeafPublisher<SessionInventory>,
) {
    let cancel = scope.token();
    scope.spawn(async move {
        let mut previous: Option<SessionInventory> = None;
        let mut failed_panes = BTreeSet::new();
        let mut healthy = false;
        let mut stored = BTreeMap::new();
        let mut requests = tokio::time::interval(INVENTORY_INTERVAL);
        requests.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            // A read someone asked for is published even when nothing
            // changed: its newer stamp is what settles a pending change
            // that names the sessions (an action that started none).
            let asked = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = requests.tick() => false,
                requested = publisher.requested() => if requested.is_none() { break; } else { true },
            };
            let observed = Stamp::now();
            let fetched = async {
                let mut sessions = tmux.list_sessions(&cancel).await?;
                wt_harness::close_marker::resolve(&mut sessions, &lock_dir);
                let panes = if sessions.is_empty() { Vec::new() } else { tmux.list_all_panes(&cancel).await? };
                Ok::<_, wt_tmux::TmuxError>((sessions, panes))
            }.await;
            if cancel.is_cancelled() {
                break;
            }
            match fetched {
                Ok((sessions, panes)) => {
                    let now_failed = panes.iter().filter(|pane| pane.dead)
                        .map(|pane| (pane.id.clone(), pane.pid, pane.session_name.clone())).collect::<BTreeSet<_>>();
                    for pane in panes.iter().filter(|pane| pane.dead && !failed_panes.contains(&(pane.id.clone(), pane.pid, pane.session_name.clone()))) {
                        wt_app_core::feeds::record(&pane.session_name, None, wt_core::feed::FeedEvent::TerminalFailed);
                    }
                    // A failed pane that runs again (F12, Enter) or is gone
                    // takes its line off the attention feed.
                    for (_, _, session) in failed_panes.difference(&now_failed) {
                        if !now_failed.iter().any(|(_, _, failed)| failed == session) {
                            tracing::info!(target: "wt_attention",
                                event_channel = crate::activity_source::RESOLVED_CHANNEL,
                                event_source = %session,
                                event_text = TERMINAL_FAILED_PREFIX,
                                "terminal command failure resolved");
                        }
                    }
                    failed_panes = now_failed;
                    let mut inventory = running_session_inventory(sessions, &panes);
                    // An unreadable store keeps what was last read: it only
                    // names conversations and harnesses, never liveness.
                    match database.call(|store| Ok(store.read_target_sessions()?)).await {
                        Ok(read) => stored = read,
                        Err(error) => tracing::warn!("read recorded session choices: {error:#}"),
                    }
                    inventory.stored = stored.clone();
                    if previous.as_ref() != Some(&inventory) || !healthy || asked {
                        previous = Some(inventory.clone());
                        publisher.publish_live(inventory, observed);
                    }
                    healthy = true;
                }
                Err(error) => {
                    healthy = false;
                    // Preserve last-known sessions while making uncertainty
                    // visible to consumers that make lifecycle decisions.
                    publisher.set_state(SourceState::Failed(
                        format!("tmux session inventory: {error}").into(),
                    ));
                }
            }
        }
    });
}

fn running_session_inventory(
    sessions: Vec<SessionInfo>,
    panes: &[wt_tmux::PaneInfo],
) -> SessionInventory {
    let live = panes
        .iter()
        .filter(|pane| !pane.dead)
        .map(|pane| pane.session_name.as_str())
        .collect::<BTreeSet<_>>();
    let (running, exited): (Vec<_>, Vec<_>) = sessions
        .into_iter()
        .partition(|session| live.contains(session.name.as_str()));
    let mut inventory = classify_sessions(running);
    inventory.retained = exited
        .into_iter()
        // A session listed with no pane at all ended between the two reads.
        .filter(|session| panes.iter().any(|pane| pane.session_name == session.name))
        .map(|session| {
            (
                session.name.clone(),
                SessionDescriptor {
                    name: session.name,
                    id: session.id,
                    created_at: session.created_at,
                    attached_clients: session.attached_clients,
                    window_count: session.window_count,
                    harness_session_id: session.harness_session_id,
                    close_requested_at: session.close_requested_at,
                },
            )
        })
        .collect();
    for name in inventory.all.keys() {
        let mut candidates = panes
            .iter()
            .filter(|pane| pane.session_name == *name && !pane.dead);
        if let Some(pane) = candidates.next()
            && candidates.next().is_none()
            && name.ends_with("-codex")
            && let Some(state) = codex_terminal_activity(&pane.title)
        {
            inventory.pane_activity.insert(name.clone(), state.into());
        }
    }
    inventory
}

/// Codex's explicit terminal activity prefixes (status_surfaces.rs). Absence
/// is not idle proof: users may disable/customize titles or animations.
fn codex_terminal_activity(title: &str) -> Option<&'static str> {
    if ["[ ! ] Action Required", "[ . ] Action Required"]
        .iter()
        .any(|prefix| {
            title == *prefix
                || title
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with(' '))
        })
    {
        return Some("asking");
    }
    let (first, rest) = title.split_once(' ')?;
    (!rest.is_empty() && ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"].contains(&first))
        .then_some("working")
}

fn classify_sessions(sessions: Vec<SessionInfo>) -> SessionInventory {
    let mut result = SessionInventory::default();
    for session in sessions {
        let name = session.name.clone();
        if let Some(id) = session.harness_session_id.as_ref() {
            result.harness_session_ids.insert(name.clone(), id.clone());
        }
        result.all.insert(
            name.clone(),
            SessionDescriptor {
                name: name.clone(),
                id: session.id,
                created_at: session.created_at,
                attached_clients: session.attached_clients,
                window_count: session.window_count,
                harness_session_id: session.harness_session_id,
                close_requested_at: session.close_requested_at,
            },
        );
        if let Some((slug, managed_name)) = name.rsplit_once('~')
            && !slug.is_empty()
        {
            result.kinds.claude.push(ClaudeSlot {
                slug: slug.to_owned(),
                managed_name: Some(managed_name.to_owned()),
            });
            continue;
        }
        if let Some((slug, _)) = strip_kind_suffix(&name) {
            match name.strip_prefix(slug).unwrap_or_default() {
                "-codex" => {
                    result.kinds.codex.insert(slug.to_owned());
                }
                "-pi" => {
                    result.kinds.pi.insert(slug.to_owned());
                }
                "-opencode" => {
                    result.kinds.opencode.insert(slug.to_owned());
                }
                "-diff" => {
                    result.kinds.diff.insert(slug.to_owned());
                }
                "-shell" => {
                    result.kinds.shell.insert(slug.to_owned());
                }
                "-action" => {
                    result.kinds.action.insert(slug.to_owned());
                }
                "-dev" => {
                    result.kinds.dev.insert(slug.to_owned());
                }
                _ => {
                    result.kinds.claude.push(ClaudeSlot {
                        slug: name,
                        managed_name: None,
                    });
                }
            }
        } else {
            result.kinds.claude.push(ClaudeSlot {
                slug: name,
                managed_name: None,
            });
        }
    }
    result
        .kinds
        .claude
        .sort_by(|a, b| (&a.slug, &a.managed_name).cmp(&(&b.slug, &b.managed_name)));
    result
}

fn strip_kind_suffix(name: &str) -> Option<(&str, &'static str)> {
    [
        "-opencode",
        "-codex",
        "-pi",
        "-action",
        "-shell",
        "-diff",
        "-dev",
    ]
    .into_iter()
    .find_map(|suffix| {
        name.strip_suffix(suffix)
            .filter(|slug| !slug.is_empty())
            .map(|slug| (slug, suffix))
    })
}

struct DiscoveryInputs {
    git: LeafHandle<Vec<WorktreeSnapshot>>,
    inventory: LeafHandle<SessionInventory>,
    /// The watched session files, when this host watches them.
    files: Option<SessionFiles>,
}

fn confirm_discovery_inputs(
    git: &LeafHandle<Vec<WorktreeSnapshot>>,
    inventory: &LeafHandle<SessionInventory>,
    git_snapshot: &SourceSnapshot<Vec<WorktreeSnapshot>>,
    inventory_snapshot: &SourceSnapshot<SessionInventory>,
) -> Option<(
    Confirmed<Vec<WorktreeSnapshot>>,
    Confirmed<SessionInventory>,
)> {
    if matches!(git_snapshot.state(), SourceState::Failed(_))
        || matches!(inventory_snapshot.state(), SourceState::Failed(_))
    {
        return None;
    }
    Some((
        git.confirm(git_snapshot)?,
        inventory.confirm(inventory_snapshot)?,
    ))
}

fn no_discovery_publication(
    git_observed: Stamp,
    inventory_observed: Stamp,
    previous_discovery: Option<(Stamp, SourceState)>,
) -> (Stamp, SourceState) {
    let inputs = git_observed.earliest(inventory_observed);
    previous_discovery.map_or((inputs, SourceState::Ready), |(previous, state)| {
        (previous.earliest(inputs), state)
    })
}

fn discovery_result_state(errors: &[String]) -> SourceState {
    if errors.is_empty() {
        SourceState::Ready
    } else {
        SourceState::Failed(errors.join("; ").into())
    }
}

fn spawn_discoveries(
    scope: &TaskScope,
    app: AppHarness,
    service: HarnessService,
    cancel: CancellationToken,
    inputs: DiscoveryInputs,
    mut publisher: LeafPublisher<SessionDiscoveries>,
    mut requests: mpsc::Receiver<(String, HarnessId)>,
) {
    let DiscoveryInputs {
        git,
        inventory,
        files,
    } = inputs;
    let scope_cancel = scope.token();
    scope.spawn(async move {
        let mut git_updates = git.subscribe();
        let mut inventory_updates = inventory.subscribe();
        let mut prior_inventory = None::<SessionInventory>;
        let mut prior_targets = None;
        let mut data = SessionDiscoveries::new();
        let mut has_published = false;
        let mut force_refresh = false;
        // When a read was last asked for, until a pass with nothing to
        // discover has published inputs read after it.
        let mut asked_at = None::<Stamp>;
        let mut pending = BTreeSet::<(String, HarnessId)>::new();
        // Start of the discovery pass that produced `data`. A liveness-only
        // republish keeps it: liveness is not a newer discovery.
        let mut discovered_at = Stamp::now();
        let mut discovery_state = SourceState::Ready;
        let mut backstop = tokio::time::interval(Duration::from_secs(30));
        backstop.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut registry_slots = RegistrySlots::default();
        let mut file_asks = FileAsks::default();
        loop {
            let files_changed = async {
                match &files {
                    Some(files) => files.notify.notified().await,
                    None => std::future::pending().await,
                }
            };
            let held_due = file_asks.next_due();
            let held_ready = async {
                match held_due {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = scope_cancel.cancelled() => break,
                _ = cancel.cancelled() => break,
                () = files_changed => {
                    if let Some(files) = &files {
                        let git_snapshot = git_updates.borrow().clone();
                        let rows = git_snapshot.data().map(|rows| rows.as_slice()).unwrap_or_default();
                        let now = tokio::time::Instant::now();
                        for slug in changed_slots(&files.take(), &files.registry, rows, &data, &mut registry_slots) {
                            if file_asks.ask(slug.clone(), now) {
                                pending.insert((slug, HarnessId::Claude));
                            }
                        }
                    }
                }
                () = held_ready => {
                    for slug in file_asks.due(tokio::time::Instant::now()) {
                        pending.insert((slug, HarnessId::Claude));
                    }
                }
                _ = backstop.tick() => {
                    force_refresh = true;
                }
                changed = git_updates.changed() => {
                    if changed.is_err() { break; }
                    git_updates.borrow_and_update();
                }
                changed = inventory_updates.changed() => {
                    if changed.is_err() { break; }
                    inventory_updates.borrow_and_update();
                }
                request = publisher.requested() => match request {
                    Some(()) => {
                        force_refresh = true;
                        asked_at.get_or_insert_with(Stamp::now);
                        // The inputs that can answer this ask must be read
                        // after it. A refresh of them asked just before this
                        // one can start before it is taken here, and would
                        // then never count: ask for them from here, after.
                        inventory.refresh();
                        git.request_keys(wt_runtime::Request::Refresh, Vec::<String>::new());
                    }
                    None => break,
                },
                request = requests.recv() => match request {
                    Some(request) => { pending.insert(request); }
                    None => break,
                }
            }

            let inv_snapshot = inventory_updates.borrow().clone();
            let git_snapshot = git_updates.borrow().clone();
            let Some((worktrees, inv)) =
                confirm_discovery_inputs(&git, &inventory, &git_snapshot, &inv_snapshot)
            else {
                continue;
            };

            let mut targets = app.targets(&worktrees);
            for target in &mut targets {
                target.sessions = wt_app_core::harness::target_sessions(
                    app.harness_config(),
                    &inv.stored,
                    target,
                );
            }
            let known_slugs = targets
                .iter()
                .map(|target| target.slug.clone())
                .collect::<BTreeSet<_>>();
            let inv_changed = prior_inventory.as_ref() != Some(&*inv);
            let git_changed = prior_targets.as_ref() != Some(&targets);
            if inv_changed || git_changed {
                prior_inventory = Some((*inv).clone());
                prior_targets = Some(targets.clone());
            }
            let refresh_live = force_refresh || inv_changed || git_changed;
            if refresh_live {
                pending.extend(live_discovery_requests(&inv));
            }
            claim_slug_named_sessions(&mut pending, &inv, &known_slugs, refresh_live);
            let mut liveness_changed = false;
            for entry in &mut data {
                let is_live = is_session_live(&inv, entry.key.harness, &entry.session);
                liveness_changed |= entry.session.is_live != is_live;
                // What was read of a running session (working, waiting) is
                // not true of one that has ended: read how it ended, without
                // waiting for someone to open its picker.
                if entry.session.is_live && !is_live {
                    pending.insert((entry.key.slug.clone(), entry.key.harness));
                }
                entry.session.is_live = is_live;
            }
            let by_slug = targets
                .into_iter()
                .map(|target| (target.slug.clone(), target))
                .collect::<BTreeMap<_, _>>();
            let sessions = inv.all.keys().cloned().collect::<Vec<_>>();
            let batch = std::mem::take(&mut pending);
            let mut work = batch
                .into_iter()
                .filter_map(|(slug, harness)| {
                    by_slug
                        .get(&slug)
                        .filter(|target| !target.remote)
                        .cloned()
                        .map(|target| (target, harness))
                })
                .collect::<std::collections::VecDeque<_>>();
            let has_work = !work.is_empty();
            if !has_work {
                // An asked-for pass with nothing live to discover is a
                // discovery as of its inputs, once both were read after the
                // ask: the checkout listing and the session inventory. That
                // newer stamp is what settles a pending change naming the
                // sessions. Otherwise a republish keeps the last discovery's
                // stamp: liveness is not a newer discovery.
                let answered = asked_at.filter(|asked| {
                    worktrees.listed().at_or_after(asked) == Some(true)
                        && inv.observed().at_or_after(asked) == Some(true)
                });
                if answered.is_some() {
                    asked_at = None;
                }
                if force_refresh || !has_published || liveness_changed || answered.is_some() {
                    // Discovery takes checkout paths from the listing, which
                    // is read far more often than the least active row.
                    let (observed, state) = no_discovery_publication(
                        worktrees.listed(),
                        inv.observed(),
                        has_published
                            .then(|| (discovered_at, discovery_state.clone()))
                            .filter(|_| answered.is_none()),
                    );
                    publisher.publish_live_with_state(data.clone(), observed, state.clone());
                    discovered_at = observed;
                    discovery_state = state;
                    has_published = true;
                }
                force_refresh = false;
                continue;
            }
            force_refresh = false;
            let observed = Stamp::now();
            if asked_at.is_some_and(|asked| observed.at_or_after(&asked) == Some(true)) {
                asked_at = None;
            }
            let mut join_set = tokio::task::JoinSet::new();
            let mut errors = Vec::new();
            for _ in 0..MAX_DISCOVERY_WORKERS {
                if let Some((target, harness)) = work.pop_front() {
                    spawn_discovery(
                        &mut join_set,
                        service.clone(),
                        target,
                        harness,
                        (*inv).clone(),
                        sessions.clone(),
                        scope_cancel.child_token(),
                    );
                }
            }
            while let Some(joined) = join_set.join_next().await {
                if scope_cancel.is_cancelled() || cancel.is_cancelled() {
                    break;
                }
                if let Ok((slug, harness, Ok(found))) = &joined {
                    data.retain(|entry| entry.key.slug != *slug || entry.key.harness != *harness);
                    for mut session in found.clone() {
                        session.is_live = is_session_live(&inv, *harness, &session);
                        let key = SessionKey {
                            slug: slug.clone(),
                            harness: *harness,
                            session_id: session.session_id.clone(),
                        };
                        data.push(DiscoveredSession { key, session });
                    }
                } else {
                    errors.push(match joined {
                        Ok((slug, harness, Err(error))) => format!("{slug} {harness:?}: {error}"),
                        Err(error) => format!("session discovery task: {error}"),
                        _ => unreachable!(),
                    });
                }
                if let Some((target, harness)) = work.pop_front() {
                    spawn_discovery(
                        &mut join_set,
                        service.clone(),
                        target,
                        harness,
                        (*inv).clone(),
                        sessions.clone(),
                        scope_cancel.child_token(),
                    );
                }
            }
            if !scope_cancel.is_cancelled() && !cancel.is_cancelled() {
                data.sort_by(|a, b| a.key.cmp(&b.key));
                discovered_at = observed;
                discovery_state = discovery_result_state(&errors);
                publisher.publish_live_with_state(data.clone(), observed, discovery_state.clone());
                has_published = true;
            }
        }
    });
}

/// Codex/OpenCode reuse one tmux slot across historical UUIDs. A live slot
/// without its exact identity is still busy, but proves no transcript live.
/// Claude's managed session name identifies its individual history entry.
pub fn is_session_live(
    inventory: &SessionInventory,
    harness: HarnessId,
    session: &HarnessSession,
) -> bool {
    inventory.all.contains_key(&session.tmux_session_name)
        && inventory
            .harness_session_ids
            .get(&session.tmux_session_name)
            .map_or(harness == HarnessId::Claude, |id| id == &session.session_id)
}

type DiscoveryTaskOutput = (String, HarnessId, Result<Vec<HarnessSession>, String>);

fn spawn_discovery(
    set: &mut tokio::task::JoinSet<DiscoveryTaskOutput>,
    service: HarnessService,
    target: wt_app_core::harness::AgentTarget,
    harness: HarnessId,
    inventory: SessionInventory,
    names: Vec<String>,
    cancel: CancellationToken,
) {
    set.spawn(async move {
        let name = tmux_name(&target, harness);
        let live_id = inventory.harness_session_ids.get(&name).cloned();
        let result = discover_target(&service, &target, harness, live_id, &names, &cancel).await;
        (target.slug, harness, result)
    });
}

/// A worktree literally named `one-codex` owns that tmux name as its Claude
/// primary. Do not give it to `one` merely because the suffix resembles
/// another harness's slot. The primary is queued only with the other live
/// sessions: queueing it on every pass would rediscover every live Claude
/// primary each time a single session asked for a refresh.
fn claim_slug_named_sessions(
    pending: &mut BTreeSet<(String, HarnessId)>,
    inventory: &SessionInventory,
    known_slugs: &BTreeSet<String>,
    refresh_live: bool,
) {
    for name in inventory
        .all
        .keys()
        .filter(|name| known_slugs.contains(*name))
    {
        if refresh_live {
            pending.insert((name.clone(), HarnessId::Claude));
        }
        if let Some(slug) = name.strip_suffix("-codex") {
            pending.remove(&(slug.to_owned(), HarnessId::Codex));
        }
        if let Some(slug) = name.strip_suffix("-pi") {
            pending.remove(&(slug.to_owned(), HarnessId::Pi));
        }
        if let Some(slug) = name.strip_suffix("-opencode") {
            pending.remove(&(slug.to_owned(), HarnessId::Opencode));
        }
    }
}

fn live_discovery_requests(inventory: &SessionInventory) -> BTreeSet<(String, HarnessId)> {
    let mut requests = BTreeSet::new();
    for entry in &inventory.kinds.claude {
        requests.insert((entry.slug.clone(), HarnessId::Claude));
    }
    requests.extend(
        inventory
            .kinds
            .codex
            .iter()
            .cloned()
            .map(|slug| (slug, HarnessId::Codex)),
    );
    requests.extend(
        inventory
            .kinds
            .opencode
            .iter()
            .cloned()
            .map(|slug| (slug, HarnessId::Opencode)),
    );
    requests.extend(
        inventory
            .kinds
            .pi
            .iter()
            .cloned()
            .map(|slug| (slug, HarnessId::Pi)),
    );
    requests
}

async fn discover_target(
    service: &HarnessService,
    target: &wt_app_core::harness::AgentTarget,
    harness: HarnessId,
    live_session_id: Option<String>,
    live_tmux_names: &[String],
    cancel: &CancellationToken,
) -> Result<Vec<HarnessSession>, String> {
    service
        .discover(
            harness,
            &target.discovery_request(live_session_id),
            live_tmux_names,
            cancel,
        )
        .await
        .map_err(|error| error.to_string())
}

fn tmux_name(target: &wt_app_core::harness::AgentTarget, harness: HarnessId) -> String {
    match harness {
        HarnessId::Claude => target.managed_name.as_ref().map_or_else(
            || target.slug.clone(),
            |name| format!("{}~{name}", target.slug),
        ),
        HarnessId::Codex => format!("{}-codex", target.slug),
        HarnessId::Opencode => format!("{}-opencode", target.slug),
        HarnessId::Pi => format!("{}-pi", target.slug),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(name: &str, uuid: Option<&str>) -> SessionInfo {
        SessionInfo {
            name: name.into(),
            id: "$1".into(),
            created_at: 1,
            attached_clients: 0,
            window_count: 1,
            harness_session_id: uuid.map(str::to_owned),
            close_requested_at: None,
            close_owner: None,
        }
    }

    #[test]
    fn discoveries_wait_for_confirmed_inputs_then_accept_identical_live_data() {
        let scope = TaskScope::new();
        let (git, _) = leaf_channel(
            &scope,
            SourceSpec {
                name: "test-session-git",
                domain: Domain::Git,
                persistence: Persistence::Never("test fixture"),
                policy: RefreshPolicy::default(),
            },
        );
        let (inventory, _) = leaf_channel(
            &scope,
            SourceSpec {
                name: "test-session-inventory",
                domain: Domain::Sessions,
                persistence: Persistence::Never("test fixture"),
                policy: RefreshPolicy::default(),
            },
        );
        let worktrees = Vec::<WorktreeSnapshot>::new();
        let sessions = SessionInventory::default();
        let restored_git = SourceSnapshot::test_restored(worktrees.clone(), Domain::Git, 1);
        let restored_inventory =
            SourceSnapshot::test_restored(sessions.clone(), Domain::Sessions, 1);

        assert!(
            confirm_discovery_inputs(&git, &inventory, &restored_git, &restored_inventory,)
                .is_none()
        );

        // Identical data becomes usable only after both leaves publish live.
        // This transition must start discovery even though the target values
        // themselves did not change while the cache was displayed.
        let live_git = SourceSnapshot::test_live(Some(worktrees), SourceState::Ready, Domain::Git);
        let live_inventory =
            SourceSnapshot::test_live(Some(sessions), SourceState::Ready, Domain::Sessions);
        assert!(confirm_discovery_inputs(&git, &inventory, &live_git, &live_inventory).is_some());
    }

    #[test]
    fn one_requested_slug_does_not_requeue_every_live_claude_primary() {
        let inventory = classify_sessions(vec![
            session("busy", None),
            session("quiet", None),
            session("one-codex", None),
        ]);
        let known_slugs = ["busy", "quiet", "one", "one-codex"]
            .map(str::to_owned)
            .into_iter()
            .collect::<BTreeSet<_>>();
        let requested = BTreeSet::from([("busy".to_owned(), HarnessId::Claude)]);

        let mut pending = requested.clone();
        claim_slug_named_sessions(&mut pending, &inventory, &known_slugs, false);
        assert_eq!(pending, requested);

        // A full refresh still gives the slot to the worktree that is
        // literally named like another harness's session.
        let mut pending = live_discovery_requests(&inventory);
        assert!(pending.contains(&("one".to_owned(), HarnessId::Codex)));
        claim_slug_named_sessions(&mut pending, &inventory, &known_slugs, true);
        assert_eq!(
            pending,
            ["busy", "quiet", "one-codex"]
                .map(|slug| (slug.to_owned(), HarnessId::Claude))
                .into_iter()
                .collect()
        );
    }

    #[test]
    fn no_io_republish_does_not_advance_the_discovery_witness() {
        let previous = Stamp::now();
        let failed = discovery_result_state(&["discovery transport failed".to_owned()]);
        std::thread::sleep(Duration::from_millis(3));
        let (observed, state) =
            no_discovery_publication(Stamp::now(), Stamp::now(), Some((previous, failed.clone())));
        assert_eq!(observed, previous);
        assert_eq!(state, failed);

        let successful = discovery_result_state(&[]);
        let (observed, state) = no_discovery_publication(
            Stamp::now(),
            Stamp::now(),
            Some((previous, successful.clone())),
        );
        assert_eq!(observed, previous);
        assert_eq!(state, successful);
    }

    /// A Claude registry write for one slot reaches the published
    /// discoveries within the watch bound, through a discovery of that slot,
    /// not the 30 s backstop.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_registry_write_reaches_discovery_within_the_bound() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        fn spec<T>(name: &'static str, domain: Domain) -> SourceSpec<T> {
            SourceSpec {
                name,
                domain,
                persistence: Persistence::Never("test fixture"),
                policy: RefreshPolicy::default(),
            }
        }
        let (git, git_publisher) = leaf_channel(&scope, spec("test-git", Domain::Git));
        let (inventory, inventory_publisher) =
            leaf_channel(&scope, spec("test-inventory", Domain::Sessions));
        let (discoveries, discoveries_publisher) =
            leaf_channel::<SessionDiscoveries>(&scope, spec("test-discoveries", Domain::Sessions));
        let paths = ClaudePaths::new(&fixture.ctx.home, &fixture.ctx.config.paths.cache_root);
        let registry = paths.sessions_dir();
        std::fs::create_dir_all(&registry).unwrap();
        let service = HarnessService::new(
            paths.clone(),
            wt_app_core::harness::codex_paths(
                &fixture.ctx.home,
                &fixture.ctx.config.paths.cache_root,
            ),
            OpenCodePaths::new(&fixture.ctx.home, &fixture.ctx.config.paths.cache_root),
            wt_harness::PiPaths::new(&fixture.ctx.home, &fixture.ctx.config.paths.cache_root),
            fixture.ctx.processes.clone(),
            TmuxClient::new(
                fixture.ctx.processes.clone(),
                TmuxServer::named(fixture.ctx.config.tmux.socket.clone())
                    .with_cwd(fixture.ctx.home.clone()),
            ),
        );
        let (_requests, request_rx) = mpsc::channel(4);
        spawn_discoveries(
            &scope,
            AppHarness::new(&fixture.ctx),
            service,
            fixture.ctx.cancellation.clone(),
            DiscoveryInputs {
                git: git.clone(),
                inventory: inventory.clone(),
                files: Some(SessionFiles::watch(
                    scope.token(),
                    registry.clone(),
                    wt_harness::claude_hooks::hook_state_dir(&fixture.ctx.config.paths.cache_root),
                    SESSION_FILE_TICK,
                )),
            },
            discoveries_publisher,
            request_rx,
        );
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let one = rows
            .iter()
            .find(|row| row.worktree.target.slug() == "one")
            .unwrap()
            .worktree
            .target
            .path
            .clone();
        git_publisher.publish_live(rows, Stamp::now());
        inventory_publisher.publish_live(SessionInventory::default(), Stamp::now());
        tokio::time::timeout(Duration::from_secs(5), async {
            while discoveries.confirmed().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("discoveries never loaded");
        tokio::time::sleep(SESSION_FILE_TICK * 3).await;
        let written = Stamp::now();
        let started = std::time::Instant::now();
        std::fs::write(
            registry.join(format!("{}.json", std::process::id())),
            serde_json::json!({
                "pid": std::process::id(),
                "sessionId": "00000000-0000-4000-8000-000000000001",
                "cwd": one,
                "status": "busy",
                "updatedAt": 1,
            })
            .to_string(),
        )
        .unwrap();
        // A discovery that started after the write, well before the 30 s
        // backstop: about a tick and one discovery, with room for a loaded CI
        // runner.
        tokio::time::timeout(Duration::from_secs(20), async {
            while discoveries
                .snapshot()
                .domains()
                .get(&Domain::Sessions)
                .is_none_or(|meta| meta.observed().at_or_after(&written) != Some(true))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the registry write never reached discovery");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn scheduler_waits_for_identical_live_git_before_confirming_empty_discoveries() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_scope = "session-freshness-test";
        let cache = wt_runtime::CacheStore::new(cache_dir.path().to_path_buf(), cache_scope);
        fixture.ctx.caches = cache.clone();
        let saved_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::write(
            cache_dir.path().join("test-session-git.json"),
            serde_json::to_vec(&serde_json::json!({
                "format": 1,
                "name": "test-session-git",
                "scope": cache_scope,
                "saved_at_ms": saved_at_ms,
                "data": [],
            }))
            .unwrap(),
        )
        .unwrap();

        let scope = TaskScope::new();
        let (git, mut git_publisher) = leaf_channel(
            &scope,
            SourceSpec {
                name: "test-session-git",
                domain: Domain::Git,
                persistence: Persistence::Disk(DiskCache::new(&cache)),
                policy: RefreshPolicy::default(),
            },
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while !git.snapshot().is_restored() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fixture Git cache should restore");

        let (inventory, mut inventory_publisher) = leaf_channel(
            &scope,
            SourceSpec {
                name: "test-session-inventory",
                domain: Domain::Sessions,
                persistence: Persistence::Never("test fixture"),
                policy: RefreshPolicy::default(),
            },
        );
        let (discoveries, discoveries_publisher) = leaf_channel(
            &scope,
            SourceSpec {
                name: "test-session-discoveries",
                domain: Domain::Sessions,
                persistence: Persistence::Never("test fixture"),
                policy: RefreshPolicy::default(),
            },
        );
        let service = HarnessService::new(
            ClaudePaths::new(&fixture.ctx.home, &fixture.ctx.config.paths.cache_root),
            wt_app_core::harness::codex_paths(
                &fixture.ctx.home,
                &fixture.ctx.config.paths.cache_root,
            ),
            OpenCodePaths::new(&fixture.ctx.home, &fixture.ctx.config.paths.cache_root),
            wt_harness::PiPaths::new(&fixture.ctx.home, &fixture.ctx.config.paths.cache_root),
            fixture.ctx.processes.clone(),
            TmuxClient::new(
                fixture.ctx.processes.clone(),
                TmuxServer::named(fixture.ctx.config.tmux.socket.clone())
                    .with_cwd(fixture.ctx.home.clone()),
            ),
        );
        let (request_tx, request_rx) = mpsc::channel(4);
        spawn_discoveries(
            &scope,
            AppHarness::new(&fixture.ctx),
            service,
            fixture.ctx.cancellation.clone(),
            DiscoveryInputs {
                git: git.clone(),
                inventory: inventory.clone(),
                files: None,
            },
            discoveries_publisher,
            request_rx,
        );

        inventory_publisher.publish_live(SessionInventory::default(), Stamp::now());
        request_tx
            .send(("no-such-target".into(), HarnessId::Codex))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(git.snapshot().is_restored());
        assert!(discoveries.confirmed().is_none());

        // The live Git fetch returns byte-for-byte equivalent empty data. The
        // scheduler must still process the retained request and publish a
        // live empty result because the restored input never advanced its
        // remembered target projection.
        git_publisher.publish_live(Vec::new(), Stamp::now());
        tokio::time::timeout(Duration::from_secs(3), async {
            while discoveries.confirmed().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("confirmed identical Git input should resume discovery");
        assert!(discoveries.confirmed().unwrap().is_empty());

        let previous_revision = discoveries.snapshot().revision();
        assert!(discoveries.refresh());
        tokio::time::timeout(Duration::from_secs(3), async {
            while discoveries.snapshot().revision() <= previous_revision {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("manual refresh should reach the discovery source");

        // A refresh of the inputs asked just before the discoveries' own can
        // be read before the discoveries take theirs, and would never count
        // as newer. The discoveries ask for their inputs themselves, after
        // the ask, and publish once both were read after it.
        while git_publisher.take_demand() != wt_runtime::Demand::default()
            || inventory_publisher.take_demand() != wt_runtime::Demand::default()
        {}
        inventory_publisher.publish_live(SessionInventory::default(), Stamp::now());
        git_publisher.publish_live(Vec::new(), Stamp::now());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let asked = Stamp::now();
        assert!(discoveries.refresh());
        tokio::time::timeout(Duration::from_secs(3), inventory_publisher.requested())
            .await
            .expect("the discoveries did not ask for the session inventory");
        tokio::time::timeout(Duration::from_secs(3), git_publisher.requested())
            .await
            .expect("the discoveries did not ask for the checkout listing");
        inventory_publisher.publish_live(SessionInventory::default(), Stamp::now());
        git_publisher.publish_live(Vec::new(), Stamp::now());
        tokio::time::timeout(Duration::from_secs(3), async {
            while discoveries
                .snapshot()
                .domains()
                .get(&Domain::Sessions)
                .is_none_or(|meta| meta.observed().at_or_after(&asked) != Some(true))
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the discoveries never published a read newer than the ask");

        scope.shutdown(Duration::from_secs(1)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[test]
    fn a_changed_session_file_asks_for_just_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("sessions");
        let hooks = dir.path().join("hooks");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::create_dir_all(&hooks).unwrap();
        let row = |slug: &str| WorktreeSnapshot {
            worktree: wt_vcs::WorktreeRecord {
                target: wt_core::local_worktree_target(
                    slug,
                    format!("b/{slug}"),
                    format!("/w/{slug}"),
                ),
                is_main: false,
                head_sha: None,
                detached: false,
                kind: wt_vcs::RepositoryKind::LinkedWorktree,
                locked: false,
                prunable: false,
                git_dir: None,
                common_dir: None,
            },
            status: None,
            error: None,
        };
        let worktrees = [row("one"), row("two")];
        let entry = registry.join("42.json");
        std::fs::write(&entry, r#"{"pid":42,"cwd":"/w/two","status":"idle"}"#).unwrap();
        let snapshot = hooks.join("conv-1.json");
        let discovered = vec![DiscoveredSession {
            key: SessionKey {
                slug: "one".into(),
                harness: HarnessId::Claude,
                session_id: "conv-1".into(),
            },
            session: HarnessSession {
                display_name: "one".into(),
                session_id: "conv-1".into(),
                tmux_session_name: "one".into(),
                last_active_ms: None,
                is_live: true,
                extras: Default::default(),
            },
        }];
        let mut known = RegistrySlots::default();
        let slots = changed_slots(
            &[entry.clone(), snapshot, hooks.join("stranger.json")].into(),
            &registry,
            &worktrees,
            &discovered,
            &mut known,
        );
        assert_eq!(slots, ["one".to_owned(), "two".to_owned()].into());
        // The process exited and its entry is gone: the slot it named.
        std::fs::remove_file(&entry).unwrap();
        let slots = changed_slots(
            &[entry].into(),
            &registry,
            &worktrees,
            &discovered,
            &mut known,
        );
        assert_eq!(slots, ["two".to_owned()].into());

        // After `/clear` the conversation is one discovery has not seen: the
        // snapshot names the one it replaced, or only its process, whose
        // registry entry names the checkout through a symlink.
        let cleared = hooks.join("conv-2.json");
        std::fs::write(
            &cleared,
            r#"{"sessionId":"conv-2","pid":43,"previousSessionId":"conv-1"}"#,
        )
        .unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut three = row("three");
        three.worktree.target.path = real.to_string_lossy().into_owned();
        let worktrees = [row("one"), row("two"), three];
        std::fs::write(
            registry.join("44.json"),
            serde_json::json!({"pid": 44, "cwd": link.join("sub")}).to_string(),
        )
        .unwrap();
        let resumed = hooks.join("conv-3.json");
        std::fs::write(&resumed, r#"{"sessionId":"conv-3","pid":44}"#).unwrap();
        for (path, slot) in [(cleared, "one"), (resumed, "three")] {
            assert_eq!(
                changed_slots(
                    &[path].into(),
                    &registry,
                    &worktrees,
                    &discovered,
                    &mut known
                ),
                [slot.to_owned()].into()
            );
        }
        // A registry entry for a checkout wt does not manage asks for nothing.
        let stranger = registry.join("45.json");
        std::fs::write(&stranger, r#"{"pid":45,"cwd":"/elsewhere"}"#).unwrap();
        assert!(
            changed_slots(
                &[stranger.clone()].into(),
                &registry,
                &worktrees,
                &discovered,
                &mut known
            )
            .is_empty()
        );
        assert!(known.unmapped.contains(&stranger));
    }

    #[tokio::test(start_paused = true)]
    async fn session_files_ask_for_a_slot_at_most_once_a_second() {
        let mut asks = FileAsks::default();
        let start = tokio::time::Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(asks.ask("one".into(), at(0)));
        assert!(asks.ask("two".into(), at(100)));
        // A working session's hooks write on every tool call.
        for ms in (50..1000).step_by(50) {
            assert!(!asks.ask("one".into(), at(ms)));
        }
        assert_eq!(asks.next_due(), Some(at(1000)));
        assert!(asks.due(at(999)).is_empty());
        assert_eq!(asks.due(at(1000)), ["one"]);
        assert_eq!(asks.next_due(), None);
        // Asked again at 1000, so a write at 1500 waits until 2000.
        assert!(!asks.ask("one".into(), at(1500)));
        assert_eq!(asks.next_due(), Some(at(2000)));
        // A quiet slot is asked for at once.
        assert!(asks.ask("two".into(), at(1500)));
    }

    /// The watcher's CPU with 60 registry entries and 200 hook snapshots
    /// while 5 sessions work. A measurement, not a check: run with
    /// `--ignored --nocapture`.
    #[test]
    #[ignore = "measurement"]
    fn session_file_watch_cpu() {
        fn cpu_ms() -> u64 {
            let out = std::process::Command::new("ps")
                .args(["-o", "time=", "-p", &std::process::id().to_string()])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            let (minutes, seconds) = text.trim().rsplit_once(':').unwrap();
            let minutes = minutes.rsplit(':').next().unwrap().parse::<f64>().unwrap();
            ((minutes * 60.0 + seconds.parse::<f64>().unwrap()) * 1000.0) as u64
        }
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("sessions");
        let hooks = dir.path().join("hooks");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::create_dir_all(&hooks).unwrap();
        for pid in 0..60 {
            std::fs::write(registry.join(format!("{pid}.json")), "{}").unwrap();
        }
        for id in 0..200 {
            std::fs::write(hooks.join(format!("conv-{id}.json")), "{}").unwrap();
        }
        let phase = |watch: bool| {
            let cancel = CancellationToken::new();
            let files = watch.then(|| {
                SessionFiles::watch(
                    cancel.clone(),
                    registry.clone(),
                    hooks.clone(),
                    SESSION_FILE_TICK,
                )
            });
            let before = cpu_ms();
            let started = std::time::Instant::now();
            let mut n = 0u64;
            // Five working sessions: a hook write each every 50 ms, a
            // registry write each every 500 ms.
            while started.elapsed() < Duration::from_secs(10) {
                for session in 0..5 {
                    std::fs::write(hooks.join(format!("conv-{session}.json")), n.to_string())
                        .unwrap();
                    if n.is_multiple_of(10) {
                        std::fs::write(registry.join(format!("{session}.json")), n.to_string())
                            .unwrap();
                    }
                }
                n += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            let used = cpu_ms() - before;
            if let Some(files) = files {
                assert!(!files.take().is_empty());
            }
            cancel.cancel();
            used
        };
        let writers = phase(false);
        let watched = phase(true);
        println!(
            "10 s: writers alone {writers} ms CPU, with the watcher {watched} ms; the watcher about {} ms ({:.2}% of a core)",
            watched.saturating_sub(writers),
            watched.saturating_sub(writers) as f64 / 100.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_burst_of_session_file_writes_is_seen_once_and_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("sessions");
        let hooks = dir.path().join("hooks");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(registry.join("1.json"), "{}").unwrap();
        let cancel = CancellationToken::new();
        let files = SessionFiles::watch(
            cancel.clone(),
            registry.clone(),
            hooks.clone(),
            SESSION_FILE_TICK,
        );
        // The first look is the baseline: what was there reports nothing.
        tokio::time::sleep(SESSION_FILE_TICK * 3).await;
        assert!(files.take().is_empty());
        let started = std::time::Instant::now();
        for write in 0..200 {
            std::fs::write(registry.join("1.json"), format!("{{\"n\":{write}}}")).unwrap();
            std::fs::write(hooks.join("conv.json"), format!("{{\"n\":{write}}}")).unwrap();
            // What the hooks write beside a snapshot is not a change to it.
            for other in ["pid-7.json", "conv.lock", "conv.7.tmp", "conv.json.tmp"] {
                std::fs::write(hooks.join(other), format!("{write}")).unwrap();
            }
        }
        tokio::time::timeout(Duration::from_secs(2), files.notify.notified())
            .await
            .expect("a write was not seen within the bound");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        tokio::time::sleep(SESSION_FILE_TICK * 2).await;
        // Two hundred writes to each of two files are two changed paths.
        assert_eq!(
            files.take(),
            [registry.join("1.json"), hooks.join("conv.json")].into()
        );
        cancel.cancel();
    }

    #[test]
    fn codex_terminal_status_is_presentation_only_and_requires_explicit_markers() {
        for spinner in ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"] {
            assert_eq!(
                codex_terminal_activity(&format!("{spinner} task | project")),
                Some("working")
            );
        }
        for title in ["[ ! ] Action Required | task", "[ . ] Action Required"] {
            assert_eq!(codex_terminal_activity(title), Some("asking"));
        }
        for title in [
            "",
            "Ready",
            "Working on a task",
            "task | project",
            "_ task",
            "[ ! ] Action Requiredness",
            "⠋",
        ] {
            assert_eq!(codex_terminal_activity(title), None);
        }
    }

    #[test]
    fn retained_failed_panes_are_not_running_agents() {
        let pane = wt_tmux::PaneInfo {
            title: String::new(),
            id: "%1".into(),
            session_name: "branch-codex".into(),
            window_id: "@1".into(),
            window_index: 0,
            index: 0,
            active: true,
            pid: Some(42),
            current_path: "/tmp/branch".into(),
            width: 80,
            height: 24,
            dead: true,
        };
        let failed = running_session_inventory(
            vec![session("branch-codex", Some("old"))],
            std::slice::from_ref(&pane),
        );
        assert!(failed.all.is_empty());
        assert!(failed.kinds.codex.is_empty());
        assert!(failed.harness_session_ids.is_empty());
        let retried = running_session_inventory(
            vec![session("branch-codex", Some("new"))],
            &[wt_tmux::PaneInfo {
                dead: false,
                ..pane
            }],
        );
        assert!(retried.kinds.codex.contains("branch"));
        assert_eq!(retried.harness_session_ids["branch-codex"], "new");
    }

    /// A shell whose process exited is kept by tmux for reading. It runs
    /// nothing, so it is live for no decision, but a person can close it
    /// and has to be shown it for that.
    #[test]
    fn an_exited_terminal_is_listed_apart_from_the_running_ones() {
        let pane = |session: &str, dead: bool| wt_tmux::PaneInfo {
            title: String::new(),
            id: format!("%{session}"),
            session_name: session.into(),
            window_id: "@1".into(),
            window_index: 0,
            index: 0,
            active: true,
            pid: Some(42),
            current_path: "/tmp/branch".into(),
            width: 80,
            height: 24,
            dead,
        };
        let inventory = running_session_inventory(
            vec![
                session("branch-shell", None),
                session("branch-diff", None),
                // Listed, then gone before its panes were read.
                session("branch-codex", None),
            ],
            &[pane("branch-shell", true), pane("branch-diff", false)],
        );
        assert_eq!(
            inventory.all.keys().collect::<Vec<_>>(),
            ["branch-diff"],
            "an exited pane counted as running"
        );
        assert!(inventory.kinds.shell.is_empty());
        assert_eq!(
            inventory.retained.keys().collect::<Vec<_>>(),
            ["branch-shell"]
        );
        assert_eq!(inventory.retained["branch-shell"].name, "branch-shell");
    }

    #[test]
    fn stable_harness_slot_without_uuid_does_not_make_its_entire_history_live() {
        for harness in [HarnessId::Codex, HarnessId::Opencode, HarnessId::Pi] {
            let name = format!("branch-{}", harness.as_str());
            let mut inventory = classify_sessions(vec![session(&name, None)]);
            let history = ["old", "current"].map(|id| HarnessSession {
                display_name: id.into(),
                session_id: id.into(),
                tmux_session_name: name.clone(),
                last_active_ms: None,
                is_live: false,
                extras: Default::default(),
            });
            assert!(
                history
                    .iter()
                    .all(|entry| !is_session_live(&inventory, harness, entry))
            );
            assert!(
                inventory.all.contains_key(&name),
                "unknown slot must remain busy for safety"
            );
            inventory.harness_session_ids.insert(name, "current".into());
            assert!(!is_session_live(&inventory, harness, &history[0]));
            assert!(is_session_live(&inventory, harness, &history[1]));
        }
    }

    #[test]
    fn partitions_names_and_retains_exact_resumed_uuid() {
        let inventory = classify_sessions(vec![
            session("main", None),
            session("main-manager", None),
            session("branch-codex", Some("old-rollout-id")),
            session("branch-opencode", None),
            session("branch-pi", Some("pi-session-id")),
            session("branch~review", None),
            session("branch-shell", None),
            session("branch-action", None),
            session("branch-dev", None),
        ]);
        assert_eq!(
            inventory.kinds.claude,
            vec![
                ClaudeSlot {
                    slug: "branch".into(),
                    managed_name: Some("review".into())
                },
                ClaudeSlot {
                    slug: "main".into(),
                    managed_name: None
                },
                ClaudeSlot {
                    slug: "main-manager".into(),
                    managed_name: None
                }
            ]
        );
        assert!(inventory.kinds.codex.contains("branch"));
        assert!(inventory.kinds.opencode.contains("branch"));
        assert!(inventory.kinds.pi.contains("branch"));
        assert!(live_discovery_requests(&inventory).contains(&("branch".into(), HarnessId::Pi)));
        assert!(inventory.kinds.shell.contains("branch"));
        assert!(inventory.kinds.action.contains("branch"));
        assert!(inventory.kinds.dev.contains("branch"));
        assert_eq!(
            inventory
                .harness_session_ids
                .get("branch-codex")
                .map(String::as_str),
            Some("old-rollout-id")
        );
        let json = serde_json::to_string(&inventory).unwrap();
        assert_eq!(
            serde_json::from_str::<SessionInventory>(&json).unwrap(),
            inventory
        );
    }

    #[test]
    fn named_claude_is_split_at_last_separator_and_suffix_priority_is_longest_first() {
        let inventory = classify_sessions(vec![
            session("feature-with-dashes~review-v2", None),
            session("slug-opencode", None),
        ]);
        assert_eq!(inventory.kinds.claude[0].slug, "feature-with-dashes");
        assert_eq!(
            inventory.kinds.claude[0].managed_name.as_deref(),
            Some("review-v2")
        );
        assert!(inventory.kinds.opencode.contains("slug"));
    }

    #[tokio::test(start_paused = true)]
    async fn session_discoveries_meet_the_persisted_source_contract() {
        let sample: SessionDiscoveries = vec![DiscoveredSession {
            key: SessionKey {
                slug: "feature-one".into(),
                harness: HarnessId::Claude,
                session_id: "0b5c6a8e-3f0d-4c1e-9d55-1f2a7c9e4b10".into(),
            },
            session: HarnessSession {
                display_name: "Fix the restack prompt".into(),
                session_id: "0b5c6a8e-3f0d-4c1e-9d55-1f2a7c9e4b10".into(),
                tmux_session_name: "feature-one".into(),
                last_active_ms: Some(1_760_000_000_000),
                is_live: true,
                extras: wt_harness::HarnessExtras {
                    derived_state: Some(wt_harness::DerivedState::Idle),
                    session_summary: Some("Restack prompt fixed".into()),
                    context_percent: Some(42),
                    ..Default::default()
                },
            },
        }];
        wt_runtime::conformance::persisted_source(
            "session-discoveries",
            wt_core::Domain::Sessions,
            sample,
        )
        .await;
    }
}
