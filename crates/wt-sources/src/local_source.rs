//! Git facts and durable presentation state have independent invalidation.
//! Editing a title or status must not respawn Git across the whole fleet.
use std::{collections::BTreeSet, sync::Arc, time::Duration};

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use wt_config::Config;
use wt_core::Domain;
use wt_runtime::{
    DerivedPublisher, DiskCache, KeyedPolicy, KeyedReader, LeafHandle, Persistence, RefreshPolicy,
    SourceHandle, SourceSnapshot, SourceSpec, SourceState, TaskScope, derived_channel,
    start_keyed_source, start_source,
};
use wt_tui::Board;
use wt_vcs::{GitRepository, GitStatus, WorktreeRecord, WorktreeSnapshot};

use crate::{freshness, inventory};
use wt_app_core::context::AppContext;

pub type Metadata = (Value, BTreeSet<String>);

pub struct LocalSources {
    pub board: SourceHandle<Board>,
    pub metadata: LeafHandle<Metadata>,
    pub git: LeafHandle<Vec<WorktreeSnapshot>>,
    pub edits: SourceHandle<std::collections::BTreeMap<String, i64>>,
    /// The checkout the terminal shows, by Git leaf key, with the terminal's
    /// key count. While one is set it is reread (`reread_selected`).
    pub selected: tokio::sync::watch::Sender<Option<(String, u64)>>,
    /// The selected row's diff stat rereads, for `git_presentation`.
    pub diff: DiffRereads,
}

/// How often the checkout on screen is first read again. What no detector
/// sees, an edit below a checkout's top level, otherwise waits for the
/// rolling backstop (60 s).
pub const SELECTED_REREAD: Duration = Duration::from_secs(5);
/// The longest spacing the reread backs off to while the row stays the same
/// and no key is pressed.
pub const SELECTED_REREAD_IDLE: Duration = Duration::from_secs(60);

/// The spacing after a reread: doubled while the row it showed is what the
/// one before showed, back to the start on a change.
fn next_reread(spacing: Duration, unchanged: bool) -> Duration {
    if unchanged {
        (spacing * 2).min(SELECTED_REREAD_IDLE)
    } else {
        SELECTED_REREAD
    }
}

/// How the selected row's reread asks for that row's diff stat again, and
/// learns that a diff stat read moved its line counts.
#[derive(Clone)]
pub struct DiffRereads {
    pub due: tokio::sync::watch::Sender<Option<(String, u64)>>,
    pub moved: Arc<std::sync::atomic::AtomicU64>,
}

/// Reread the selected checkout while one is set: every `SELECTED_REREAD`
/// at first, backing off by doubling to `SELECTED_REREAD_IDLE` while
/// consecutive rereads find the row unchanged and no key is pressed. A new
/// selection, a key or a change starts again at `SELECTED_REREAD`. One
/// `git status` per period for that one checkout; nothing while no row is
/// shown.
fn reread_selected(
    scope: &TaskScope,
    git: SourceHandle<Vec<WorktreeSnapshot>>,
    mut selected: tokio::sync::watch::Receiver<Option<(String, u64)>>,
    diff: DiffRereads,
) {
    let cancellation = scope.token();
    scope.spawn(async move {
        let mut spacing = SELECTED_REREAD;
        let mut shown = None::<(String, u64)>;
        let mut last_row = None::<WorktreeSnapshot>;
        let mut generation = 0_u64;
        let mut moved = diff.moved.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            let current = selected.borrow_and_update().clone();
            if current != shown {
                spacing = SELECTED_REREAD;
                if current.as_ref().map(|(key, _)| key) != shown.as_ref().map(|(key, _)| key) {
                    last_row = None;
                    // The row left the screen: its diff stat goes back to
                    // the shared minute.
                    diff.due.send_replace(None);
                }
                shown = current.clone();
            }
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                changed = selected.changed() => if changed.is_err() { break; },
                _ = tokio::time::sleep(spacing), if current.is_some() => {
                    let Some((key, _)) = current else { continue };
                    let row = git.snapshot().data().and_then(|rows| {
                        rows.iter()
                            .find(|row| wt_core::worktree_target_key(&row.worktree.target) == key)
                            .cloned()
                    });
                    // A dirty row's line counts move with no status change:
                    // a diff stat read since the last reread that changed
                    // them is a change too.
                    let now_moved = diff.moved.load(std::sync::atomic::Ordering::Relaxed);
                    let unchanged = last_row.is_some() && row == last_row && now_moved == moved;
                    moved = now_moved;
                    spacing = next_reread(spacing, unchanged);
                    let dirty = row
                        .as_ref()
                        .and_then(|row| row.status.as_ref())
                        .is_some_and(|status| status.tracked_changes + status.untracked_files > 0);
                    last_row = row;
                    // An event-class read of the one row, paced like any
                    // other; the listing is not read again.
                    git.request_rows(wt_runtime::Request::Recheck, [key.clone()]);
                    // And for a dirty row its diff stat, which the status
                    // read cannot tell has moved (`git_presentation`).
                    if dirty {
                        generation = generation.wrapping_add(1);
                        diff.due.send_replace(Some((key, generation)));
                    }
                }
            }
        }
    });
}

/// Spacing of background work: listings one per interval from the start of
/// the preceding one, reads of one checkout two per twice the interval
/// (`KeyedPolicy::key_interval`). Checkouts whose files change continuously then
/// cost a few `git` runs and board publishes a second, where an isolated
/// change is still read at once. A read the user caused is never held.
const GIT_BACKGROUND_INTERVAL: Duration = Duration::from_millis(400);

/// The key a checkout has in the Git leaf: its row key on the board. A second
/// checkout that claims the same key keeps its row under a key of its own.
pub(crate) fn git_keys<'a>(records: impl IntoIterator<Item = &'a WorktreeRecord>) -> Vec<String> {
    wt_ops::host_facts::row_keys(records)
}

/// Reads the fleet one checkout at a time: `git worktree list` is the
/// listing, one `git status` is a row.
struct GitReader {
    repository: Arc<GitRepository>,
    /// The same repository, admitted ahead of background subprocesses: for
    /// reads that confirm a change the user is waiting on.
    confirming: GitRepository,
    coverage: freshness::Coverage,
    probe: Option<ReadProbe>,
    /// Where each read's result is written for listings (`wt ls`).
    facts: Arc<freshness::HostFacts>,
}

/// Test seam: the slug of every checkout whose status was read, in order.
type ReadProbe = Arc<std::sync::Mutex<Vec<String>>>;

impl GitReader {
    fn repository(&self, urgent: bool) -> &GitRepository {
        if urgent {
            &self.confirming
        } else {
            &self.repository
        }
    }
}

impl KeyedReader for GitReader {
    type Entry = WorktreeRecord;
    type Value = (Option<GitStatus>, Option<String>);
    type Row = WorktreeSnapshot;
    type Sweep = wt_vcs::FleetScan;

    /// The machine-wide turn for reading every checkout. It is bounded by
    /// its owner: when none comes the sweep runs without, since the sweep is
    /// what repairs a change no event was routed for.
    async fn sweep(&self, cancel: CancellationToken) -> Self::Sweep {
        self.repository.fleet_scan(&cancel).await
    }

    /// A second checkout claiming a key (`git_keys`) is confirmed with the
    /// first: a change to the row of that key has reached both or neither.
    fn stamp_key(key: &str) -> &str {
        key.split('\0').next().unwrap_or(key)
    }

    async fn index(
        &self,
        urgent: bool,
        cancel: CancellationToken,
    ) -> Result<Vec<(String, WorktreeRecord)>, String> {
        let records = self
            .repository(urgent)
            .inventory(&cancel)
            .await
            .map_err(|error| error.to_string())?;
        // A checkout is read only once its files are watched, so no change
        // can fall between its first read and the watch that reports the
        // next one.
        self.coverage.cover(&records).await;
        let keyed: Vec<_> = git_keys(&records).into_iter().zip(records).collect();
        self.facts.listed(
            keyed
                .iter()
                .map(|(key, record)| (record.target.path.clone(), key.clone()))
                .collect(),
        );
        Ok(keyed)
    }

    async fn read(
        &self,
        entry: WorktreeRecord,
        urgent: bool,
        cancel: CancellationToken,
    ) -> Self::Value {
        if let Some(probe) = &self.probe
            && let Ok(mut reads) = probe.lock()
        {
            reads.push(entry.target.slug().to_owned());
        }
        // What the hot files look like before the read, so a listing can
        // tell later that nothing they record has moved since. A few stats,
        // taken here rather than queued for a blocking thread.
        let upstream = self.facts.upstream(&entry.target.path);
        let started_ms = wt_ops::host_facts::now_ms();
        let before = wt_ops::host_facts::signatures(&wt_ops::host_facts::record_hot_files(
            &entry,
            upstream.as_deref(),
        ));
        match self.repository(urgent).status(&entry, &cancel).await {
            Ok(status) => {
                self.facts
                    .set_upstream(&entry.target.path, status.upstream.clone());
                // The upstream is known only once read. Its refs, looked at
                // now, stand for how they were when the read began only if
                // nothing has written them since; otherwise the next read
                // vouches for them.
                let hot = if status.upstream == upstream {
                    Some(before)
                } else {
                    wt_ops::host_facts::record_hot_files(&entry, status.upstream.as_deref())
                        .into_iter()
                        .map(|path| {
                            if let Some(seen) = before.iter().find(|(seen, _)| *seen == path) {
                                return Some(seen.clone());
                            }
                            let now = wt_ops::host_facts::FileSignature::of(&path);
                            now.as_ref()
                                .is_none_or(|now| now.settled_before(started_ms))
                                .then_some((path, now))
                        })
                        .collect::<Option<Vec<_>>>()
                };
                if let Some(hot) = hot {
                    self.facts
                        .send(freshness::FactWrite::Row(wt_ops::host_facts::RowFact {
                            schema: wt_ops::host_facts::SCHEMA,
                            // The leaf's own key, which a second checkout with
                            // the same slug has disambiguated.
                            key: self
                                .facts
                                .key(&entry.target.path)
                                .unwrap_or_else(|| wt_core::worktree_target_key(&entry.target)),
                            path: entry.target.path.clone(),
                            read_started_ms: started_ms,
                            hot,
                            status: status.clone(),
                        }));
                }
                (Some(status), None)
            }
            Err(error) => (None, Some(error.to_string())),
        }
    }

    fn same_subject(read: &WorktreeRecord, listed: &WorktreeRecord) -> bool {
        read.target.path == listed.target.path
    }

    /// The listing and a status each report the commit at HEAD. An error
    /// row, or either side not naming one, has nothing to disagree with.
    fn agrees(entry: &WorktreeRecord, value: &Self::Value) -> bool {
        match (
            &entry.head_sha,
            value.0.as_ref().and_then(|status| status.head_sha.as_ref()),
        ) {
            (Some(listed), Some(read)) => listed == read,
            _ => true,
        }
    }

    fn row(entry: &WorktreeRecord, value: &Self::Value) -> WorktreeSnapshot {
        WorktreeSnapshot {
            worktree: entry.clone(),
            status: value.0.clone(),
            error: value.1.clone(),
        }
    }
}

fn start_git(
    scope: &TaskScope,
    context: &AppContext,
    coverage: freshness::Coverage,
    probe: Option<ReadProbe>,
    facts: Arc<freshness::HostFacts>,
) -> LeafHandle<Vec<WorktreeSnapshot>> {
    start_keyed_source(
        scope,
        git_spec(context),
        KeyedPolicy {
            concurrency: context.repository.max_concurrent_status(),
            key_interval: GIT_BACKGROUND_INTERVAL,
        },
        GitReader {
            repository: context.repository.clone(),
            confirming: context
                .repository
                .with_process_class(wt_platform::process::ProcessClass::Confirming),
            coverage,
            probe,
            facts,
        },
    )
}

pub fn start(scope: &TaskScope, context: &AppContext) -> LocalSources {
    start_probed(scope, context, None)
}

fn start_probed(scope: &TaskScope, context: &AppContext, probe: Option<ReadProbe>) -> LocalSources {
    let (coverage, covering) = freshness::coverage();
    let facts = freshness::HostFacts::new(wt_ops::host_facts::directory(
        &context.config.paths.cache_root,
        &context.config.repo_id,
    ));
    let covering = covering.with_host_facts(facts.clone());
    let git = start_git(scope, context, coverage, probe, facts);
    let metadata = start_source(scope, metadata_spec(), {
        let context = context.clone();
        move |_cancel| {
            let context = context.clone();
            async move {
                fn read(store: &mut wt_store::Store) -> anyhow::Result<Metadata> {
                    // One snapshot: beside the write queue, a write of this
                    // process can land between two separate statements.
                    Ok(store.read_wt_state_and_archived_keys()?)
                }
                // On the read connection, so a refresh does not queue behind
                // a write waiting for another process's lock. It sees every
                // write whose call returned before the read began, and the
                // read begins a tick after this fetch's stamp: a fetch stamped
                // at or after an accepted write therefore shows it.
                next_tick().await;
                let metadata = context.database.read(read).await?;
                // Reconciliation acts only on recorded removals. Without one
                // it writes nothing, so what was just read is what a second
                // read would return.
                if metadata.0["removals"]
                    .as_object()
                    .is_none_or(serde_json::Map::is_empty)
                {
                    return Ok(metadata);
                }
                wt_ops::commands::_destroy::reconcile_removals(&context, &metadata.0).await?;
                context.database.read(read).await
            }
        }
    });
    let board = project(scope, context.config.clone(), git.view(), metadata.view());
    let edits = freshness::start(
        scope,
        context.config.clone(),
        board.clone(),
        git.view(),
        metadata.view(),
        covering,
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "which row the terminal shows: a control signal, not board data"
    )]
    let (selected, selection) = tokio::sync::watch::channel(None);
    #[expect(
        clippy::disallowed_methods,
        reason = "which row's diff stat to read again: a control signal, not board data"
    )]
    let (diff_due, _) = tokio::sync::watch::channel(None);
    let diff = DiffRereads {
        due: diff_due,
        moved: Arc::default(),
    };
    reread_selected(scope, git.view(), selection, diff.clone());
    LocalSources {
        board,
        metadata,
        git,
        edits,
        selected,
        diff,
    }
}

/// Wait for the stamp clock's next millisecond. A write is stamped as
/// accepted after it returned, and a fetch counts as following it when its
/// stamp is the same millisecond or later. A read that began in the
/// millisecond of its fetch's stamp could run before a write stamped in
/// that same millisecond and still count as following it.
async fn next_tick() {
    let tick = wt_runtime::Stamp::now();
    while tick.at_or_after(&wt_runtime::Stamp::now()) == Some(true) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// The Git inventory survives restarts as restored display data; only a
/// live scan can confirm it.
fn git_spec(context: &AppContext) -> SourceSpec<Vec<WorktreeSnapshot>> {
    SourceSpec {
        name: "git",
        domain: Domain::Git,
        persistence: Persistence::Disk(DiskCache::new(&context.caches)),
        policy: RefreshPolicy {
            debounce: Duration::from_millis(25),
            minimum_interval: GIT_BACKGROUND_INTERVAL,
        },
    }
}

fn metadata_spec() -> SourceSpec<Metadata> {
    SourceSpec {
        name: "metadata",
        domain: Domain::Metadata,
        persistence: Persistence::Never("authoritative SQLite; read directly"),
        policy: RefreshPolicy {
            debounce: Duration::from_millis(15),
            minimum_interval: Duration::from_millis(50),
        },
    }
}

fn project(
    scope: &TaskScope,
    config: Arc<Config>,
    git: SourceHandle<Vec<WorktreeSnapshot>>,
    metadata: SourceHandle<Metadata>,
) -> SourceHandle<Board> {
    let (source, publisher) = derived_channel(scope, "local-board");
    let cancellation = scope.token();
    scope.spawn(run_projection(
        cancellation,
        publisher,
        config,
        git,
        metadata,
    ));
    source
}

async fn run_projection(
    cancellation: tokio_util::sync::CancellationToken,
    mut publisher: DerivedPublisher<Board>,
    config: Arc<Config>,
    git: SourceHandle<Vec<WorktreeSnapshot>>,
    metadata: SourceHandle<Metadata>,
) {
    let mut git_updates = git.subscribe();
    let mut metadata_updates = metadata.subscribe();
    git_updates.mark_changed();
    metadata_updates.mark_changed();
    loop {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => break,
            request = publisher.requested() => {
                if request.is_none() { break; }
                // A refresh reads both inputs. A request that only names
                // checkouts (or just their listing) is about Git alone and
                // goes to the leaf that can read them one at a time.
                let demand = publisher.take_demand();
                git.forward(&demand);
                metadata.forward(&demand);
                continue;
            }
            changed = git_updates.changed() => {
                if changed.is_err() { break; }
                git_updates.borrow_and_update();
            }
            changed = metadata_updates.changed() => {
                if changed.is_err() { break; }
                metadata_updates.borrow_and_update();
            }
        }
        let facts = git_updates.borrow().clone();
        let state = metadata_updates.borrow().clone();
        let config = config.clone();
        let failure = facts.derive(None).with_input(&state);
        let snapshot =
            match tokio::task::spawn_blocking(move || compose(&config, facts, state)).await {
                Ok(snapshot) if !cancellation.is_cancelled() => snapshot,
                Ok(_) => break,
                Err(error) => {
                    failure.with_state(SourceState::Failed(format!("local board: {error}").into()))
                }
            };
        publisher.publish_if_changed(snapshot);
    }
}

fn compose(
    config: &Config,
    git: SourceSnapshot<Vec<WorktreeSnapshot>>,
    metadata: SourceSnapshot<Metadata>,
) -> SourceSnapshot<Board> {
    let state = SourceState::combine([("Git", git.state()), ("State", metadata.state())]);
    let data = git
        .data()
        .zip(metadata.data())
        .map(|(git, metadata)| Arc::new(inventory::board(config, git, &metadata.0, &metadata.1)));
    git.derive(data).with_input(&metadata).with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_runtime::{Stamp, leaf_channel};

    #[tokio::test]
    async fn metadata_changes_reuse_git_facts_while_git_is_busy_or_failed() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let (git, mut git_publisher) = leaf_channel(&scope, git_spec(&fixture.ctx));
        let (metadata, mut metadata_publisher) = leaf_channel(&scope, metadata_spec());
        let facts = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        git_publisher.publish_live(facts.clone(), Stamp::now());
        let mut state = serde_json::json!({"slugs":{}});
        metadata_publisher.publish_live((state.clone(), BTreeSet::new()), Stamp::now());
        let source = project(
            &scope,
            fixture.ctx.config.clone(),
            git.view(),
            metadata.view(),
        );
        let mut updates = source.subscribe();
        tokio::time::timeout(
            Duration::from_secs(2),
            updates.wait_for(|s| s.data().is_some()),
        )
        .await
        .unwrap()
        .unwrap();
        git_publisher.set_state(SourceState::Refreshing);
        state["slugs"]["one"] = serde_json::json!({"manualTitle":"Edited during refresh"});
        metadata_publisher.publish_live((state.clone(), BTreeSet::new()), Stamp::now());
        tokio::time::timeout(
            Duration::from_secs(2),
            updates.wait_for(|s| {
                s.data()
                    .is_some_and(|b| b.rows.iter().any(|r| r.title == "Edited during refresh"))
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), git_publisher.requested())
                .await
                .is_err()
        );
        git_publisher.set_state(SourceState::Failed("fixture Git failure".into()));
        state["slugs"]["one"]["manualTitle"] = "Edited after failure".into();
        metadata_publisher.publish_live((state, BTreeSet::new()), Stamp::now());
        tokio::time::timeout(
            Duration::from_secs(2),
            updates.wait_for(|s| {
                matches!(s.state(), SourceState::Failed(_))
                    && s.data()
                        .is_some_and(|b| b.rows.iter().any(|r| r.title == "Edited after failure"))
            }),
        )
        .await
        .unwrap()
        .unwrap();
        // Explicit refresh remains an all-source operation.
        source.refresh();
        assert_eq!(git_publisher.requested().await, Some(()));
        assert_eq!(metadata_publisher.requested().await, Some(()));
        assert!(git_publisher.take_demand().whole.is_some());
        // A request that names checkouts, or only their listing, is about
        // Git alone and reaches its leaf as asked.
        source.request_keys(wt_runtime::Request::Recheck, ["one"]);
        assert_eq!(git_publisher.requested().await, Some(()));
        let demand = git_publisher.take_demand();
        assert_eq!(demand.whole, None);
        assert_eq!(
            demand.keys.into_iter().collect::<Vec<_>>(),
            [("one".to_owned(), wt_runtime::Request::Recheck)]
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), metadata_publisher.requested())
                .await
                .is_err()
        );
        // A request scoped to GitHub (a menu still loading a PR) reads no
        // checkout and no state; one scoped to a Git row reads that row.
        source.request_domain(wt_runtime::Request::Refresh, Domain::Github, None);
        source.request_domain(
            wt_runtime::Request::Refresh,
            Domain::Git,
            Some(vec!["one".to_owned()]),
        );
        assert_eq!(git_publisher.requested().await, Some(()));
        let demand = git_publisher.take_demand();
        assert_eq!(demand.whole, None, "a scoped request read every checkout");
        assert_eq!(
            demand.keys.into_iter().collect::<Vec<_>>(),
            [("one".to_owned(), wt_runtime::Request::Refresh)]
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), metadata_publisher.requested())
                .await
                .is_err()
        );
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn restored_git_inventory_publishes_a_restored_board_before_any_fetch() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let caches = tempfile::tempdir().unwrap();
        fixture.ctx.caches = wt_runtime::CacheStore::new(caches.path().to_path_buf(), "test");
        let facts = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        // A previous process saved its live inventory.
        {
            let scope = TaskScope::new();
            let (_git, publisher) = leaf_channel(&scope, git_spec(&fixture.ctx));
            publisher.publish_live(facts.clone(), Stamp::now());
            let path = caches.path().join("git.json");
            tokio::time::timeout(Duration::from_secs(5), async {
                while !path.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("git inventory cache written");
            scope.shutdown(Duration::from_secs(2)).await.unwrap();
        }
        // This process has not fetched Git at all; its publisher never runs.
        let scope = TaskScope::new();
        let (git, _git_publisher) = leaf_channel(&scope, git_spec(&fixture.ctx));
        let (metadata, metadata_publisher) = leaf_channel(&scope, metadata_spec());
        metadata_publisher.publish_live(
            (serde_json::json!({"slugs":{}}), BTreeSet::new()),
            Stamp::now(),
        );
        let source = project(
            &scope,
            fixture.ctx.config.clone(),
            git.view(),
            metadata.view(),
        );
        let mut updates = source.subscribe();
        let board = tokio::time::timeout(
            Duration::from_secs(5),
            updates.wait_for(|s| s.data().is_some()),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        assert!(
            board.is_restored(),
            "the board says its Git facts are restored"
        );
        assert!(!board.domains()[&Domain::Git].is_live());
        assert!(board.domains()[&Domain::Metadata].is_live());
        assert_eq!(*board.state(), SourceState::Refreshing);
        assert!(
            board
                .data()
                .unwrap()
                .rows
                .iter()
                .any(|row| row.slug == "one")
        );
        assert!(
            git.confirmed().is_none(),
            "restored Git facts never authorize actions"
        );
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn git_inventory_meets_the_persisted_source_contract() {
        let row = |slug: &str, branch: &str, main: bool, dirty: bool| {
            let path = if main {
                "/repo/main".to_owned()
            } else {
                format!("/repo/worktrees/{slug}")
            };
            let git_dir = if main {
                "/repo/main/.git".to_owned()
            } else {
                format!("/repo/main/.git/worktrees/{slug}")
            };
            serde_json::json!({
                "worktree": {
                    "target": {
                        "ref": {"kind": "local", "slug": slug},
                        "slug": slug,
                        "branch": branch,
                        "path": path,
                        "stage": "stage-7692c3ad35",
                        "location": {"kind": "local"}
                    },
                    "isMain": main,
                    "headSha": "a980b25659467cf7e44cb1db69e0118b049ece62",
                    "detached": false,
                    "kind": "linkedWorktree",
                    "locked": false,
                    "prunable": false,
                    "gitDir": git_dir,
                    "commonDir": "/repo/main/.git"
                },
                "status": {
                    "branch": branch,
                    "headSha": "a980b25659467cf7e44cb1db69e0118b049ece62",
                    "upstream": if main { None } else { Some(format!("origin/{branch}")) },
                    "ahead": if main { None } else { Some(2) },
                    "behind": if main { None } else { Some(0) },
                    "trackedChanges": u32::from(dirty),
                    "untrackedFiles": 0,
                    "dirty": dirty
                },
                "error": null
            })
        };
        let facts: Vec<WorktreeSnapshot> = serde_json::from_value(serde_json::json!([
            row("main", "main", true, false),
            row("one", "feature/one", false, true),
            row("two", "feature/two", false, false),
        ]))
        .unwrap();
        wt_runtime::conformance::persisted_source("git", Domain::Git, facts).await;
    }

    fn row_stamp(git: &LeafHandle<Vec<WorktreeSnapshot>>, key: &str) -> Stamp {
        git.snapshot().domains()[&Domain::Git].observed_for(key)
    }

    fn dirty(snapshot: &SourceSnapshot<Vec<WorktreeSnapshot>>, slug: &str) -> Option<bool> {
        snapshot
            .data()?
            .iter()
            .find(|row| row.worktree.target.slug() == slug)?
            .status
            .as_ref()
            .map(|status| status.dirty)
    }

    #[tokio::test]
    async fn the_first_load_is_one_pass_and_a_changed_checkout_is_read_alone() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let local = start(&scope, &fixture.ctx);
        let mut updates = local.git.subscribe();
        // The host and the terminal each ask for the first load.
        local.board.refresh();
        local.board.refresh();
        tokio::time::timeout(
            Duration::from_secs(30),
            updates.wait_for(|snapshot| {
                *snapshot.state() == SourceState::Ready && snapshot.data().is_some()
            }),
        )
        .await
        .expect("first Git load")
        .unwrap();
        let keys = ["main", "one", "two"];
        assert!(
            keys.iter()
                .all(|key| row_stamp(&local.git, key).is_ordered())
        );
        // Watching the checkouts, the first samples of their files and the
        // second request must not read any of them again.
        let loaded = Stamp::now();
        tokio::time::sleep(Duration::from_secs(3)).await;
        for key in keys {
            assert_eq!(
                row_stamp(&local.git, key).at_or_after(&loaded),
                Some(false),
                "{key} was read twice at start"
            );
        }

        let edited = Stamp::now();
        let worktree = fixture.ctx.config.paths.worktree_root.join("one");
        tokio::fs::write(worktree.join("tracked.txt"), "edited\n")
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            updates.wait_for(|snapshot| dirty(snapshot, "one") == Some(true)),
        )
        .await
        .expect("the edit reaches the Git leaf")
        .unwrap();
        assert_eq!(
            row_stamp(&local.git, "one").at_or_after(&edited),
            Some(true)
        );
        for key in ["main", "two"] {
            assert_eq!(
                row_stamp(&local.git, key).at_or_after(&edited),
                Some(false),
                "only the edited row is read, not {key}"
            );
        }
        // What a safety decision takes from the leaf is as old as its oldest
        // row, however fresh the edited one is.
        let confirmed = local.git.confirmed().unwrap();
        assert_eq!(confirmed.observed().at_or_after(&edited), Some(false));
        assert_eq!(dirty(&local.git.snapshot(), "two"), Some(false));

        // A user-caused read of one row answers for that row alone.
        let asked = Stamp::now();
        local.git.request_keys(wt_runtime::Request::Direct, ["two"]);
        tokio::time::timeout(
            Duration::from_secs(20),
            updates.wait_for(|snapshot| {
                snapshot.domains()[&Domain::Git]
                    .observed_for("two")
                    .at_or_after(&asked)
                    == Some(true)
            }),
        )
        .await
        .expect("the named row is read")
        .unwrap();
        assert_eq!(
            row_stamp(&local.git, "main").at_or_after(&asked),
            Some(false)
        );

        // An explicit refresh still reads everything.
        let swept = Stamp::now();
        local.board.refresh();
        tokio::time::timeout(
            Duration::from_secs(30),
            updates.wait_for(|snapshot| {
                snapshot.domains()[&Domain::Git]
                    .observed()
                    .at_or_after(&swept)
                    == Some(true)
            }),
        )
        .await
        .expect("a refresh sweeps every row")
        .unwrap();
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_created_and_a_removed_checkout_settle_on_the_listing() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let local = start(&scope, &fixture.ctx);
        let mut updates = local.git.subscribe();
        local.git.refresh();
        tokio::time::timeout(
            Duration::from_secs(30),
            updates.wait_for(|snapshot| *snapshot.state() == SourceState::Ready),
        )
        .await
        .expect("first Git load")
        .unwrap();
        let first = row_stamp(&local.git, "one");
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&fixture.ctx.config.paths.main_clone)
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?}: {status:?}");
        };
        let three = fixture.ctx.config.paths.worktree_root.join("three");
        git(&[
            "worktree",
            "add",
            "-b",
            "feature/three",
            three.to_str().unwrap(),
            "main",
        ]);
        // Creation names no row: the listing finds it.
        let accepted = Stamp::now();
        local
            .git
            .request_keys(wt_runtime::Request::Direct, Vec::<String>::new());
        tokio::time::timeout(
            Duration::from_secs(20),
            updates.wait_for(|snapshot| dirty(snapshot, "three") == Some(false)),
        )
        .await
        .expect("the created checkout is listed and read")
        .unwrap();
        assert_eq!(
            row_stamp(&local.git, "three").at_or_after(&accepted),
            Some(true)
        );

        git(&["worktree", "remove", "--force", three.to_str().unwrap()]);
        let accepted = Stamp::now();
        local
            .git
            .request_keys(wt_runtime::Request::Direct, ["three"]);
        tokio::time::timeout(
            Duration::from_secs(20),
            updates.wait_for(|snapshot| {
                snapshot.data().is_some_and(|rows| rows.len() == 3)
                    && snapshot.domains()[&Domain::Git]
                        .observed_for("three")
                        .at_or_after(&accepted)
                        == Some(true)
            }),
        )
        .await
        .expect("the removed checkout leaves the listing")
        .unwrap();
        // Neither needed the rows nobody touched; they may have been read
        // since for other reasons (the shared ref directory changed), but
        // the domain stamp never claimed more than its oldest row.
        let meta = local.git.snapshot().domains()[&Domain::Git].clone();
        assert_eq!(meta.observed_for("one").at_or_after(&first), Some(true));
        assert_eq!(
            meta.observed_for("one").at_or_after(&meta.observed()),
            Some(true)
        );
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[test]
    fn the_selected_reread_backs_off_while_nothing_changes_and_starts_over_on_a_change() {
        let mut spacing = SELECTED_REREAD;
        let mut seen = Vec::new();
        for _ in 0..6 {
            spacing = next_reread(spacing, true);
            seen.push(spacing.as_secs());
        }
        assert_eq!(seen, [10, 20, 40, 60, 60, 60]);
        assert_eq!(next_reread(SELECTED_REREAD_IDLE, false), SELECTED_REREAD);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_row_on_screen_sees_an_edit_below_its_top_level_within_its_reread() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let one = fixture.ctx.config.paths.worktree_root.join("one");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&one)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        std::fs::create_dir_all(one.join("src/deep")).unwrap();
        std::fs::write(one.join("src/deep/file.txt"), "one\n").unwrap();
        git(&["add", "src"]);
        git(&["commit", "-q", "-m", "deep file"]);
        let probe = ReadProbe::default();
        let scope = TaskScope::new();
        let local = start_probed(&scope, &fixture.ctx, Some(probe.clone()));
        let mut updates = local.git.subscribe();
        local.board.refresh();
        updates
            .wait_for(|snapshot| dirty(snapshot, "one") == Some(false))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let reads = |slug: &str| {
            probe
                .lock()
                .unwrap()
                .iter()
                .filter(|read| *read == slug)
                .count()
        };
        let two_before = reads("two");
        local.selected.send_replace(Some(("one".into(), 0)));
        // An edit no detector sees: below the top level, index untouched.
        std::fs::write(one.join("src/deep/file.txt"), "edited\n").unwrap();
        let started = std::time::Instant::now();
        tokio::time::timeout(
            SELECTED_REREAD + Duration::from_secs(3),
            updates.wait_for(|snapshot| dirty(snapshot, "one") == Some(true)),
        )
        .await
        .expect("the selected row did not see the edit within its reread")
        .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(1));
        // Nothing else was read for it, and once nothing is selected the
        // reread stops.
        assert_eq!(reads("two"), two_before, "{:?}", probe.lock().unwrap());
        local.selected.send_replace(None);
        let one_after = reads("one");
        tokio::time::sleep(SELECTED_REREAD + Duration::from_secs(1)).await;
        assert_eq!(reads("one"), one_after, "a row no longer shown was reread");
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_host_writes_facts_a_listing_takes_until_a_hot_file_moves() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let local = start(&scope, &fixture.ctx);
        let mut updates = local.git.subscribe();
        local.board.refresh();
        updates
            .wait_for(|snapshot| {
                *snapshot.state() == SourceState::Ready && snapshot.data().is_some()
            })
            .await
            .unwrap();
        let records: Vec<_> = local
            .git
            .snapshot()
            .data()
            .unwrap()
            .iter()
            .map(|row| row.worktree.clone())
            .collect();
        let root = wt_ops::host_facts::directory(
            &fixture.ctx.config.paths.cache_root,
            &fixture.ctx.config.repo_id,
        );
        let keys = records
            .iter()
            .map(|record| record.target.path.clone())
            .zip(git_keys(&records))
            .collect();
        let read = || {
            wt_ops::host_facts::read(
                &root,
                &records,
                &keys,
                wt_app_core::build_info::build_id(),
                wt_ops::host_facts::now_ms(),
            )
        };
        // The scanner's first walks record that it is alive.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let taken = loop {
            let (taken, refused) = read();
            if taken.len() == records.len() {
                break taken;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "not taken: {refused:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        for snapshot in local.git.snapshot().data().unwrap().iter() {
            assert_eq!(
                Some(&taken[&snapshot.worktree.target.path].status),
                snapshot.status.as_ref()
            );
        }
        // Rewriting the index moves it: that row is read directly.
        let one = records.iter().find(|record| !record.is_main).unwrap();
        let index = one.git_dir.as_ref().unwrap().join("index");
        let bytes = std::fs::read(&index).unwrap();
        std::fs::remove_file(&index).unwrap();
        std::fs::write(&index, bytes).unwrap();
        let (taken, refused) = read();
        assert!(!taken.contains_key(&one.target.path));
        assert!(matches!(
            refused.get(&one.target.path),
            Some(wt_ops::host_facts::Refused::HotFiles | wt_ops::host_facts::Refused::Noticed)
        ));
        // Once the host has read it again, it is taken again.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !read().0.contains_key(&one.target.path) {
            assert!(
                std::time::Instant::now() < deadline,
                "the host never read it again"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Every checkout records packed-refs. Packing moves each branch's ref
        // there, so every row is touched and read again.
        let main = &fixture.ctx.config.paths.main_clone;
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(main)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        git(&["pack-refs", "--all"]);
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let (taken, refused) = read();
            if taken.len() == records.len() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "not taken after packing: {refused:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Deleting a branch no checkout is on rewrites packed-refs again and
        // touches no row's refs: every row stays the host's, without waiting
        // for a reread.
        git(&["branch", "-D", "base-branch"]);
        let deleted = std::time::Instant::now();
        loop {
            let (taken, refused) = read();
            if taken.len() == records.len() && deleted.elapsed() > Duration::from_millis(300) {
                break;
            }
            assert!(
                deleted.elapsed() < Duration::from_secs(4),
                "rows fell back to direct reads after an unrelated rewrite: {refused:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }

    /// Measurement, not a check. Run with
    /// `cargo test -p wt-sources timing_of_one_changed_checkout -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "timing measurement over a fixture of 45 checkouts"]
    async fn timing_of_one_changed_checkout_among_many() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let root = fixture.ctx.config.paths.worktree_root.clone();
        let main = fixture.ctx.config.paths.main_clone.clone();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&main)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        // Enough tracked files that one status costs what it does in a
        // working repository rather than a few milliseconds.
        for directory in 0..40 {
            let path = main.join(format!("src/d{directory:02}"));
            std::fs::create_dir_all(&path).unwrap();
            for file in 0..100 {
                std::fs::write(path.join(format!("f{file:03}.txt")), "content\n").unwrap();
            }
        }
        git(&["add", "src"]);
        git(&["commit", "-q", "-m", "files"]);
        for index in 0..42 {
            let path = root.join(format!("n{index:02}"));
            let output = std::process::Command::new("git")
                .args(["worktree", "add", "-b"])
                .arg(format!("feature/n{index:02}"))
                .arg(&path)
                .arg("main")
                .current_dir(&fixture.ctx.config.paths.main_clone)
                .output()
                .unwrap();
            assert!(output.status.success());
        }
        let median = |mut samples: Vec<Duration>| {
            samples.sort();
            samples[samples.len() / 2]
        };

        // Before: every Git change, action effect and watcher event ran this.
        let mut passes = Vec::new();
        for _ in 0..5 {
            let started = std::time::Instant::now();
            let rows = fixture
                .ctx
                .repository
                .inventory_status(&fixture.ctx.cancellation)
                .await
                .unwrap();
            assert_eq!(rows.len(), 45);
            passes.push(started.elapsed());
        }
        // And published it through a leaf that reads the domain whole.
        let before_scope = TaskScope::new();
        let whole = start_source(
            &before_scope,
            SourceSpec {
                name: "git-whole",
                domain: Domain::Git,
                persistence: Persistence::Never("measurement"),
                // What the Git leaf used before it read row by row.
                policy: RefreshPolicy {
                    debounce: Duration::from_millis(25),
                    minimum_interval: Duration::from_millis(100),
                },
            },
            {
                let repository = fixture.ctx.repository.clone();
                move |cancel| {
                    let repository = repository.clone();
                    async move { repository.inventory_status(&cancel).await }
                }
            },
        );
        let mut whole_updates = whole.subscribe();
        whole.refresh();
        whole_updates
            .wait_for(|snapshot| *snapshot.state() == SourceState::Ready)
            .await
            .unwrap();
        let mut whole_changes = Vec::new();
        for round in 0..5 {
            tokio::fs::write(root.join("n07/tracked.txt"), format!("whole {round}\n"))
                .await
                .unwrap();
            let asked = Stamp::now();
            let started = std::time::Instant::now();
            whole.refresh();
            whole_updates
                .wait_for(|snapshot| {
                    snapshot.domains()[&Domain::Git]
                        .observed()
                        .at_or_after(&asked)
                        == Some(true)
                })
                .await
                .unwrap();
            whole_changes.push(started.elapsed());
        }
        before_scope.shutdown(Duration::from_secs(5)).await.unwrap();

        // After.
        let scope = TaskScope::new();
        let started = std::time::Instant::now();
        let local = start(&scope, &fixture.ctx);
        let mut updates = local.git.subscribe();
        local.board.refresh();
        updates
            .wait_for(|snapshot| {
                *snapshot.state() == SourceState::Ready && snapshot.data().is_some()
            })
            .await
            .unwrap();
        let first_load = started.elapsed();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut named = Vec::new();
        for round in 0..5 {
            tokio::fs::write(root.join("n07/tracked.txt"), format!("named {round}\n"))
                .await
                .unwrap();
            let asked = Stamp::now();
            let started = std::time::Instant::now();
            local.git.request_keys(wt_runtime::Request::Direct, ["n07"]);
            updates
                .wait_for(|snapshot| {
                    snapshot.domains()[&Domain::Git]
                        .observed_for("n07")
                        .at_or_after(&asked)
                        == Some(true)
                })
                .await
                .unwrap();
            named.push(started.elapsed());
            tokio::time::sleep(Duration::from_millis(1370)).await;
        }
        // A file change with nobody asking: found by the watcher, then read.
        let mut watched = Vec::new();
        for round in 0..5 {
            let committed = round % 2 == 1;
            let content = if committed {
                "base\n".to_owned()
            } else {
                format!("watched {round}\n")
            };
            let started = std::time::Instant::now();
            tokio::fs::write(root.join("n11/tracked.txt"), content)
                .await
                .unwrap();
            updates
                .wait_for(|snapshot| dirty(snapshot, "n11") == Some(!committed))
                .await
                .unwrap();
            watched.push(started.elapsed());
            tokio::time::sleep(Duration::from_millis(1370)).await;
        }
        // A user-caused read while a sweep of the fleet is in flight.
        let mut during_sweep = Vec::new();
        for _ in 0..3 {
            local.git.refresh();
            tokio::time::sleep(Duration::from_millis(60)).await;
            let asked = Stamp::now();
            let started = std::time::Instant::now();
            local.git.request_keys(wt_runtime::Request::Direct, ["n41"]);
            updates
                .wait_for(|snapshot| {
                    snapshot.domains()[&Domain::Git]
                        .observed_for("n41")
                        .at_or_after(&asked)
                        == Some(true)
                })
                .await
                .unwrap();
            during_sweep.push(started.elapsed());
            updates
                .wait_for(|snapshot| *snapshot.state() == SourceState::Ready)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        println!("checkouts: 45");
        println!(
            "before  full pass (inventory_status):        {:?}",
            median(passes)
        );
        println!(
            "before  refresh to published (whole leaf):   {:?}",
            median(whole_changes)
        );
        println!("after   first load, one pass:                {first_load:?}");
        println!(
            "after   named row, request to published:     {:?}",
            median(named)
        );
        println!(
            "after   named row during a sweep:            {:?}",
            median(during_sweep)
        );
        println!(
            "after   file change to published (watcher):  {:?}",
            median(watched)
        );
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn rows_a_git_backed_action_names_are_keys_the_git_leaf_publishes() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let local = start(&scope, &fixture.ctx);
        local.board.refresh();
        let mut boards = local.board.subscribe();
        let board = tokio::time::timeout(
            Duration::from_secs(30),
            boards.wait_for(|snapshot| {
                *snapshot.state() == SourceState::Ready && snapshot.data().is_some()
            }),
        )
        .await
        .expect("first board")
        .unwrap()
        .data()
        .unwrap()
        .clone();
        let meta = local.git.snapshot().domains()[&Domain::Git].clone();
        let published: BTreeSet<String> = meta
            .keyed()
            .expect("the Git leaf stamps its rows")
            .keys()
            .map(str::to_owned)
            .collect();
        assert_eq!(board.rows.len(), 2, "one row per linked checkout");
        // A change settles on the stamp of the keys its effect names, and
        // its host re-reads those keys. A key from another key space would
        // read as "absent since the last listing" and settle on nothing.
        for row in &board.rows {
            let key = row.key.clone();
            let actions = [
                wt_tui::UiAction::Remove {
                    key: key.clone(),
                    force: false,
                    revision: None,
                    seen: None,
                },
                wt_tui::UiAction::Restack { key: key.clone() },
                wt_tui::UiAction::CleanupTargets {
                    targets: vec![wt_tui::CleanupTarget {
                        key: key.clone(),
                        path: row.path.clone(),
                        branch: String::new(),
                        head: String::new(),
                    }],
                },
            ];
            for action in actions {
                let rows = action
                    .effect(&board)
                    .rows()
                    .unwrap_or_else(|| panic!("{action:?} names no row"));
                assert_eq!(rows, std::slice::from_ref(&key), "{action:?}");
                assert!(
                    published.contains(&key),
                    "{key} is not a key the Git leaf publishes: {published:?}"
                );
            }
        }
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }

    /// The metadata leaf reads beside the write queue. The read that confirms
    /// a write still shows it: the host stamps an accepted write after its
    /// call returned, so every fetch that starts at or after that stamp must
    /// show the write, with no fetch in between showing less. And a refresh
    /// no longer waits for a write that is stuck.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_metadata_read_shows_every_returned_write_and_passes_a_stuck_one() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let local = start(&scope, &fixture.ctx);
        local.metadata.refresh();
        let mut updates = local.metadata.subscribe();
        updates
            .wait_for(|snapshot| *snapshot.state() == SourceState::Ready)
            .await
            .unwrap();
        let fresh = |snapshot: &SourceSnapshot<Metadata>, since: &Stamp| {
            snapshot.domains()[&Domain::Metadata]
                .observed()
                .at_or_after(since)
                == Some(true)
        };
        for write in 1..=40u64 {
            fixture
                .ctx
                .database
                .call(move |store| Ok(store.set_attention_seen(write)?))
                .await
                .unwrap();
            let accepted = Stamp::now();
            local.metadata.refresh();
            let confirming = updates
                .wait_for(|snapshot| fresh(snapshot, &accepted))
                .await
                .unwrap()
                .clone();
            assert_eq!(
                confirming.data().unwrap().0["attentionSeenTs"],
                write,
                "a read that started after the write returned did not show it"
            );
        }

        // A writer held up, as by another process's lock.
        let (entered, held) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        let stuck = tokio::spawn({
            let (database, entered, held) =
                (fixture.ctx.database.clone(), entered.clone(), held.clone());
            async move {
                database
                    .call(move |_| {
                        entered.notify_one();
                        while held.load(std::sync::atomic::Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Ok(())
                    })
                    .await
            }
        });
        entered.notified().await;
        let asked = Stamp::now();
        local.metadata.refresh();
        let read = tokio::time::timeout(
            Duration::from_secs(5),
            updates.wait_for(|snapshot| fresh(snapshot, &asked)),
        )
        .await
        .map(|read| read.unwrap().data().unwrap().0["attentionSeenTs"].clone());
        held.store(false, std::sync::atomic::Ordering::SeqCst);
        stuck.await.unwrap().unwrap();
        assert_eq!(
            read.expect("the read waited behind a stuck write"),
            40,
            "a read beside the write queue shows what was written before it"
        );
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }

    /// Measurement, not a check. Run with
    /// `cargo test -p wt-sources timing_of_metadata_reads -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "timing measurement of metadata reads under status traffic"]
    async fn timing_of_metadata_reads_under_status_traffic() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let local = start(&scope, &fixture.ctx);
        local.board.refresh();
        let mut updates = local.metadata.subscribe();
        updates
            .wait_for(|snapshot| *snapshot.state() == SourceState::Ready)
            .await
            .unwrap();
        // What the tick alone asks for: the read rate before pacing, since
        // the leaf's own floor (50 ms) is under the tick's period.
        let signals = Arc::new(AtomicUsize::new(0));
        let database = fixture.ctx.config.paths.state_db.clone();
        let mut wal = database.clone().into_os_string();
        wal.push("-wal");
        freshness::watch_signal_files(&scope, vec![database, wal.into()], {
            let signals = signals.clone();
            move || {
                signals.fetch_add(1, Ordering::SeqCst);
            }
        });
        let reads = Arc::new(AtomicUsize::new(0));
        let counting = tokio::spawn({
            let reads = reads.clone();
            let mut updates = local.metadata.subscribe();
            async move {
                let mut last = updates.borrow_and_update().domains()[&Domain::Metadata].observed();
                while updates.changed().await.is_ok() {
                    let observed =
                        updates.borrow_and_update().domains()[&Domain::Metadata].observed();
                    if observed != last {
                        last = observed;
                        reads.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        signals.store(0, Ordering::SeqCst);
        reads.store(0, Ordering::SeqCst);
        // Forty agents writing status: a write every 25 ms for five seconds.
        let seconds = 5;
        for write in 0..(seconds * 40) {
            fixture
                .ctx
                .database
                .call(move |store| Ok(store.set_attention_seen(write)?))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let (signalled, read) = (signals.load(Ordering::SeqCst), reads.load(Ordering::SeqCst));
        // A lone write after a quiet spell.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut lone = Vec::new();
        for write in 0..5u64 {
            let written = Stamp::now();
            let started = std::time::Instant::now();
            fixture
                .ctx
                .database
                .call(move |store| Ok(store.set_attention_seen(10_000 + write)?))
                .await
                .unwrap();
            updates
                .wait_for(|snapshot| {
                    snapshot.domains()[&Domain::Metadata]
                        .observed()
                        .at_or_after(&written)
                        == Some(true)
                })
                .await
                .unwrap();
            lone.push(started.elapsed());
            tokio::time::sleep(Duration::from_millis(730)).await;
        }
        lone.sort();
        println!("writes: 40/s for {seconds}s");
        println!(
            "before  metadata reads (one per tick signal): {:.1}/s",
            signalled as f64 / seconds as f64
        );
        println!(
            "after   metadata reads:                       {:.1}/s",
            read as f64 / seconds as f64
        );
        println!(
            "after   lone write to read started, median:   {:?}",
            lone[lone.len() / 2]
        );
        counting.abort();
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn start_reads_each_checkout_once_and_a_fetch_only_the_rows_it_moved() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let caches = tempfile::tempdir().unwrap();
        fixture.ctx.caches = wt_runtime::CacheStore::new(caches.path().to_path_buf(), "test");
        let main = fixture.ctx.config.paths.main_clone.clone();
        let git = move |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&main)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        // "one" tracks origin/feature/one, which a fetch is about to move.
        git(&[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ]);
        git(&["update-ref", "refs/remotes/origin/feature/one", "HEAD"]);
        git(&["config", "branch.feature/one.remote", "origin"]);
        git(&[
            "config",
            "branch.feature/one.merge",
            "refs/heads/feature/one",
        ]);
        git(&["commit", "-q", "--allow-empty", "-m", "upstream moved"]);
        let behind = |local: &LocalSources| {
            local.git.snapshot().data().and_then(|rows| {
                rows.iter()
                    .find(|row| row.worktree.target.slug() == "one")
                    .and_then(|row| row.status.as_ref()?.behind)
            })
        };
        let count = |probe: &ReadProbe, slug: &str| {
            probe
                .lock()
                .unwrap()
                .iter()
                .filter(|read| *read == slug)
                .count()
        };

        // A cold start: the host asks for the first load, the terminal asks
        // again a moment later, and wt's own origin fetch lands meanwhile.
        let probe = ReadProbe::default();
        let scope = TaskScope::new();
        let local = start_probed(&scope, &fixture.ctx, Some(probe.clone()));
        local.board.refresh();
        // What the fetch and its ref maintenance do in the main clone: move
        // a remote-tracking ref, take and drop a lock beside it, and rewrite
        // the config with the bytes it already had.
        git(&["update-ref", "refs/remotes/origin/feature/one", "HEAD"]);
        git(&["config", "branch.feature/one.remote", "origin"]);
        tokio::time::sleep(Duration::from_millis(250)).await;
        local.board.refresh();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(*local.git.snapshot().state(), SourceState::Ready);
        assert_eq!(count(&probe, "main"), 1, "{:?}", probe.lock().unwrap());
        assert_eq!(count(&probe, "two"), 1, "{:?}", probe.lock().unwrap());
        // The row tracking the moved ref is read again only if its first
        // read started before the ref moved; either way it shows the move.
        assert!(
            (1..=2).contains(&count(&probe, "one")),
            "{:?}",
            probe.lock().unwrap()
        );
        assert_eq!(behind(&local), Some(1));
        scope.shutdown(Duration::from_secs(5)).await.unwrap();

        // A warm start, with the inventory restored from the cache and its
        // checkouts watched before the first listing returns.
        assert!(caches.path().join("git.json").exists());
        let probe = ReadProbe::default();
        let scope = TaskScope::new();
        let local = start_probed(&scope, &fixture.ctx, Some(probe.clone()));
        local.board.refresh();
        tokio::time::sleep(Duration::from_millis(250)).await;
        local.board.refresh();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(*local.git.snapshot().state(), SourceState::Ready);
        for slug in ["main", "one", "two"] {
            assert_eq!(
                count(&probe, slug),
                1,
                "{slug}: {:?}",
                probe.lock().unwrap()
            );
        }
        // A later fetch that moves the ref reads the row that tracks it and
        // no other.
        git(&[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "upstream moved again",
        ]);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let before = probe.lock().unwrap().len();
        git(&["update-ref", "refs/remotes/origin/feature/one", "HEAD"]);
        git(&["config", "branch.feature/one.remote", "origin"]);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let later = probe.lock().unwrap()[before..].to_vec();
        if freshness::POLLING {
            assert_eq!(later, ["one"]);
        } else {
            // Notifications report the lock files and renames one by one,
            // and their timing decides whether the row is read once or
            // again; what must hold is that no other row is read.
            assert!(
                !later.is_empty() && later.iter().all(|slug| slug == "one"),
                "{later:?}"
            );
        }
        assert_eq!(behind(&local), Some(2));
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }

    /// Measurement, not a check: detection latency, the detector's idle
    /// cost and how often the fleet is read with nobody asking, on a fleet
    /// shaped like a real one. Run with
    /// `cargo test -p wt-sources timing_of_detection -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "timing measurement over 41 checkouts of 16,000 files"]
    async fn timing_of_detection_on_a_fleet_shaped_like_a_real_one() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let root = fixture.ctx.config.paths.worktree_root.clone();
        let main = fixture.ctx.config.paths.main_clone.clone();
        let git_in = |directory: &std::path::Path, args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        for directory in 0..160 {
            let path = main.join(format!("src/d{directory:03}"));
            std::fs::create_dir_all(&path).unwrap();
            for file in 0..100 {
                std::fs::write(path.join(format!("f{file:03}.txt")), "content\n").unwrap();
            }
        }
        git_in(&main, &["add", "src"]);
        git_in(&main, &["commit", "-q", "-m", "files"]);
        git_in(
            &main,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/repo.git",
            ],
        );
        for index in 0..38 {
            let name = format!("n{index:02}");
            git_in(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("feature/{name}"),
                    root.join(&name).to_str().unwrap(),
                    "main",
                ],
            );
            git_in(
                &main,
                &[
                    "update-ref",
                    &format!("refs/remotes/origin/feature/{name}"),
                    "HEAD",
                ],
            );
            git_in(
                &main,
                &["config", &format!("branch.feature/{name}.remote"), "origin"],
            );
            git_in(
                &main,
                &[
                    "config",
                    &format!("branch.feature/{name}.merge"),
                    &format!("refs/heads/feature/{name}"),
                ],
            );
        }
        let probe = ReadProbe::default();
        let scope = TaskScope::new();
        let local = start_probed(&scope, &fixture.ctx, Some(probe.clone()));
        let mut updates = local.git.subscribe();
        local.board.refresh();
        updates
            .wait_for(|snapshot| {
                *snapshot.state() == SourceState::Ready && snapshot.data().is_some()
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let row = |snapshot: &SourceSnapshot<Vec<WorktreeSnapshot>>, slug: &str| {
            snapshot.data().and_then(|rows| {
                rows.iter()
                    .find(|row| row.worktree.target.slug() == slug)
                    .cloned()
            })
        };
        let median = |mut samples: Vec<Duration>| {
            samples.sort();
            (samples[samples.len() / 2], samples[samples.len() - 1])
        };
        // HEAD moves: a commit in a linked checkout.
        let mut head = Vec::new();
        for round in 0..6 {
            let slug = format!("n{:02}", round * 5);
            let before = row(&local.git.snapshot(), &slug)
                .unwrap()
                .status
                .unwrap()
                .head_sha;
            git_in(
                &root.join(&slug),
                &["commit", "-q", "--allow-empty", "-m", "moved"],
            );
            let started = std::time::Instant::now();
            updates
                .wait_for(|snapshot| {
                    row(snapshot, &slug)
                        .and_then(|row| row.status)
                        .map(|status| status.head_sha)
                        != Some(before.clone())
                })
                .await
                .unwrap();
            head.push(started.elapsed());
            tokio::time::sleep(Duration::from_millis(1370)).await;
        }
        // The index changes: a tracked file is staged.
        let mut index = Vec::new();
        for round in 0..6 {
            let slug = format!("n{:02}", round * 5 + 1);
            std::fs::write(
                root.join(&slug).join("src/d000/f000.txt"),
                format!("edit {round}\n"),
            )
            .unwrap();
            git_in(&root.join(&slug), &["add", "src/d000/f000.txt"]);
            let started = std::time::Instant::now();
            updates
                .wait_for(|snapshot| dirty(snapshot, &slug) == Some(true))
                .await
                .unwrap();
            index.push(started.elapsed());
            tokio::time::sleep(Duration::from_millis(1370)).await;
        }
        // A tracked ref moves: the upstream of a checkout, as a fetch does.
        git_in(&main, &["commit", "-q", "--allow-empty", "-m", "upstream"]);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut upstream = Vec::new();
        for round in 0..6 {
            let slug = format!("n{:02}", round * 5 + 2);
            git_in(
                &main,
                &[
                    "update-ref",
                    &format!("refs/remotes/origin/feature/{slug}"),
                    "HEAD",
                ],
            );
            let started = std::time::Instant::now();
            updates
                .wait_for(|snapshot| {
                    row(snapshot, &slug)
                        .and_then(|row| row.status)
                        .and_then(|status| status.behind)
                        .unwrap_or(0)
                        > 0
                })
                .await
                .unwrap();
            upstream.push(started.elapsed());
            tokio::time::sleep(Duration::from_millis(1370)).await;
        }
        // Idle: the detector's own cost, and what is read with nobody asking.
        tokio::time::sleep(Duration::from_secs(5)).await;
        let cpu = || {
            let output = std::process::Command::new("ps")
                .args(["-o", "cputime=", "-p", &std::process::id().to_string()])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            text.split(':').fold(0.0, |total, part| {
                total * 60.0 + part.parse::<f64>().unwrap_or(0.0)
            })
        };
        let window = Duration::from_secs(120);
        let (cpu_before, reads_before) = (cpu(), probe.lock().unwrap().len());
        tokio::time::sleep(window).await;
        let (cpu_after, reads) = (cpu(), probe.lock().unwrap()[reads_before..].to_vec());
        let most = reads
            .iter()
            .fold(
                std::collections::BTreeMap::<&str, usize>::new(),
                |mut counts, slug| {
                    *counts.entry(slug).or_default() += 1;
                    counts
                },
            )
            .into_values()
            .max()
            .unwrap_or(0);
        println!("checkouts: 41, tracked files each: 16,001");
        println!(
            "HEAD moved to published, median / max:        {:?}",
            median(head)
        );
        println!(
            "index changed to published, median / max:     {:?}",
            median(index)
        );
        println!(
            "upstream ref moved to published, median / max: {:?}",
            median(upstream)
        );
        println!(
            "idle for {window:?}: process CPU {:.2}% of a core (scanner, sources and runtime; git children excluded)",
            (cpu_after - cpu_before) / window.as_secs_f64() * 100.0
        );
        println!(
            "idle for {window:?}: {} status reads with nobody asking ({:.0}/min), at most {most} of one checkout",
            reads.len(),
            reads.len() as f64 * 60.0 / window.as_secs_f64()
        );
        scope.shutdown(Duration::from_secs(5)).await.unwrap();
        fixture.close().await.unwrap();
    }
}
