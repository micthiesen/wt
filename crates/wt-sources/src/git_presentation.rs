//! Bounded, cached Git facts used by the live worktree presentation.
//!
//! Git inventory already supplies status counts. This lane adds facts that
//! need extra Git or filesystem reads, and only recomputes a row when its
//! identity, HEAD/status, fork-base record, PR, index, or rebase state changes.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{fs, io::AsyncReadExt};
use tokio_util::sync::CancellationToken;
use wt_board::{Board, GitPresentation, LandingKind};
use wt_core::Domain;
use wt_github::{GithubData, PullRequest};
use wt_platform::process::{CommandSpec, ProcessError, ProcessOutput};
use wt_runtime::{
    DiskCache, Persistence, RefreshPolicy, SourceHandle, SourceSnapshot, SourceSpec, SourceState,
    Stamp, TaskScope, derived_channel, leaf_channel,
};
use wt_vcs::WorktreeSnapshot;

use crate::local_source::Metadata;
use wt_app_core::context::AppContext;

const MAX_CONCURRENT_ROWS: usize = 4;
/// Row signatures read at once: file stats only, no subprocess.
const MAX_CONCURRENT_SIGNATURES: usize = 16;
/// How often a pass that is still reading rows publishes the ones it has.
/// Each publish rebuilds the board, so rows that land together go together.
const PARTIAL_PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
const GIT_TIMEOUT: Duration = Duration::from_secs(8);
/// Failed reads in a row before a worktree's failure fails the whole lane.
const FAILED_AFTER_READS: u32 = 2;
const GIT_OUTPUT_LIMIT: usize = 1024 * 1024;
/// Dirty rows re-read their diff stat at most this often: editing an already
/// modified file changes neither the index nor the status counts. Only the
/// working-tree probes rerun on this tick; ref-derived facts follow the row
/// signature.
const ACTIVITY_REFRESH: Duration = Duration::from_secs(60);
/// Untracked files counted line by line for the diff stat; beyond either
/// per-file bound a file still counts as changed but adds no lines.
const MAX_UNTRACKED_FILES: usize = 500;
const MAX_UNTRACKED_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Total untracked bytes streamed per row and pass. Counting stops there, so
/// the added-line count is a lower bound for very large untracked trees.
const MAX_UNTRACKED_TOTAL_BYTES: u64 = 8 * 1024 * 1024;

pub type PresentationMap = BTreeMap<String, GitFact>;

/// `merge-tree` results keyed on the exact `(HEAD sha, base sha)` pair, so the
/// probe runs once per pair. `None` values are
/// a known-unknown result, such as a Git without `merge-tree --write-tree`.
type ConflictCache = std::sync::Mutex<HashMap<(String, String), Option<Vec<String>>>>;

/// Inputs recorded by a full enrichment that later cheap passes reuse.
#[derive(Clone, Debug, Default)]
struct ActivityAnchors {
    /// Fork point the diff stat is measured from.
    merge_base: Option<String>,
    /// The `(HEAD sha, base sha)` pair whose conflict result this row uses.
    conflict_pair: Option<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFact {
    pub(crate) identity: FactIdentity,
    pub(crate) presentation: GitPresentation,
    /// Where the row's own work starts: its merge base with its base branch.
    #[serde(default)]
    pub(crate) merge_base: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FactIdentity {
    pub(crate) path: String,
    pub(crate) branch: String,
    pub(crate) head: Option<String>,
    pub(crate) base_branch: String,
    pub(crate) base_sha: Option<String>,
    pub(crate) pr: Option<PrIdentity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PrIdentity {
    pub(crate) number: u64,
    pub(crate) title: String,
    pub(crate) head_oid: Option<String>,
    pub(crate) state: String,
    pub(crate) base: String,
    pub(crate) merge_oid: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct RowSignature<'a> {
    key: String,
    path: &'a str,
    branch: &'a str,
    head: Option<&'a str>,
    status: Option<StatusSignature<'a>>,
    base_branch: Option<&'a str>,
    base_sha: Option<&'a str>,
    pr: Option<PrSignature<'a>>,
    index: FileStamp,
    rebase_merge: FileStamp,
    rebase_apply: FileStamp,
    base_ref: Vec<FileStamp>,
    production_ref: Vec<FileStamp>,
    deployed_refs: Vec<FileStamp>,
    packed_refs: FileStamp,
}

#[derive(Clone, Debug, Serialize)]
struct StatusSignature<'a> {
    branch: Option<&'a str>,
    head: Option<&'a str>,
    upstream: Option<&'a str>,
    ahead: Option<u32>,
    behind: Option<u32>,
    tracked: u32,
    untracked: u32,
}

#[derive(Clone, Debug, Serialize)]
struct PrSignature<'a> {
    title: &'a str,
    state: &'a str,
    base: &'a str,
    merge_oid: Option<&'a str>,
    head_oid: Option<&'a str>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct FileStamp {
    exists: bool,
    len: u64,
    modified_ns: Option<u128>,
}

#[derive(Clone)]
struct CachedRow {
    signature: String,
    identity: FactIdentity,
    presentation: GitPresentation,
    retry_after: Option<tokio::time::Instant>,
    /// Reads in a row that failed for this signature. One failed read is
    /// retried before the lane reports it: a checkout mid-operation can fail
    /// a probe that its next read passes.
    failures: u32,
    /// `ACTIVITY_REFRESH` bucket the diff stat was read in; `None` when
    /// the row was clean.
    activity_epoch: Option<u64>,
    anchors: ActivityAnchors,
}

impl CachedRow {
    fn fact(&self) -> GitFact {
        GitFact {
            identity: self.identity.clone(),
            presentation: self.presentation.clone(),
            merge_base: self.anchors.merge_base.clone(),
        }
    }
}

/// A row whose facts must be read in full: its key, signature, identity,
/// inputs, the facts to keep showing if the read fails with the failed reads
/// behind them, and activity epoch.
type EnrichProbe = (
    String,
    String,
    FactIdentity,
    WorktreeSnapshot,
    Option<PullRequest>,
    Option<(GitPresentation, u32)>,
    Option<u64>,
);

/// A dirty row whose diff stat alone is due: key, checkout, fork point and
/// activity epoch.
type DiffProbe = (String, PathBuf, Option<String>, Option<u64>);

enum Probe {
    Enrich(Box<EnrichProbe>),
    Diff(DiffProbe),
}

enum Probed {
    Enriched(String, Box<CachedRow>),
    Diff(String, Option<wt_board::DiffStat>, Option<u64>),
}

/// What the board shows while a pass is still reading rows: last pass's
/// facts for the rows not read yet, each replaced as its read lands, so one
/// slow checkout no longer holds back every other row.
struct PartialFacts {
    /// `None` when the pass publishes once, at its end: the lane still
    /// shows facts restored from disk, which are never republished as live.
    shown: Option<PresentationMap>,
    remaining: usize,
    published_at: tokio::time::Instant,
    unpublished: bool,
}

impl PartialFacts {
    fn new(
        last_published: Option<&PresentationMap>,
        shows_facts: bool,
        current_keys: &std::collections::HashSet<String>,
        probes: usize,
    ) -> Self {
        let shown = match last_published {
            Some(published) => Some(
                published
                    .iter()
                    .filter(|(key, _)| current_keys.contains(*key))
                    .map(|(key, fact)| (key.clone(), fact.clone()))
                    .collect(),
            ),
            // Shown but never published by this process: restored.
            None if shows_facts => None,
            None => Some(PresentationMap::new()),
        };
        Self {
            shown,
            remaining: probes,
            published_at: tokio::time::Instant::now(),
            unpublished: false,
        }
    }

    /// Take one finished row from the cache. Returns the facts to publish
    /// now: only when something changed, other rows are still being read
    /// (the pass publishes its own result when none are), and the last
    /// partial publish is at least `PARTIAL_PUBLISH_INTERVAL` old.
    fn land(&mut self, key: String, cache: &HashMap<String, CachedRow>) -> Option<PresentationMap> {
        self.remaining = self.remaining.saturating_sub(1);
        let shown = self.shown.as_mut()?;
        if let Some(cached) = cache.get(&key) {
            let fact = cached.fact();
            self.unpublished |= shown.get(&key) != Some(&fact);
            shown.insert(key, fact);
        }
        if !self.unpublished
            || self.remaining == 0
            || self.published_at.elapsed() < PARTIAL_PUBLISH_INTERVAL
        {
            return None;
        }
        self.published_at = tokio::time::Instant::now();
        self.unpublished = false;
        Some(shown.clone())
    }
}

/// The facts survive restarts as restored display data. A restored fact only
/// applies to a row whose current identity (path, branch, HEAD, base, PR)
/// still matches, so stale facts never attach to a changed worktree.
fn facts_spec(context: &AppContext) -> SourceSpec<PresentationMap> {
    SourceSpec {
        name: "git-presentation",
        domain: Domain::Presentation,
        persistence: Persistence::Disk(DiskCache::new(&context.caches)),
        policy: RefreshPolicy::default(),
    }
}

/// The row on screen's diff stat rereads (`local_source::DiffRereads`):
/// which row's to read again and how often, and a count of reads that moved
/// its line counts.
pub struct SelectedDiff {
    pub due: tokio::sync::watch::Receiver<Option<(String, u64)>>,
    pub moved: Arc<std::sync::atomic::AtomicU64>,
}

impl SelectedDiff {
    /// No row is ever on screen.
    pub fn idle() -> Self {
        #[expect(
            clippy::disallowed_methods,
            reason = "which row's diff stat to read again: a control signal, not board data"
        )]
        let (_, due) = tokio::sync::watch::channel(None);
        Self {
            due,
            moved: Arc::default(),
        }
    }
}

/// Start the host-local facts lane. It consumes prepared inputs and performs
/// bounded Git work off the input/render path. It reads only the worktrees a
/// live Git scan names; restored facts stay shown until then.
pub fn start(
    scope: &TaskScope,
    context: &AppContext,
    git: SourceHandle<Vec<WorktreeSnapshot>>,
    metadata: SourceHandle<Metadata>,
    github: SourceHandle<GithubData>,
    deploys: SourceHandle<crate::deploy_source::DeploySnapshot>,
    selected: SelectedDiff,
) -> SourceHandle<PresentationMap> {
    let SelectedDiff {
        due: mut diff_due,
        moved: diff_moved,
    } = selected;
    let (source, mut publisher) = leaf_channel(scope, facts_spec(context));
    let cancellation = scope.token();
    let context = context.clone();
    let shown_facts = source.view();
    scope.spawn(async move {
        let mut git_updates = git.subscribe();
        let mut metadata_updates = metadata.subscribe();
        let mut github_updates = github.subscribe();
        // Only a wake-up: a moved deployed ref changes the row signatures,
        // and the proof itself is read from Git.
        let mut deploy_updates = deploys.subscribe();
        git_updates.mark_changed();
        metadata_updates.mark_changed();
        github_updates.mark_changed();
        let mut cache = HashMap::<String, CachedRow>::new();
        let conflicts = Arc::new(ConflictCache::default());
        let mut last_published: Option<PresentationMap> = None;
        let mut last_state: Option<SourceState> = None;
        // When the inputs of the last complete pass were sampled.
        let mut last_observed: Option<Stamp> = None;
        let mut activity_tick = tokio::time::interval(ACTIVITY_REFRESH);
        activity_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut diff_open = true;

        loop {
            let retry_at = cache.values().filter_map(|row| row.retry_after).min();
            let retry_timer = async move {
                if let Some(retry_at) = retry_at {
                    tokio::time::sleep_until(retry_at).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    git.refresh(); metadata.refresh(); github.refresh();
                    continue;
                }
                changed = git_updates.changed() => if changed.is_err() { break; },
                changed = metadata_updates.changed() => if changed.is_err() { break; },
                changed = github_updates.changed() => if changed.is_err() { break; },
                changed = deploy_updates.changed() => {
                    if changed.is_err() { break; }
                    deploy_updates.borrow_and_update();
                },
                _ = retry_timer => {},
                _ = activity_tick.tick() => {},
                changed = diff_due.changed(), if diff_open => diff_open = changed.is_ok(),
            }

            let observed = Stamp::now();
            let git_snapshot = git_updates.borrow_and_update().clone();
            let metadata_snapshot = metadata_updates.borrow_and_update().clone();
            let github_snapshot = github_updates.borrow_and_update().clone();
            // Without inputs the last facts (live or restored) stay shown. The
            // row set comes from Git: a restored inventory may name removed
            // worktrees, so it never keys probes published as live facts.
            let Some(rows) = git_snapshot
                .data()
                .map(Arc::as_ref)
                .filter(|_| scanned_live(&git_snapshot))
            else {
                publisher.set_state(git_snapshot.state().clone());
                continue;
            };
            let Some(state) = metadata_snapshot.data().map(Arc::as_ref) else {
                publisher.set_state(metadata_snapshot.state().clone());
                continue;
            };
            let prs = github_snapshot.data().map(Arc::as_ref);
            let live_rows = rows
                .iter()
                .filter(|row| !row.worktree.is_main)
                .collect::<Vec<_>>();
            // Signatures are a dozen stats per row. Read side by side, they
            // cost one row's worth of waiting instead of the fleet's.
            let deployed_refs = deployed_ref_stamps(&context).await;
            let (context_for_signatures, deployed_refs, signed_rows) =
                (&context, &deployed_refs, &live_rows);
            // By index: a borrowed item makes the stream's closure too
            // specific for this task, which must be `Send`.
            let signatures = stream::iter(0..live_rows.len())
                .map(|index| async move {
                    let row = signed_rows[index];
                    let pr = prs.and_then(|data| data.prs.get(&row.worktree.target.branch));
                    let signature =
                        row_signature(row, state, pr, context_for_signatures, deployed_refs).await;
                    serde_json::to_string(&signature).unwrap_or_default()
                })
                .buffered(MAX_CONCURRENT_SIGNATURES)
                .collect::<Vec<_>>()
                .await;
            let mut keyed = Vec::with_capacity(rows.len());
            let mut ticked = Vec::new();
            for (row, serialized) in live_rows.into_iter().zip(signatures) {
                let target = &row.worktree.target;
                let key = wt_core::worktree_target_key(target);
                let pr = prs.and_then(|data| data.prs.get(&target.branch));
                let identity = fact_identity(row, state, pr, &context.config.branch.base);
                // The row on screen asks for its diff stat again with each
                // of its rereads (`local_source::reread_selected`): its own
                // epoch then moves, and no other row's does.
                let epoch = activity_epoch(row, SystemTime::now()).map(|epoch| {
                    match diff_due.borrow().as_ref() {
                        Some((due, generation)) if *due == key => {
                            epoch ^ (generation.wrapping_add(1) << 40)
                        }
                        _ => epoch,
                    }
                });
                if let Some(cached) = cache.get(&key).filter(|cached| {
                    cached.signature == serialized
                        && cached
                            .retry_after
                            .is_none_or(|retry_after| retry_after > tokio::time::Instant::now())
                }) {
                    // Ref-derived facts are covered by the signature; only
                    // the working-tree diff can drift without it changing.
                    if cached.activity_epoch != epoch {
                        ticked.push((
                            key,
                            PathBuf::from(&target.path),
                            cached.anchors.merge_base.clone(),
                            epoch,
                        ));
                    }
                    continue;
                }
                let previous = cache
                    .get(&key)
                    .filter(|cached| cached.signature == serialized)
                    .map(|cached| (cached.presentation.clone(), cached.failures));
                if previous.is_none() {
                    // A changed ref, index, or rebase marker can invalidate
                    // facts without changing HEAD or the prepared row. Drop
                    // that proof before awaiting its replacement probes.
                    cache.remove(&key);
                }
                keyed.push((
                    key,
                    serialized,
                    identity,
                    row.clone(),
                    pr.cloned(),
                    previous,
                    epoch,
                ));
            }

            let current_keys = rows
                .iter()
                .filter(|row| !row.worktree.is_main)
                .map(|row| wt_core::worktree_target_key(&row.worktree.target))
                .collect::<std::collections::HashSet<_>>();
            cache.retain(|key, _| current_keys.contains(key));

            // Invalidation controls which probes must run, not which last
            // observation the display may show. Keep that observation and its
            // stamp until the replacement is ready. The overlay still rejects
            // facts whose checkout/HEAD/base/PR identity changed. This source
            // exposes only a display handle, never confirmed safety evidence.
            let retained = presentation_map(&cache);
            if last_published
                .as_ref()
                .is_some_and(|published| *published != retained)
            {
                publisher.set_state(SourceState::Refreshing);
                last_state = Some(SourceState::Refreshing);
            }

            let mut partial = PartialFacts::new(
                last_published.as_ref(),
                shown_facts.snapshot().data().is_some(),
                &current_keys,
                keyed.len() + ticked.len(),
            );
            let context_for_rows = &context;
            let state_for_rows = state;
            let conflicts_for_rows = &conflicts;
            let cancellation_for_rows = &cancellation;
            let mut probes = std::pin::pin!(
                stream::iter(
                    keyed
                        .into_iter()
                        .map(|probe| Probe::Enrich(Box::new(probe)))
                        .chain(ticked.into_iter().map(Probe::Diff)),
                )
                .map(|probe| async move {
                    let cancellation = cancellation_for_rows.child_token();
                    match probe {
                        Probe::Enrich(probe) => {
                            let (key, signature, identity, row, pr, previous, epoch) = *probe;
                            let (mut presentation, needs_retry, anchors) = enrich(
                                context_for_rows,
                                &row,
                                state_for_rows,
                                pr.as_ref(),
                                conflicts_for_rows,
                                &cancellation,
                            )
                            .await;
                            let failures = if needs_retry {
                                previous.as_ref().map_or(0, |(_, failures)| *failures) + 1
                            } else {
                                0
                            };
                            if needs_retry && let Some((previous, _)) = previous {
                                let error = presentation.error.clone();
                                presentation = previous;
                                presentation.error = error;
                            }
                            Probed::Enriched(
                                key,
                                Box::new(CachedRow {
                                    signature,
                                    identity,
                                    presentation,
                                    retry_after: needs_retry.then(|| {
                                        tokio::time::Instant::now() + Duration::from_secs(3)
                                    }),
                                    failures,
                                    activity_epoch: epoch,
                                    anchors,
                                }),
                            )
                        }
                        Probe::Diff((key, path, merge_base, epoch)) => {
                            let diff = match &merge_base {
                                Some(merge_base) => {
                                    diff_stat(context_for_rows, &path, merge_base, &cancellation)
                                        .await
                                }
                                None => None,
                            };
                            Probed::Diff(key, diff, epoch)
                        }
                    }
                })
                .buffer_unordered(MAX_CONCURRENT_ROWS)
            );
            loop {
                let probed = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => break,
                    probed = probes.next() => probed,
                };
                let Some(probed) = probed else {
                    break;
                };
                let key = match probed {
                    Probed::Enriched(key, row) => {
                        cache.insert(key.clone(), *row);
                        key
                    }
                    Probed::Diff(key, diff, epoch) => {
                        if let Some(cached) = cache.get_mut(&key) {
                            cached.activity_epoch = epoch;
                            if diff.is_some() {
                                // Tells the selected row's reread that its
                                // row still moves, so it does not back off.
                                if cached.presentation.diff != diff {
                                    diff_moved.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                                cached.presentation.diff = diff;
                            }
                        }
                        key
                    }
                };
                if let Some(shown) = partial.land(key, &cache) {
                    // The rows still being read keep their old facts, so the
                    // lane claims no newer read than its last complete one.
                    publisher.publish_live_with_state(
                        shown.clone(),
                        last_observed.unwrap_or(observed),
                        SourceState::Refreshing,
                    );
                    last_published = Some(shown);
                    last_state = Some(SourceState::Refreshing);
                }
            }
            if cancellation.is_cancelled() {
                break;
            }
            if let Ok(mut conflicts) = conflicts.lock() {
                let live = cache
                    .values()
                    .filter_map(|row| row.anchors.conflict_pair.as_ref())
                    .collect::<std::collections::HashSet<_>>();
                conflicts.retain(|pair, _| live.contains(pair));
            }

            let presentation = presentation_map(&cache);
            let mut state = SourceState::combine([
                ("Git", git_snapshot.state()),
                ("State", metadata_snapshot.state()),
                ("GitHub", github_snapshot.state()),
            ]);
            // The row shows its own error at once; the lane only once a
            // retry failed too.
            let failed_rows = cache
                .values()
                .filter(|row| row.failures >= FAILED_AFTER_READS)
                .count();
            if failed_rows > 0 && !matches!(state, SourceState::Failed(_)) {
                state = SourceState::Failed(
                    format!(
                        "Git presentation could not refresh {failed_rows} worktree(s); retrying"
                    )
                    .into(),
                );
            }
            if last_published.as_ref() != Some(&presentation) || last_state.as_ref() != Some(&state)
            {
                publisher.publish_live_with_state(presentation.clone(), observed, state.clone());
                last_published = Some(presentation);
                last_state = Some(state);
                last_observed = Some(observed);
            }
        }
    });
    source.view()
}

/// Attach Git facts to rows by stable target key. Remote rows without a local
/// producer remain unchanged, including rows with matching local slugs.
pub fn overlay(
    scope: &TaskScope,
    board: SourceHandle<Board>,
    facts: SourceHandle<PresentationMap>,
    git: SourceHandle<Vec<WorktreeSnapshot>>,
    metadata: SourceHandle<Metadata>,
    github: SourceHandle<GithubData>,
    configured_base: String,
) -> SourceHandle<Board> {
    let (source, mut publisher) = derived_channel(scope, "git-presentation-board");
    let cancellation = scope.token();
    scope.spawn(async move {
        let mut board_updates = board.subscribe();
        let mut fact_updates = facts.subscribe();
        let mut git_updates = git.subscribe();
        let mut metadata_updates = metadata.subscribe();
        let mut github_updates = github.subscribe();
        board_updates.mark_changed();
        fact_updates.mark_changed();
        git_updates.mark_changed();
        metadata_updates.mark_changed();
        github_updates.mark_changed();
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    // The board's own inputs reach the Git, state and GitHub
                    // leaves; forwarding to them here as well would ask them
                    // twice, and a second named-row read supersedes the first.
                    let demand = publisher.take_demand();
                    board.forward(&demand); facts.forward(&demand); continue;
                }
                changed = board_updates.changed() => if changed.is_err() { break; },
                changed = fact_updates.changed() => if changed.is_err() { break; },
                changed = git_updates.changed() => if changed.is_err() { break; },
                changed = metadata_updates.changed() => if changed.is_err() { break; },
                changed = github_updates.changed() => if changed.is_err() { break; },
            }
            let base = board_updates.borrow_and_update().clone();
            let fact_snapshot = fact_updates.borrow_and_update().clone();
            let git_snapshot = git_updates.borrow_and_update().clone();
            let metadata_snapshot = metadata_updates.borrow_and_update().clone();
            let github_snapshot = github_updates.borrow_and_update().clone();
            let current = current_identities(
                &git_snapshot,
                &metadata_snapshot,
                &github_snapshot,
                &configured_base,
            );
            let next = compose(base, &fact_snapshot, &current);
            publisher.publish_if_changed(next);
        }
    });
    source
}

fn compose(
    base: SourceSnapshot<Board>,
    facts: &SourceSnapshot<PresentationMap>,
    current: &HashMap<String, FactIdentity>,
) -> SourceSnapshot<Board> {
    // Unmatched cached facts do not contribute to the board. In particular,
    // another host's rows cannot inherit this host's restored provenance.
    let mut applied = false;
    let has_local_rows = base.data().is_some_and(|board| {
        board
            .rows
            .iter()
            .any(|row| !wt_core::is_remote_worktree_ledger_key(&row.key))
    });
    let prepared = base.data().map(|board| {
        let mut board = board.as_ref().clone();
        if let Some(data) = facts.data() {
            applied = apply_facts(&mut board, data, current);
        }
        Arc::new(board)
    });
    let state = match (base.state(), facts.state()) {
        (SourceState::Failed(error), _) => SourceState::Failed(error.clone()),
        (_, SourceState::Failed(error)) if has_local_rows => {
            applied = true; // The source error contributes visible state.
            SourceState::Failed(format!("Git presentation: {error}").into())
        }
        (state, _) => state.clone(),
    };
    let mut next = base.with_data(prepared).with_state(state);
    if applied {
        next = next.with_input(facts);
    }
    next
}

fn scanned_live(git: &SourceSnapshot<Vec<WorktreeSnapshot>>) -> bool {
    git.domains()
        .get(&Domain::Git)
        .is_some_and(|meta| meta.is_live())
}

fn presentation_map(cache: &HashMap<String, CachedRow>) -> PresentationMap {
    cache
        .iter()
        .map(|(key, cached)| (key.clone(), cached.fact()))
        .collect()
}

fn current_identities(
    git: &SourceSnapshot<Vec<WorktreeSnapshot>>,
    metadata: &SourceSnapshot<Metadata>,
    github: &SourceSnapshot<GithubData>,
    configured_base: &str,
) -> HashMap<String, FactIdentity> {
    let (Some(rows), Some(state)) = (git.data(), metadata.data().map(Arc::as_ref)) else {
        return HashMap::new();
    };
    // Without GitHub data the facts were computed with no PR, as here.
    let prs = github.data();
    rows.iter()
        .filter(|row| !row.worktree.is_main)
        .map(|row| {
            let target = &row.worktree.target;
            let key = wt_core::worktree_target_key(target);
            let pr = prs.and_then(|data| data.prs.get(&target.branch));
            (key, fact_identity(row, state, pr, configured_base))
        })
        .collect()
}

fn apply_facts(
    board: &mut Board,
    facts: &PresentationMap,
    current: &HashMap<String, FactIdentity>,
) -> bool {
    let mut applied = false;
    for row in &mut board.rows {
        if let Some(fact) = facts.get(&row.key)
            && current.get(&row.key) == Some(&fact.identity)
            && fact.identity.head.as_deref() == row.git.head_sha.as_deref()
        {
            applied = true;
            row.git.landed_on = fact.presentation.landed_on;
            row.git.landed_at_ms = fact.presentation.landed_at_ms;
            row.git.deploys = fact.presentation.deploys;
            row.git.rebasing = fact.presentation.rebasing;
            row.git
                .conflict_files
                .clone_from(&fact.presentation.conflict_files);
            row.git.pr_title.clone_from(&fact.presentation.pr_title);
            row.git
                .first_commit_title
                .clone_from(&fact.presentation.first_commit_title);
            row.git
                .base_conflicts
                .clone_from(&fact.presentation.base_conflicts);
            row.git.diff = fact.presentation.diff;
            row.git.last_commit_ms = fact.presentation.last_commit_ms;
            row.git.created_ms = fact.presentation.created_ms;
            row.git.base_ahead = fact.presentation.base_ahead;
            row.git.base_behind = fact.presentation.base_behind;
            if let Some(error) = &fact.presentation.error {
                row.git.error = Some(match row.git.error.take() {
                    Some(existing) if !existing.is_empty() => format!("{existing}; {error}"),
                    _ => error.clone(),
                });
            }
        }
    }
    applied
}

/// Stamps of the deployed refs, which live in the main clone and are the
/// same for every row.
async fn deployed_ref_stamps(context: &AppContext) -> Vec<FileStamp> {
    let main_clone = &context.config.paths.main_clone;
    let main_common = Some(main_clone.join(".git"))
        .filter(|git| git.is_dir())
        .unwrap_or_else(|| main_clone.clone());
    let mut deployed_refs = Vec::new();
    for (stage, _) in context.config.environments.probed() {
        deployed_refs.push(file_stamp(&main_common.join(stage.deployed_ref())).await);
    }
    deployed_refs
}

async fn row_signature<'a>(
    row: &'a WorktreeSnapshot,
    state: &'a Value,
    pr: Option<&'a PullRequest>,
    context: &AppContext,
    deployed_refs: &[FileStamp],
) -> RowSignature<'a> {
    let worktree = &row.worktree;
    let (index, rebase_merge, rebase_apply, base_ref, production_ref, packed_refs) =
        if let Some(git_dir) = &worktree.git_dir {
            let common = worktree.common_dir.as_deref().unwrap_or(git_dir);
            let stored_base = state
                .get("slugs")
                .and_then(|slugs| slugs.get(worktree.target.slug()))
                .and_then(|entry| entry.get("baseBranch"))
                .and_then(Value::as_str)
                .filter(|base| !base.is_empty())
                .unwrap_or(&context.config.branch.base);
            let base_paths = ref_paths(common, stored_base);
            let production_paths = context
                .config
                .branch
                .production
                .as_deref()
                .map(|r| ref_paths(common, r))
                .unwrap_or_default();
            let index_path = git_dir.join("index");
            let rebase_merge_path = git_dir.join("rebase-merge");
            let rebase_apply_path = git_dir.join("rebase-apply");
            let mut future = Vec::new();
            future.push(file_stamp(&index_path));
            future.push(file_stamp(&rebase_merge_path));
            future.push(file_stamp(&rebase_apply_path));
            for path in &base_paths {
                future.push(file_stamp(path));
            }
            for path in &production_paths {
                future.push(file_stamp(path));
            }
            let mut stamps = futures_util::future::join_all(future).await.into_iter();
            let index = stamps.next().unwrap_or_default();
            let rebase_merge = stamps.next().unwrap_or_default();
            let rebase_apply = stamps.next().unwrap_or_default();
            let base_ref = base_paths
                .iter()
                .map(|_| stamps.next().unwrap_or_default())
                .collect();
            let production_ref = production_paths
                .iter()
                .map(|_| stamps.next().unwrap_or_default())
                .collect();
            let packed_refs = file_stamp(&common.join("packed-refs")).await;
            (
                index,
                rebase_merge,
                rebase_apply,
                base_ref,
                production_ref,
                packed_refs,
            )
        } else {
            (
                FileStamp::default(),
                FileStamp::default(),
                FileStamp::default(),
                Vec::new(),
                Vec::new(),
                FileStamp::default(),
            )
        };
    let status = row.status.as_ref().map(|status| StatusSignature {
        branch: status.branch.as_deref(),
        head: status.head_sha.as_deref(),
        upstream: status.upstream.as_deref(),
        ahead: status.ahead,
        behind: status.behind,
        tracked: status.tracked_changes,
        untracked: status.untracked_files,
    });
    RowSignature {
        key: wt_core::worktree_target_key(&worktree.target),
        path: &worktree.target.path,
        branch: &worktree.target.branch,
        head: row_head(row),
        status,
        base_branch: state
            .get("slugs")
            .and_then(|slugs| slugs.get(worktree.target.slug()))
            .and_then(|entry| entry.get("baseBranch"))
            .and_then(Value::as_str),
        base_sha: state
            .get("slugs")
            .and_then(|slugs| slugs.get(worktree.target.slug()))
            .and_then(|entry| entry.get("baseSha"))
            .and_then(Value::as_str),
        pr: pr.map(|pr| PrSignature {
            title: &pr.title,
            state: &pr.state,
            base: &pr.base_ref_name,
            merge_oid: pr.merge_commit_oid.as_deref(),
            head_oid: pr.head_ref_oid.as_deref(),
        }),
        index,
        rebase_merge,
        rebase_apply,
        base_ref,
        production_ref,
        // They live in the main clone, which is not the common directory of
        // a row that is a clone of its own.
        deployed_refs: deployed_refs.to_vec(),
        packed_refs,
    }
}

fn fact_identity(
    row: &WorktreeSnapshot,
    state: &Value,
    pr: Option<&PullRequest>,
    configured_base: &str,
) -> FactIdentity {
    let target = &row.worktree.target;
    let slug_state = state
        .get("slugs")
        .and_then(|slugs| slugs.get(target.slug()));
    FactIdentity {
        path: target.path.clone(),
        branch: target.branch.clone(),
        head: row_head(row).map(str::to_owned),
        base_branch: slug_state
            .and_then(|entry| entry.get("baseBranch"))
            .and_then(Value::as_str)
            .filter(|branch| !branch.is_empty())
            .unwrap_or(configured_base)
            .to_owned(),
        base_sha: slug_state
            .and_then(|entry| entry.get("baseSha"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        pr: pr.map(|pr| PrIdentity {
            number: pr.number,
            title: pr.title.clone(),
            head_oid: pr.head_ref_oid.clone(),
            state: pr.state.clone(),
            base: pr.base_ref_name.clone(),
            merge_oid: pr.merge_commit_oid.clone(),
        }),
    }
}

/// The commit a row's checkout is on. Git lists an all-zero HEAD for a
/// checkout `git worktree add` has registered but not yet pointed at its
/// branch, and for an unborn branch: there is no commit to read, and every
/// probe of one fails.
fn row_head(row: &WorktreeSnapshot) -> Option<&str> {
    row.status
        .as_ref()
        .and_then(|status| status.head_sha.as_deref())
        .or(row.worktree.head_sha.as_deref())
        .filter(|head| !head.bytes().all(|byte| byte == b'0'))
}

fn ref_paths(common_dir: &Path, reference: &str) -> Vec<PathBuf> {
    if reference.is_empty()
        || reference
            .split('/')
            .any(|part| part == ".." || part.is_empty())
    {
        return Vec::new();
    }
    let mut paths = Vec::new();
    if reference.starts_with("refs/") {
        paths.push(common_dir.join(reference));
    } else {
        paths.push(common_dir.join("refs/heads").join(reference));
        paths.push(common_dir.join("refs/remotes").join(reference));
        // The activity probes prefer the remote-tracking base, so its
        // movement must invalidate them too.
        paths.push(common_dir.join("refs/remotes/origin").join(reference));
    }
    paths
}

async fn file_stamp(path: &Path) -> FileStamp {
    match fs::metadata(path).await {
        Ok(metadata) => FileStamp {
            exists: true,
            len: metadata.len(),
            modified_ns: metadata.modified().ok().and_then(system_time_ns),
        },
        Err(_) => FileStamp::default(),
    }
}

fn system_time_ns(time: SystemTime) -> Option<u128> {
    time.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_nanos())
}

async fn enrich(
    context: &AppContext,
    row: &WorktreeSnapshot,
    state: &Value,
    pr: Option<&PullRequest>,
    conflicts: &ConflictCache,
    cancellation: &CancellationToken,
) -> (GitPresentation, bool, ActivityAnchors) {
    let mut failures = Vec::new();
    let mut anchors = ActivityAnchors::default();
    let status = row.status.as_ref();
    let target = &row.worktree.target;
    let mut result = GitPresentation {
        head_sha: row_head(row).map(str::to_owned),
        tracked_changes: status.map(|status| status.tracked_changes),
        untracked_files: status.map(|status| status.untracked_files),
        upstream: status.and_then(|status| status.upstream.clone()),
        ahead: status.and_then(|status| status.ahead),
        behind: status.and_then(|status| status.behind),
        pr_title: pr
            .map(|pr| pr.title.clone())
            .filter(|title| !title.trim().is_empty()),
        ..GitPresentation::default()
    };
    let path = PathBuf::from(&target.path);
    if let Some(git_dir) = &row.worktree.git_dir {
        result.rebasing = fs::try_exists(git_dir.join("rebase-merge"))
            .await
            .unwrap_or(false)
            || fs::try_exists(git_dir.join("rebase-apply"))
                .await
                .unwrap_or(false);
    }

    if status.is_some() && !cancellation.is_cancelled() {
        match run_git(
            context,
            &path,
            ["status", "--porcelain=v2", "-z", "--untracked-files=no"],
            cancellation,
        )
        .await
        {
            Some(output) if output.status.success() && !output.stdout_truncated => {
                result.conflict_files = parse_unmerged_paths(&output.stdout);
            }
            _ => failures.push("working-tree conflict status"),
        }
    }

    let stored = state
        .get("slugs")
        .and_then(|slugs| slugs.get(target.slug()));
    // This runs when the checkout's branch or HEAD changes, which is when
    // a worktree's other branches appear.
    if !cancellation.is_cancelled() {
        wt_ops::other_branches::observe(
            context,
            std::slice::from_ref(&row.worktree),
            state,
            None,
            wt_ops::other_branches::Ask::Nothing,
        )
        .await;
        wt_ops::other_branches::notify_off_branch(
            context,
            &row.worktree,
            stored.unwrap_or(&Value::Null),
        )
        .await;
    }
    let configured_base = stored
        .and_then(|entry| entry.get("baseBranch"))
        .and_then(Value::as_str)
        .filter(|base| !base.is_empty())
        .unwrap_or(&context.config.branch.base);
    let base_sha = stored
        .and_then(|entry| entry.get("baseSha"))
        .and_then(Value::as_str);
    let head = result.head_sha.clone();
    if let Some(head) = head.as_deref().filter(|head| !head.is_empty())
        && !cancellation.is_cancelled()
    {
        // A base that exists only as `origin/<base>` (or no longer exists)
        // must not fail every probe and retry forever: resolve it once.
        let base_ref = match resolve_branch_ref(context, &path, configured_base, cancellation).await
        {
            Ok(base_ref) => base_ref,
            Err(()) => {
                failures.push("base ref");
                None
            }
        };
        let anchor = base_sha
            .filter(|sha| !sha.is_empty())
            .or(base_ref.as_deref());
        if let Some(anchor) = anchor {
            let (first_commit_title, failed) =
                own_first_commit_title(context, &path, anchor, base_ref.as_deref(), cancellation)
                    .await;
            result.first_commit_title = first_commit_title;
            if failed {
                failures.push("first commit title");
            }
        }
        let own_commits = if let Some(anchor) = anchor {
            let (count, failed) =
                async_count(context, &path, &format!("{anchor}..{head}"), cancellation).await;
            if failed {
                failures.push("own commit count");
            }
            count.unwrap_or(0)
        } else {
            0
        };
        // Mid-rebase HEAD is the rebase target (often the base tip itself),
        // so it would read as landed; wait for the rebase to finish.
        let mid_operation = wt_vcs::operation_in_progress(row.worktree.git_dir.as_deref()).await;
        // A worktree adopted from an existing branch may have no recorded
        // anchor. Counting from the base then reads zero once the base holds
        // the branch, so the proofs below decide alone: each is one an empty
        // branch cannot give.
        let anchored = base_sha.is_some_and(|sha| !sha.is_empty());
        if (own_commits > 0 || !anchored) && !mid_operation {
            let pr_is_for_current_head =
                pr.is_some_and(|pr| pr.head_ref_oid.as_deref() == Some(head));
            let pr_landed_on_base = pr_is_for_current_head
                && pr.is_some_and(|pr| {
                    pr.state.eq_ignore_ascii_case("MERGED") && pr.base_ref_name == configured_base
                });
            let local_landed_on_base = match base_ref.as_deref() {
                Some(base_ref) => {
                    let (landed, failed) =
                        is_ancestor(context, &path, head, base_ref, cancellation).await;
                    if failed {
                        failures.push("base ancestry");
                    }
                    // A recorded anchor can lag behind a HEAD that only moved
                    // along the base (a fresh worktree on a newer base tip),
                    // counting base commits as its own. A HEAD on the base's
                    // own first-parent line is a base snapshot, not work that
                    // landed; a merged branch is a merge's second parent.
                    landed
                        && contained_landed(
                            context,
                            &path,
                            head,
                            base_ref,
                            &row.worktree.target.branch,
                            cancellation,
                        )
                        .await
                }
                None => false,
            };
            // The pull request merged from an earlier head and the branch
            // was rebased since: the base holds the patch of every commit it
            // still has beyond it.
            let merged_into_base = pr.is_some_and(|pr| {
                pr.state.eq_ignore_ascii_case("MERGED") && pr.base_ref_name == configured_base
            });
            // The same pull request, with HEAD compared against the head it
            // merged from: whatever HEAD has beyond that head and the base
            // is a copy of the merged work. This also names the merge commit
            // as where the work went, which the production and deploy
            // proofs below follow.
            let merged_head = pr
                .filter(|_| merged_into_base && !pr_landed_on_base && !local_landed_on_base)
                .and_then(|pr| pr.head_ref_oid.as_deref());
            let copy_of_merged_head = match (merged_head, base_ref.as_deref()) {
                (Some(merged_head), Some(base_ref)) => {
                    let held = wt_vcs::published_head_holds_everything(
                        merged_head,
                        head,
                        base_ref,
                        |args| async {
                            let output = run_git(context, &path, args, cancellation).await?;
                            (!output.stdout_truncated).then(|| wt_vcs::GitRead {
                                code: output.status.code(),
                                stdout: output.stdout_text(),
                            })
                        },
                    )
                    .await;
                    matches!(held, wt_vcs::BeyondBase::Nothing(_))
                }
                _ => false,
            };
            let patch_landed_on_base = match base_ref.as_deref() {
                Some(base_ref)
                    if merged_into_base
                        && !pr_landed_on_base
                        && !local_landed_on_base
                        && !copy_of_merged_head =>
                {
                    let held = wt_vcs::base_holds_everything(base_ref, head, None, |args| async {
                        let output = run_git(context, &path, args, cancellation).await?;
                        (!output.stdout_truncated).then(|| wt_vcs::GitRead {
                            code: output.status.code(),
                            stdout: output.stdout_text(),
                        })
                    })
                    .await;
                    matches!(held, wt_vcs::BeyondBase::Nothing(commits) if commits > 0)
                }
                _ => false,
            };
            // Landed by its patches, the work went where the merged pull
            // request's merge commit went, as for a copy of its head.
            let merge_oid = pr.and_then(|pr| {
                wt_core::merged_pr_oid(
                    pr.head_ref_oid.as_deref(),
                    head,
                    copy_of_merged_head || patch_landed_on_base,
                    &pr.state,
                    pr.merge_commit_oid.as_deref(),
                )
            });
            let ancestry_landed_on_base = local_landed_on_base;
            let local_landed_on_base =
                local_landed_on_base || patch_landed_on_base || copy_of_merged_head;
            if pr_landed_on_base || local_landed_on_base {
                result.landed_on = Some(LandingKind::Base);
                // GitHub's merge time where it gave one. Otherwise the base
                // commit that brought the branch in says when.
                let merged_at = pr
                    .filter(|_| merged_into_base)
                    .and_then(|pr| pr.merged_at.as_deref())
                    .and_then(wt_core::parse_iso_millis)
                    .and_then(|at| u64::try_from(at).ok());
                result.landed_at_ms = match (merged_at, base_ref.as_deref()) {
                    (Some(at), _) => Some(at),
                    (None, Some(base_ref)) if ancestry_landed_on_base => {
                        brought_in_ms(context, &path, head, base_ref, cancellation).await
                    }
                    _ => None,
                };
            }
            if let Some(production) = context.config.branch.production.as_deref() {
                if production == configured_base && (pr_landed_on_base || local_landed_on_base) {
                    result.landed_on = Some(LandingKind::Production);
                } else {
                    let production_ref =
                        match resolve_branch_ref(context, &path, production, cancellation).await {
                            Ok(production_ref) => production_ref,
                            Err(()) => {
                                failures.push("production ref");
                                None
                            }
                        };
                    let mut head_on_production = false;
                    let mut merge_on_production = false;
                    if let Some(production_ref) = production_ref.as_deref() {
                        let (landed, head_failed) =
                            is_ancestor(context, &path, head, production_ref, cancellation).await;
                        if head_failed {
                            failures.push("production ancestry");
                        }
                        head_on_production = landed;
                        if let Some(merge_oid) = merge_oid {
                            let (landed, failed) = is_ancestor(
                                context,
                                &path,
                                merge_oid,
                                production_ref,
                                cancellation,
                            )
                            .await;
                            if failed {
                                failures.push("PR merge ancestry");
                            }
                            merge_on_production = landed;
                        }
                    }
                    if head_on_production || merge_on_production {
                        result.landed_on = Some(LandingKind::Production);
                    }
                }
            }
            if result.landed_on.is_some() && !context.config.environments.is_empty() {
                let commits = std::iter::once(head).chain(merge_oid).collect::<Vec<_>>();
                let separate_production = context.config.branch.separate_production();
                for (stage, _) in context.config.environments.probed() {
                    // A deploy cannot be ahead of the Git landing it ships.
                    let landed = match stage {
                        wt_core::VerifyStage::Staging => true,
                        wt_core::VerifyStage::Production => {
                            result.landed_on == Some(LandingKind::Production)
                                || !separate_production
                        }
                    };
                    let deployed = landed
                        && wt_ops::deploys::landing_deployed(
                            context,
                            stage,
                            &commits,
                            cancellation,
                        )
                        .await
                            == Some(true);
                    result.deploys.set(stage, Some(deployed));
                }
            }
        }
        // A row with nothing looked up is still not shown deployed on a
        // probed stage.
        result.deploys = result
            .deploys
            .for_probes(|stage| context.config.environments.get(stage).is_some());
        // Presentation-only activity facts. These are best effort: a
        // missing base ref or an old Git leaves them unknown rather than
        // failing the row, since nothing decides safety from them.
        if !cancellation.is_cancelled() {
            anchors = read_activity(
                context,
                &path,
                configured_base,
                &context.config.branch.base,
                head,
                &mut result,
                conflicts,
                cancellation,
            )
            .await;
        }
    }
    result.created_ms = created_ms(&path).await;
    let needs_retry = !failures.is_empty();
    if needs_retry {
        failures.sort_unstable();
        failures.dedup();
        result.error = Some(format!("Could not read {}; retrying", failures.join(", ")));
    }
    (result, needs_retry, anchors)
}

/// The refresh bucket for a dirty row's diff stat, `None` for a clean one.
fn activity_epoch(row: &WorktreeSnapshot, now: SystemTime) -> Option<u64> {
    let status = row.status.as_ref()?;
    (status.tracked_changes + status.untracked_files > 0).then(|| {
        now.duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() / ACTIVITY_REFRESH.as_secs())
    })
}

/// Diff stat since the fork point (working tree included), newest commit
/// time, ahead/behind against the base, and a `merge-tree` conflict
/// pre-flight against the base. Returns the anchors a later cheap diff
/// refresh and the conflict cache reuse.
#[allow(clippy::too_many_arguments)]
async fn read_activity(
    context: &AppContext,
    path: &Path,
    base: &str,
    trunk: &str,
    head: &str,
    result: &mut GitPresentation,
    conflicts: &ConflictCache,
    cancel: &CancellationToken,
) -> ActivityAnchors {
    let mut anchors = ActivityAnchors::default();
    if let Some(output) =
        run_git(context, path, ["log", "-1", "--format=%ct", "HEAD"], cancel).await
        && output.status.success()
    {
        result.last_commit_ms = output
            .stdout_text()
            .trim()
            .parse::<u64>()
            .ok()
            .map(|seconds| seconds.saturating_mul(1000));
    }
    let Some((base, base_sha)) = resolve_probe_base(context, path, base, trunk, cancel).await
    else {
        return anchors;
    };
    if let Some(output) = run_git(
        context,
        path,
        [
            "rev-list",
            "--left-right",
            "--count",
            &format!("{base}...HEAD"),
        ],
        cancel,
    )
    .await
        && output.status.success()
        && let Some((behind, ahead)) = parse_left_right(&output.stdout_text())
    {
        result.base_behind = Some(behind);
        result.base_ahead = Some(ahead);
    }
    if let Some(output) = run_git(context, path, ["merge-base", &base, "HEAD"], cancel).await
        && output.status.success()
    {
        let merge_base = output.stdout_text().trim().to_owned();
        if !merge_base.is_empty() {
            result.diff = diff_stat(context, path, &merge_base, cancel).await;
            anchors.merge_base = Some(merge_base);
        }
    }
    // Mid-rebase HEAD is transient and the rebase itself is the fact.
    if !result.rebasing {
        let pair = (head.to_owned(), base_sha);
        let cached = conflicts
            .lock()
            .ok()
            .and_then(|cache| cache.get(&pair).cloned());
        result.base_conflicts = match cached {
            Some(known) => known,
            // A base already in HEAD's history rebases trivially.
            None if result.base_behind == Some(0) => Some(Vec::new()),
            None => {
                match merge_conflicts(context, path, &pair.1, &pair.0, GIT_TIMEOUT, cancel).await {
                    ConflictProbe::Settled(value) => {
                        if let Ok(mut cache) = conflicts.lock() {
                            cache.insert(pair.clone(), value.clone());
                        }
                        value
                    }
                    ConflictProbe::Failed { .. } => None,
                }
            }
        };
        anchors.conflict_pair = Some(pair);
    }
    anchors
}

/// Working tree against the fork point plus untracked additions. These are
/// the only activity inputs that move without a ref or index change.
async fn diff_stat(
    context: &AppContext,
    path: &Path,
    merge_base: &str,
    cancel: &CancellationToken,
) -> Option<wt_board::DiffStat> {
    let diff = run_git(context, path, ["diff", "--shortstat", merge_base], cancel)
        .await
        .filter(|output| output.status.success() && !output.stdout_truncated)?;
    let mut stat = parse_shortstat(&diff.stdout_text());
    let (files, lines) = untracked_lines(context, path, cancel).await?;
    stat.files = stat.files.saturating_add(files);
    stat.added = stat.added.saturating_add(lines);
    Some(stat)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConflictProbe {
    /// A result that holds for this exact commit pair, including a
    /// known-unknown one from a Git that cannot run the probe.
    Settled(Option<Vec<String>>),
    /// No answer this time; the pair may be probed again.
    Failed { timed_out: bool },
}

impl From<ProcessError> for ConflictProbe {
    fn from(error: ProcessError) -> Self {
        Self::Failed {
            timed_out: matches!(error, ProcessError::Timeout { .. }),
        }
    }
}

/// `merge-tree --write-tree` (Git 2.38+) between two commits. Exit 129 means
/// that Git does not have it.
///
/// Not `--quiet`: Git 2.55 then exits 0 for a merge that conflicts in one
/// directory when both sides changed a file in another that merges cleanly. The trees and
/// files this writes instead go to a directory that is thrown away, or every
/// commit and base move would leave some in the repository.
pub(crate) async fn merge_conflicts(
    context: &AppContext,
    path: &Path,
    ours: &str,
    theirs: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> ConflictProbe {
    const FAILED: ConflictProbe = ConflictProbe::Failed { timed_out: false };
    let (_, Some(common)) = wt_vcs::git_metadata_paths(path).await else {
        return FAILED;
    };
    let Ok(Ok(scratch)) = tokio::task::spawn_blocking(tempfile::tempdir).await else {
        return FAILED;
    };
    let args = [
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "-z",
        ours,
        theirs,
    ];
    let mut spec = git_spec(path, args, timeout);
    spec.env.extend([
        ("GIT_OBJECT_DIRECTORY".into(), Some(scratch.path().into())),
        (
            "GIT_ALTERNATE_OBJECT_DIRECTORIES".into(),
            Some(common.join("objects").into()),
        ),
        ("GIT_NO_LAZY_FETCH".into(), Some("1".into())),
    ]);
    let mut output = context.processes.run(spec, cancel).await;
    if matches!(&output, Ok(output) if !matches!(output.status.code(), Some(0 | 1 | 129))) {
        // A partial clone fetches the files it lacks, and has to keep them.
        output = try_git(context, path, args, timeout, cancel).await;
    }
    let _ = tokio::task::spawn_blocking(move || drop(scratch)).await;
    let output = match output {
        Ok(output) if output.stdout_truncated => return FAILED,
        Ok(output) => output,
        Err(error) => return error.into(),
    };
    if output.status.code() == Some(129) {
        return ConflictProbe::Settled(None);
    }
    parse_merge_tree(output.status.code(), &output.stdout)
        .map_or(FAILED, |files| ConflictProbe::Settled(Some(files)))
}

/// The ref a branch name resolves to in this checkout: the local branch,
/// else its remote-tracking copy. `Ok(None)` when neither exists, a settled
/// unknown rather than a read failure worth retrying; `Err` when Git failed.
async fn resolve_branch_ref(
    context: &AppContext,
    path: &Path,
    name: &str,
    cancel: &CancellationToken,
) -> Result<Option<String>, ()> {
    for candidate in [name.to_owned(), format!("origin/{name}")] {
        let output = run_git(
            context,
            path,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{candidate}^{{commit}}"),
            ],
            cancel,
        )
        .await
        .ok_or(())?;
        match output.status.code() {
            Some(0) => return Ok(Some(candidate)),
            Some(1) => {}
            _ => return Err(()),
        }
    }
    Ok(None)
}

/// The ref the activity probes compare against. Trunk resolves to its
/// remote-tracking ref first, because a checkout's local trunk may never
/// move; a stacked parent prefers its local branch (which carries unpushed
/// commits), then its remote-tracking ref, then trunk.
async fn resolve_probe_base(
    context: &AppContext,
    path: &Path,
    base: &str,
    trunk: &str,
    cancel: &CancellationToken,
) -> Option<(String, String)> {
    let remote_trunk = format!("origin/{trunk}");
    let candidates = if base == trunk || base == remote_trunk {
        vec![remote_trunk, trunk.to_owned()]
    } else {
        vec![
            base.to_owned(),
            format!("origin/{base}"),
            remote_trunk,
            trunk.to_owned(),
        ]
    };
    for candidate in candidates {
        let output = run_git(
            context,
            path,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{candidate}^{{commit}}"),
            ],
            cancel,
        )
        .await?;
        let sha = output.stdout_text().trim().to_owned();
        if output.status.success() && !sha.is_empty() {
            return Some((candidate, sha));
        }
    }
    None
}

/// Untracked, non-ignored files and their line counts: what they will add
/// once committed. `None` when the listing fails.
async fn untracked_lines(
    context: &AppContext,
    path: &Path,
    cancel: &CancellationToken,
) -> Option<(u32, u32)> {
    let output = run_git(
        context,
        path,
        ["ls-files", "--others", "--exclude-standard", "-z"],
        cancel,
    )
    .await
    .filter(|output| output.status.success() && !output.stdout_truncated)?;
    let names = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect::<Vec<_>>();
    let mut lines = 0u64;
    let mut budget = MAX_UNTRACKED_TOTAL_BYTES;
    let mut buffer = vec![0u8; 64 * 1024];
    for name in names.iter().take(MAX_UNTRACKED_FILES) {
        if cancel.is_cancelled() || budget == 0 {
            break;
        }
        let file = path.join(name);
        let Ok(metadata) = fs::symlink_metadata(&file).await else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > MAX_UNTRACKED_FILE_BYTES {
            continue;
        }
        let Ok(file) = fs::File::open(&file).await else {
            continue;
        };
        // The file may have grown since `symlink_metadata`; never read past
        // either bound.
        let mut reader = file.take(budget.min(MAX_UNTRACKED_FILE_BYTES));
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    budget = budget.saturating_sub(read as u64);
                    lines += buffer[..read].iter().filter(|byte| **byte == b'\n').count() as u64;
                }
            }
        }
    }
    let lines = u32::try_from(lines).unwrap_or(u32::MAX);
    Some((u32::try_from(names.len()).unwrap_or(u32::MAX), lines))
}

/// Checkout directory creation time: birth time where the filesystem
/// records one, otherwise the inode change time.
async fn created_ms(path: &Path) -> Option<u64> {
    let metadata = fs::metadata(path).await.ok()?;
    let created = metadata.created().ok().and_then(system_time_ns);
    #[cfg(unix)]
    let created = created.or_else(|| {
        use std::os::unix::fs::MetadataExt;
        u128::try_from(metadata.ctime())
            .ok()
            .map(|seconds| seconds * 1_000_000_000)
    });
    created.and_then(|ns| u64::try_from(ns / 1_000_000).ok())
}

/// `git rev-list --left-right --count base...HEAD` prints `behind\tahead`.
fn parse_left_right(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split_whitespace();
    let behind = parts.next()?.parse().ok()?;
    let ahead = parts.next()?.parse().ok()?;
    Some((behind, ahead))
}

/// `git diff --shortstat`: ` 3 files changed, 10 insertions(+), 2 deletions(-)`.
/// Empty output is an empty diff.
fn parse_shortstat(text: &str) -> wt_board::DiffStat {
    let mut stat = wt_board::DiffStat::default();
    for part in text.trim().split(',') {
        let mut words = part.split_whitespace();
        let Some(count) = words.next().and_then(|count| count.parse::<u32>().ok()) else {
            continue;
        };
        match words.next() {
            Some(word) if word.starts_with("file") => stat.files = count,
            Some(word) if word.starts_with("insertion") => stat.added = count,
            Some(word) if word.starts_with("deletion") => stat.removed = count,
            _ => {}
        }
    }
    stat
}

/// `git merge-tree --write-tree --name-only -z`: exit 0 is clean; exit 1
/// with a tree OID on stdout is a conflict listing the paths after it.
/// Exit 1 with empty stdout (an unresolvable ref) or any other exit is
/// unknown.
fn parse_merge_tree(code: Option<i32>, stdout: &[u8]) -> Option<Vec<String>> {
    match code {
        Some(0) => Some(Vec::new()),
        Some(1)
            if stdout
                .iter()
                .any(|byte| !byte.is_ascii_whitespace() && *byte != 0) =>
        {
            let mut files = stdout
                .split(|byte| *byte == 0)
                .skip(1)
                .filter(|name| !name.is_empty())
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .collect::<Vec<_>>();
            files.sort();
            files.dedup();
            Some(files)
        }
        _ => None,
    }
}

/// The subject of the row's first own commit: beyond its recorded anchor
/// and beyond the base as it is now. A branch rebased onto a moved base
/// still has the anchor it forked at, and the base's new commits are beyond
/// that anchor too; the oldest of them is not the row's. Where the base
/// holds everything (the work landed), the anchor alone answers, as it did
/// before, so a landed row keeps a title.
async fn own_first_commit_title(
    context: &AppContext,
    path: &Path,
    anchor: &str,
    base_ref: Option<&str>,
    cancel: &CancellationToken,
) -> (Option<String>, bool) {
    if let Some(base_ref) = base_ref.filter(|base_ref| *base_ref != anchor) {
        let (title, failed) = first_commit_title(context, path, &[anchor, base_ref], cancel).await;
        if title.is_some() || failed {
            return (title, failed);
        }
    }
    first_commit_title(context, path, &[anchor], cancel).await
}

async fn first_commit_title(
    context: &AppContext,
    path: &Path,
    excluded: &[&str],
    cancel: &CancellationToken,
) -> (Option<String>, bool) {
    let mut args = vec![
        "log".to_owned(),
        "--format=%s".to_owned(),
        "--reverse".to_owned(),
        "--end-of-options".to_owned(),
        "HEAD".to_owned(),
    ];
    args.extend(excluded.iter().map(|revision| format!("^{revision}")));
    let Some(output) = run_git(context, path, args, cancel).await else {
        return (None, true);
    };
    if !output.status.success() || output.stdout_truncated {
        return (None, true);
    }
    (
        output
            .stdout_text()
            .lines()
            .next()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned),
        false,
    )
}

async fn async_count(
    context: &AppContext,
    path: &Path,
    range: &str,
    cancel: &CancellationToken,
) -> (Option<u64>, bool) {
    let Some(output) = run_git(context, path, ["rev-list", "--count", range], cancel).await else {
        return (None, true);
    };
    if !output.status.success() || output.stdout_truncated {
        return (None, true);
    }
    let count = output.stdout_text().trim().parse().ok();
    (count, count.is_none())
}

/// Whether a `head` already contained in `base_ref` is landed work rather
/// than a base snapshot (see `wt_vcs::mainline`). A failed read keeps the
/// containment answer, as before this check existed.
async fn contained_landed(
    context: &AppContext,
    path: &Path,
    head: &str,
    base_ref: &str,
    branch: &str,
    cancel: &CancellationToken,
) -> bool {
    let read = |args: Vec<String>| async move {
        run_git(context, path, args, cancel)
            .await
            .filter(|output| output.status.success() && !output.stdout_truncated)
            .map(|output| output.stdout_text().to_string())
    };
    let Some(mainline) = read(wt_vcs::mainline_args(base_ref, head)).await else {
        return true;
    };
    let reflog = read(wt_vcs::branch_reflog_args(branch))
        .await
        .unwrap_or_default();
    wt_vcs::contained_head_landed(&mainline, &reflog, head)
}

/// Committer time, in epoch milliseconds, of the base commit that brought
/// `head` in: the oldest commit on the base's first-parent line that holds
/// it, which is the merge, or `head` itself when the base fast-forwarded to
/// it. `None` when the walk is longer than [`wt_vcs::MAINLINE_WALK`] or
/// cannot be read.
async fn brought_in_ms(
    context: &AppContext,
    path: &Path,
    head: &str,
    base_ref: &str,
    cancel: &CancellationToken,
) -> Option<u64> {
    let read = |args: Vec<String>| async move {
        run_git(context, path, args, cancel)
            .await
            .filter(|output| output.status.success() && !output.stdout_truncated)
            .map(|output| output.stdout_text().to_string())
    };
    let walk = read(wt_vcs::brought_in_args(base_ref, head)).await?;
    let at = match wt_vcs::brought_in(&walk, head)? {
        wt_vcs::BroughtIn::At(seconds) => seconds,
        wt_vcs::BroughtIn::Head => read(vec![
            "show".into(),
            "-s".into(),
            "--format=%ct".into(),
            head.into(),
        ])
        .await?
        .trim()
        .parse()
        .ok()?,
    };
    Some(at * 1000)
}

async fn is_ancestor(
    context: &AppContext,
    path: &Path,
    ancestor: &str,
    descendant: &str,
    cancel: &CancellationToken,
) -> (bool, bool) {
    let Some(output) = run_git(
        context,
        path,
        ["merge-base", "--is-ancestor", ancestor, descendant],
        cancel,
    )
    .await
    else {
        return (false, true);
    };
    if output.status.success() {
        (true, false)
    } else if output.status.code() == Some(1) {
        (false, false)
    } else {
        (false, true)
    }
}

async fn run_git<I, S>(
    context: &AppContext,
    path: &Path,
    args: I,
    cancel: &CancellationToken,
) -> Option<ProcessOutput>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    try_git(context, path, args, GIT_TIMEOUT, cancel).await.ok()
}

/// [`run_git`] for a caller that treats a timeout apart from other failures,
/// or allows less time.
pub(crate) async fn try_git<I, S>(
    context: &AppContext,
    path: &Path,
    args: I,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ProcessOutput, ProcessError>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let spec = git_spec(path, args, timeout);
    context.processes.run(spec, cancel).await
}

fn git_spec<I, S>(path: &Path, args: I, timeout: Duration) -> CommandSpec
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let mut spec = CommandSpec::new("git").args(args);
    spec.cwd = Some(path.to_path_buf());
    spec.env = vec![
        ("GIT_OPTIONAL_LOCKS".into(), Some("0".into())),
        ("GIT_TERMINAL_PROMPT".into(), Some("0".into())),
        ("LC_ALL".into(), Some("C".into())),
    ];
    spec.timeout = timeout;
    spec.output_limit = GIT_OUTPUT_LIMIT;
    spec
}

fn parse_unmerged_paths(bytes: &[u8]) -> Vec<String> {
    let mut paths = Vec::new();
    for record in bytes
        .split(|byte| *byte == 0)
        .filter(|record| record.first() == Some(&b'u'))
    {
        let mut spaces = 0;
        let mut path_start = None;
        for (index, byte) in record.iter().enumerate() {
            if *byte == b' ' {
                spaces += 1;
                if spaces == 10 {
                    path_start = Some(index + 1);
                    break;
                }
            }
        }
        if let Some(start) = path_start
            && start < record.len()
        {
            paths.push(String::from_utf8_lossy(&record[start..]).into_owned());
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Every local row's facts read once, as the lane reads them.
#[cfg(test)]
pub(crate) async fn read_facts(context: &AppContext, state: &Value) -> PresentationMap {
    let rows = context
        .repository
        .inventory_status(&context.cancellation)
        .await
        .unwrap();
    let mut facts = PresentationMap::new();
    for row in rows.iter().filter(|row| !row.worktree.is_main) {
        let cache = ConflictCache::default();
        let (presentation, _, anchors) =
            enrich(context, row, state, None, &cache, &context.cancellation).await;
        facts.insert(
            wt_core::worktree_target_key(&row.worktree.target),
            GitFact {
                identity: fact_identity(row, state, None, &context.config.branch.base),
                presentation,
                merge_base: anchors.merge_base,
            },
        );
    }
    facts
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use wt_board::BoardRow;
    use wt_runtime::{DerivedPublisher, SourceSnapshot};

    /// Forked at the old trunk with one commit of its own, then rebased onto
    /// a trunk that moved: the title is its own commit, not the oldest of
    /// the trunk's new ones. Landed (the trunk holds it all), the anchor
    /// answers alone, as it did before.
    #[tokio::test]
    async fn a_rebased_row_takes_its_title_from_its_own_first_commit() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let main = ctx.config.paths.main_clone.clone();
        let one = ctx.config.paths.worktree_root.join("one");
        use wt_app_core::test_support::git_at as git;
        let fork = git(&main, &["rev-parse", "main"]);
        std::fs::write(one.join("own.txt"), "own\n").unwrap();
        git(&one, &["add", "own.txt"]);
        git(&one, &["commit", "-qm", "Own work"]);
        for n in 0..2 {
            std::fs::write(main.join("tracked.txt"), format!("trunk {n}\n")).unwrap();
            git(&main, &["commit", "-qam", "Trunk moved"]);
        }
        git(&one, &["rebase", "-q", "main"]);
        let cancel = CancellationToken::new();
        let title = |base_ref: Option<&'static str>| {
            let (fork, one, cancel) = (fork.clone(), one.clone(), cancel.clone());
            async move { own_first_commit_title(ctx, &one, &fork, base_ref, &cancel).await }
        };
        assert_eq!(title(Some("main")).await, (Some("Own work".into()), false));
        // The anchor alone counts the trunk's commits as the row's.
        assert_eq!(title(None).await, (Some("Trunk moved".into()), false));
        git(&main, &["merge", "-q", "--ff-only", "feature/one"]);
        assert_eq!(
            title(Some("main")).await,
            (Some("Trunk moved".into()), false)
        );
        fixture.close().await.unwrap();
    }

    #[test]
    fn unused_restored_facts_do_not_mark_the_board_restored() {
        let identity = FactIdentity {
            path: "/one".into(),
            branch: "one".into(),
            head: Some("head".into()),
            base_branch: "main".into(),
            base_sha: None,
            pr: None,
        };
        let facts = SourceSnapshot::test_restored(
            PresentationMap::from([(
                "one".into(),
                GitFact {
                    identity: identity.clone(),
                    presentation: GitPresentation::default(),
                    merge_base: None,
                },
            )]),
            Domain::Presentation,
            1,
        );
        let mut board = Board {
            rows: vec![BoardRow {
                key: "one".into(),
                git: GitPresentation {
                    head_sha: Some("head".into()),
                    ..Default::default()
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        let live = |board| SourceSnapshot::test_live(Some(board), SourceState::Ready, Domain::Git);
        // Missing/mismatched identity means the cache supplied no visible fact.
        let unused = compose(live(board.clone()), &facts, &HashMap::new());
        assert!(!unused.is_restored());
        assert!(!unused.domains().contains_key(&Domain::Presentation));
        let identities = HashMap::from([("one".into(), identity)]);
        assert!(compose(live(board.clone()), &facts, &identities).is_restored());
        board.rows[0].key = wt_core::remote_worktree_ledger_key("remote", "one");
        assert!(!compose(live(board.clone()), &facts, &identities).is_restored());
        let remote_failure = compose(
            live(board.clone()),
            &facts
                .clone()
                .with_state(SourceState::Failed("local probe failed".into())),
            &identities,
        );
        assert_eq!(*remote_failure.state(), SourceState::Ready);
        assert!(!remote_failure.is_restored());
        board.rows.clear();
        assert!(!compose(live(board.clone()), &facts, &identities).is_restored());
        let failed = facts.with_state(SourceState::Failed("probe failed".into()));
        let irrelevant = compose(live(board), &failed, &identities);
        assert_eq!(*irrelevant.state(), SourceState::Ready);
        assert!(!irrelevant.is_restored());
        let local = Board {
            rows: vec![BoardRow {
                key: "one".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let result = compose(live(local), &failed, &HashMap::new());
        assert!(
            matches!(result.state(), SourceState::Failed(error) if error.contains("probe failed"))
        );
        assert!(result.domains().contains_key(&Domain::Presentation));
    }

    fn linked(slug: &str) -> WorktreeSnapshot {
        WorktreeSnapshot {
            worktree: wt_vcs::WorktreeRecord {
                target: wt_core::local_worktree_target(slug, slug, format!("/repo/{slug}")),
                is_main: false,
                head_sha: Some("head".into()),
                detached: false,
                locked: false,
                prunable: false,
                git_dir: None,
                common_dir: None,
            },
            status: None,
            error: None,
        }
    }

    /// GitHub that never produced data (unauthenticated, offline, no
    /// GitHub origin) must not hide facts that were computed without a PR.
    #[test]
    fn facts_apply_while_github_has_no_data() {
        let git =
            SourceSnapshot::test_live(Some(vec![linked("alpha")]), SourceState::Ready, Domain::Git);
        let metadata = SourceSnapshot::test_live(
            Some(serde_json::json!({})),
            SourceState::Ready,
            Domain::Metadata,
        );
        let github = SourceSnapshot::<GithubData>::test_live(
            None,
            SourceState::Failed("gh auth".into()),
            Domain::Github,
        );
        let identities = current_identities(&git, &metadata, &github, "main");
        let identity = identities
            .get("alpha")
            .expect("identity without GitHub data");
        assert_eq!(identity.pr, None);
        assert_eq!(
            *identity,
            fact_identity(
                &git.data().unwrap()[0],
                &serde_json::json!({}),
                None,
                "main"
            )
        );
    }

    #[test]
    fn only_a_live_git_scan_keys_fact_probes() {
        let rows = vec![linked("alpha")];
        assert!(scanned_live(&SourceSnapshot::test_live(
            Some(rows.clone()),
            SourceState::Ready,
            Domain::Git
        )));
        assert!(!scanned_live(&SourceSnapshot::test_restored(
            rows,
            Domain::Git,
            1
        )));
    }

    #[test]
    fn porcelain_unmerged_paths_preserve_spaces_and_deduplicate() {
        let parsed = parse_unmerged_paths(
            b"u UU N... 100644 100644 100644 100644 a b c file with spaces.rs\0u UU N... 100644 100644 100644 100644 a b c second.rs\0? ignored.txt\0",
        );
        assert_eq!(parsed, ["file with spaces.rs", "second.rs"]);
    }

    #[test]
    fn a_reused_branch_pr_merge_oid_cannot_mark_the_new_head_landed() {
        assert_eq!(
            wt_core::exact_merged_pr_oid(Some("old-head"), "new-head", "MERGED", Some("merge")),
            None
        );
        assert_eq!(
            wt_core::exact_merged_pr_oid(Some("new-head"), "new-head", "OPEN", Some("merge")),
            None
        );
        assert_eq!(
            wt_core::exact_merged_pr_oid(Some("new-head"), "new-head", "MERGED", Some("merge")),
            Some("merge")
        );
    }

    #[test]
    fn matching_facts_preserve_inventory_and_changed_inputs_invalidate_enrichment() {
        let key = "alpha".to_owned();
        let identity = FactIdentity {
            path: "/repo/alpha".into(),
            branch: "alpha".into(),
            head: Some("head".into()),
            base_branch: "main".into(),
            base_sha: Some("base-1".into()),
            pr: Some(PrIdentity {
                number: 7,
                title: "PR".into(),
                head_oid: Some("head".into()),
                state: "OPEN".into(),
                base: "main".into(),
                merge_oid: None,
            }),
        };
        let facts = PresentationMap::from([(
            key.clone(),
            GitFact {
                identity: identity.clone(),
                presentation: GitPresentation {
                    head_sha: Some("head".into()),
                    tracked_changes: Some(1),
                    untracked_files: Some(0),
                    upstream: Some("stale/upstream".into()),
                    ahead: Some(1),
                    behind: Some(2),
                    landed_on: Some(LandingKind::Base),
                    pr_title: Some("enriched title".into()),
                    ..GitPresentation::default()
                },
                merge_base: None,
            },
        )]);
        let mut board = Board {
            rows: vec![BoardRow {
                key: key.clone(),
                git: GitPresentation {
                    head_sha: Some("head".into()),
                    tracked_changes: Some(9),
                    untracked_files: Some(3),
                    upstream: Some("origin/alpha".into()),
                    ahead: Some(5),
                    behind: Some(6),
                    ..GitPresentation::default()
                },
                ..BoardRow::default()
            }],
            ..Board::default()
        };
        apply_facts(
            &mut board,
            &facts,
            &HashMap::from([(key.clone(), identity.clone())]),
        );
        let git = &board.rows[0].git;
        assert_eq!(git.tracked_changes, Some(9));
        assert_eq!(git.untracked_files, Some(3));
        assert_eq!(git.upstream.as_deref(), Some("origin/alpha"));
        assert_eq!(git.ahead, Some(5));
        assert_eq!(git.behind, Some(6));
        assert_eq!(git.landed_on, Some(LandingKind::Base));
        assert_eq!(git.pr_title.as_deref(), Some("enriched title"));

        let mut changed_base = identity.clone();
        changed_base.base_sha = Some("base-2".into());
        let mut board = Board {
            rows: vec![BoardRow {
                key: key.clone(),
                git: GitPresentation {
                    head_sha: Some("head".into()),
                    ..GitPresentation::default()
                },
                ..BoardRow::default()
            }],
            ..Board::default()
        };
        apply_facts(
            &mut board,
            &facts,
            &HashMap::from([(key.clone(), changed_base)]),
        );
        assert_eq!(board.rows[0].git.landed_on, None);

        let mut changed_pr = identity.clone();
        changed_pr.pr.as_mut().unwrap().state = "MERGED".into();
        apply_facts(
            &mut board,
            &facts,
            &HashMap::from([(key.clone(), changed_pr)]),
        );
        assert_eq!(board.rows[0].git.landed_on, None);
    }

    #[tokio::test]
    async fn row_signature_changes_for_index_ref_and_rebase_state() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let row = rows.iter().find(|row| !row.worktree.is_main).unwrap();
        let state = serde_json::json!({"slugs": {}});
        let before = row_signature(
            row,
            &state,
            None,
            &fixture.ctx,
            &deployed_ref_stamps(&fixture.ctx).await,
        )
        .await;
        let output = std::process::Command::new("git")
            .args(["add", "tracked.txt"])
            .current_dir(&row.worktree.target.path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let after = row_signature(
            row,
            &state,
            None,
            &fixture.ctx,
            &deployed_ref_stamps(&fixture.ctx).await,
        )
        .await;
        assert_ne!(
            serde_json::to_string(&before).unwrap(),
            serde_json::to_string(&after).unwrap()
        );
        fixture.close().await.unwrap();
    }

    fn cached(title: &str) -> CachedRow {
        CachedRow {
            signature: String::new(),
            identity: FactIdentity {
                path: "/checkout".into(),
                branch: "branch".into(),
                head: None,
                base_branch: "main".into(),
                base_sha: None,
                pr: None,
            },
            presentation: GitPresentation {
                first_commit_title: Some(title.into()),
                ..GitPresentation::default()
            },
            retry_after: None,
            failures: 0,
            activity_epoch: None,
            anchors: ActivityAnchors::default(),
        }
    }

    fn titles(facts: &PresentationMap) -> Vec<(&str, &str)> {
        facts
            .iter()
            .map(|(key, fact)| {
                (
                    key.as_str(),
                    fact.presentation.first_commit_title.as_deref().unwrap(),
                )
            })
            .collect()
    }

    /// One row hitting its timeout used to hold every other row's facts
    /// until it gave up. Rows now reach the board as they are read.
    #[tokio::test(start_paused = true)]
    async fn rows_read_early_are_published_while_a_slow_row_is_still_being_read() {
        let keys = ["fast", "gone", "slow", "steady"].map(str::to_owned);
        let last: PresentationMap =
            presentation_map(&HashMap::from(keys.clone().map(|key| (key, cached("old")))));
        let current =
            std::collections::HashSet::from(["fast", "slow", "steady"].map(str::to_owned));
        let mut cache = HashMap::from([("steady".to_owned(), cached("old"))]);
        let mut partial = PartialFacts::new(Some(&last), true, &current, 3);

        // Landing at once, a row waits for the interval: rows that finish
        // together are published together.
        cache.insert("fast".into(), cached("new"));
        assert!(partial.land("fast".into(), &cache).is_none());
        tokio::time::advance(PARTIAL_PUBLISH_INTERVAL).await;
        // An unchanged row is still a reason to publish what is waiting.
        let shown = partial.land("steady".into(), &cache).unwrap();
        assert_eq!(
            titles(&shown),
            [("fast", "new"), ("slow", "old"), ("steady", "old")],
            "the slow row keeps its last facts and the removed row is gone"
        );
        // The last row is the end of the pass, which publishes its result.
        tokio::time::advance(PARTIAL_PUBLISH_INTERVAL).await;
        cache.insert("slow".into(), cached("new"));
        assert!(partial.land("slow".into(), &cache).is_none());

        // Nothing changed: nothing to publish, however long it takes.
        let mut unchanged = PartialFacts::new(Some(&last), true, &current, 2);
        tokio::time::advance(PARTIAL_PUBLISH_INTERVAL).await;
        assert!(unchanged.land("steady".into(), &cache).is_none());

        // A first pass with nothing on screen fills in row by row.
        let mut first = PartialFacts::new(None, false, &current, 3);
        tokio::time::advance(PARTIAL_PUBLISH_INTERVAL).await;
        assert_eq!(
            titles(&first.land("fast".into(), &cache).unwrap()),
            [("fast", "new")]
        );
        // Over restored facts it does not: they would be republished as live
        // or dropped for the rows not read yet.
        let mut restored = PartialFacts::new(None, true, &current, 3);
        tokio::time::advance(PARTIAL_PUBLISH_INTERVAL).await;
        assert!(restored.land("fast".into(), &cache).is_none());
    }

    #[tokio::test]
    async fn reprobe_retains_display_facts_and_original_stamp_until_replacement() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let row = rows.iter().find(|row| !row.worktree.is_main).unwrap();
        let key = wt_core::worktree_target_key(&row.worktree.target);
        let scope = TaskScope::new();
        let (git, git_pub) = derived_channel(&scope, "test-git");
        let (metadata, metadata_pub) = derived_channel(&scope, "test-metadata");
        let (github, github_pub) = derived_channel(&scope, "test-github");
        git_pub.publish(SourceSnapshot::test_live(
            Some(rows.clone()),
            SourceState::Ready,
            Domain::Git,
        ));
        metadata_pub.publish(SourceSnapshot::test_live(
            Some(serde_json::json!({"slugs": {}})),
            SourceState::Ready,
            Domain::Metadata,
        ));
        github_pub.publish(SourceSnapshot::test_live(
            Some(GithubData::default()),
            SourceState::Ready,
            Domain::Github,
        ));
        let deploys = crate::deploy_source::start(&scope, &fixture.ctx).view();
        let facts = start(
            &scope,
            &fixture.ctx,
            git,
            metadata,
            github,
            deploys,
            SelectedDiff::idle(),
        );
        let mut updates = facts.subscribe();
        // Rows are published as each is read: the pass is over when every
        // row is there and the source says ready.
        let live = rows.iter().filter(|row| !row.worktree.is_main).count();
        tokio::time::timeout(
            Duration::from_secs(10),
            updates.wait_for(|snapshot| {
                matches!(snapshot.state(), SourceState::Ready)
                    && snapshot
                        .data()
                        .is_some_and(|data| data.contains_key(&key) && data.len() == live)
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let before = updates.borrow_and_update().clone();
        let stamp = before
            .domains()
            .get(&Domain::Presentation)
            .unwrap()
            .observed();
        // A ref/index/rebase invalidation must not emit an empty intermediate
        // row. Such a row made merged/production glyphs alternate with ready.
        std::fs::create_dir(row.worktree.git_dir.as_ref().unwrap().join("rebase-merge")).unwrap();
        git_pub.publish(SourceSnapshot::test_live(
            Some(rows.clone()),
            SourceState::Ready,
            Domain::Git,
        ));
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut saw_refresh = false;
            loop {
                updates.changed().await.unwrap();
                let snapshot = updates.borrow_and_update().clone();
                assert!(
                    snapshot.data().unwrap().contains_key(&key),
                    "display fact disappeared during reprobe"
                );
                if matches!(snapshot.state(), SourceState::Refreshing) {
                    saw_refresh = true;
                    assert_eq!(snapshot.data(), before.data());
                    assert_eq!(
                        snapshot
                            .domains()
                            .get(&Domain::Presentation)
                            .unwrap()
                            .observed(),
                        stamp
                    );
                } else if saw_refresh {
                    break;
                }
            }
        })
        .await
        .unwrap();
        scope.shutdown(Duration::from_secs(2)).await.unwrap();
        fixture.close().await.unwrap();
    }

    /// `git worktree add` registers a checkout with an all-zero HEAD before
    /// pointing it at its branch; a listing then shows that HEAD and Git
    /// cannot read the checkout's status. Such a row has nothing to read
    /// yet, which is not a failure.
    #[tokio::test]
    async fn a_checkout_git_is_still_creating_is_not_a_failed_read() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let rows = ctx
            .repository
            .inventory_status(&ctx.cancellation)
            .await
            .unwrap();
        let row = rows.iter().find(|row| !row.worktree.is_main).unwrap();
        let head_file = row.worktree.git_dir.as_ref().unwrap().join("HEAD");
        std::fs::write(&head_file, format!("{}\n", "0".repeat(40))).unwrap();
        let rows = ctx
            .repository
            .inventory_status(&ctx.cancellation)
            .await
            .unwrap();
        let row = rows.iter().find(|row| !row.worktree.is_main).unwrap();
        assert_eq!(
            row.worktree.head_sha.as_deref(),
            Some("0".repeat(40).as_str())
        );
        assert!(
            row.status.is_none(),
            "Git reads no status for it: {:?}",
            row.error
        );
        let (presentation, needs_retry, _) = enrich(
            ctx,
            row,
            &serde_json::json!({"slugs": {}}),
            None,
            &ConflictCache::default(),
            &CancellationToken::new(),
        )
        .await;
        assert!(!needs_retry, "{:?}", presentation.error);
        assert_eq!(presentation.error, None);
        assert_eq!(presentation.head_sha, None);
        fixture.close().await.unwrap();
    }

    /// One failed read shows on its row and is retried; the lane fails only
    /// when the retry fails too, so a checkout caught mid-operation does not
    /// flash "Git details failed" over every pane.
    #[tokio::test]
    async fn a_row_failure_fails_the_lane_only_when_its_retry_fails_too() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let row = rows.iter().find(|row| !row.worktree.is_main).unwrap();
        let key = wt_core::worktree_target_key(&row.worktree.target);
        // Every probe of a checkout that is not there fails.
        let path = PathBuf::from(&row.worktree.target.path);
        std::fs::rename(&path, path.with_extension("moved")).unwrap();
        let scope = TaskScope::new();
        let (git, git_pub) = derived_channel(&scope, "test-git");
        let (metadata, metadata_pub) = derived_channel(&scope, "test-metadata");
        let (github, github_pub) = derived_channel(&scope, "test-github");
        git_pub.publish(SourceSnapshot::test_live(
            Some(rows.clone()),
            SourceState::Ready,
            Domain::Git,
        ));
        metadata_pub.publish(SourceSnapshot::test_live(
            Some(serde_json::json!({"slugs": {}})),
            SourceState::Ready,
            Domain::Metadata,
        ));
        github_pub.publish(SourceSnapshot::test_live(
            Some(GithubData::default()),
            SourceState::Ready,
            Domain::Github,
        ));
        let deploys = crate::deploy_source::start(&scope, &fixture.ctx).view();
        let facts = start(
            &scope,
            &fixture.ctx,
            git,
            metadata,
            github,
            deploys,
            SelectedDiff::idle(),
        );
        let mut updates = facts.subscribe();
        let first = tokio::time::timeout(
            Duration::from_secs(10),
            updates.wait_for(|snapshot| {
                !matches!(snapshot.state(), SourceState::Refreshing)
                    && snapshot.data().and_then(|data| data.get(&key)).is_some()
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        assert_eq!(*first.state(), SourceState::Ready);
        assert!(first.data().unwrap()[&key].presentation.error.is_some());
        tokio::time::timeout(
            Duration::from_secs(10),
            updates.wait_for(|snapshot| matches!(snapshot.state(), SourceState::Failed(_))),
        )
        .await
        .unwrap()
        .unwrap();
        std::fs::rename(path.with_extension("moved"), &path).unwrap();
        scope.shutdown(Duration::from_secs(2)).await.unwrap();
        fixture.close().await.unwrap();
    }

    #[test]
    fn activity_parsers_read_git_output() {
        assert_eq!(
            parse_shortstat(" 3 files changed, 10 insertions(+), 2 deletions(-)\n"),
            wt_board::DiffStat {
                files: 3,
                added: 10,
                removed: 2
            }
        );
        assert_eq!(
            parse_shortstat(" 1 file changed, 1 deletion(-)"),
            wt_board::DiffStat {
                files: 1,
                added: 0,
                removed: 1
            }
        );
        assert_eq!(parse_shortstat(""), wt_board::DiffStat::default());
        assert_eq!(parse_left_right("4\t7\n"), Some((4, 7)));
        assert_eq!(parse_left_right("garbage"), None);
        assert_eq!(parse_merge_tree(Some(0), b"abc\0"), Some(Vec::new()));
        assert_eq!(
            parse_merge_tree(Some(1), b"abc\0b.rs\0a b.rs\0"),
            Some(vec!["a b.rs".to_owned(), "b.rs".to_owned()])
        );
        // An unresolvable base also exits 1, but writes no tree.
        assert_eq!(parse_merge_tree(Some(1), b""), None);
        assert_eq!(parse_merge_tree(Some(128), b"abc\0"), None);
    }

    /// A rebase starts by checking out its target, so mid-rebase HEAD can be
    /// the base tip itself: past the recorded anchor and contained in the
    /// base. That transient HEAD must not paint the row landed.
    #[tokio::test]
    async fn a_stopped_rebase_does_not_read_as_landed() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        use wt_app_core::test_support::git_at as git;
        let main = fixture.ctx.config.paths.main_clone.clone();
        let anchor = git(&main, &["rev-parse", "HEAD"]);
        std::fs::write(main.join("tracked.txt"), "trunk moved\n").unwrap();
        git(&main, &["commit", "-qam", "trunk moved"]);
        let tip = git(&main, &["rev-parse", "HEAD"]);
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|row| row.worktree.target.branch == "feature/one")
            .unwrap()
            .clone();
        let worktree = PathBuf::from(&row.worktree.target.path);
        // The state `git rebase` leaves while stopped: HEAD detached at the
        // new base, rebase metadata present.
        git(&worktree, &["checkout", "-q", "--detach", &tip]);
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|candidate| candidate.worktree.target.path == row.worktree.target.path)
            .unwrap()
            .clone();
        let git_dir = row.worktree.git_dir.clone().unwrap();
        let slug = row.worktree.target.slug().to_owned();
        let state = serde_json::json!({"slugs": {slug: {"baseBranch": "main", "baseSha": anchor}}});
        let probe = || async {
            enrich(
                &fixture.ctx,
                &row,
                &state,
                None,
                &ConflictCache::default(),
                &fixture.ctx.cancellation,
            )
            .await
            .0
            .landed_on
        };
        // A HEAD at the base tip is a snapshot of the base, not landed work,
        // with or without rebase metadata.
        assert_eq!(probe().await, None);
        std::fs::create_dir(git_dir.join("rebase-merge")).unwrap();
        assert_eq!(probe().await, None);
        assert!(wt_vcs::operation_in_progress(Some(&git_dir)).await);
    }

    /// Two landings the anchor count alone misses: a branch rebased after
    /// its pull request merged (a new head whose patch the base holds), and
    /// a worktree adopted without a fork anchor whose head the base merged.
    #[tokio::test]
    async fn a_rebased_merged_branch_and_an_unanchored_merged_branch_are_landed() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        use wt_app_core::test_support::git_at as git;
        let main = fixture.ctx.config.paths.main_clone.clone();
        let anchor = git(&main, &["rev-parse", "HEAD"]);
        let find = || async {
            fixture
                .ctx
                .repository
                .inventory_status(&fixture.ctx.cancellation)
                .await
                .unwrap()
                .into_iter()
                .find(|row| row.worktree.target.branch == "feature/one")
                .unwrap()
        };
        let row = find().await;
        let worktree = PathBuf::from(&row.worktree.target.path);
        let slug = row.worktree.target.slug().to_owned();
        std::fs::write(worktree.join("own.txt"), "own\n").unwrap();
        git(&worktree, &["add", "own.txt"]);
        git(&worktree, &["commit", "-qm", "own work"]);
        let pushed = git(&worktree, &["rev-parse", "HEAD"]);
        std::fs::write(main.join("tracked.txt"), "trunk moved\n").unwrap();
        git(&main, &["commit", "-qam", "trunk moved"]);
        let moved = git(&main, &["rev-parse", "HEAD"]);
        git(
            &main,
            &["merge", "-q", "--no-ff", "-m", "merge one", "feature/one"],
        );
        let merged: PullRequest = serde_json::from_value(serde_json::json!({
            "number": 42, "url": "https://example.invalid/pull/42",
            "headRefName": "feature/one", "headRefOid": pushed,
            "baseRefName": "main", "mergeCommitOid": "f".repeat(40),
            "title": "Feature", "isDraft": false, "state": "MERGED",
            "checks": "pass", "failedChecks": [], "review": "none",
            "reviewRequests": 0, "requestedReviewers": [],
            "comments": [], "unresolvedThreads": 0, "unresolvedThreadsTotal": 0
        }))
        .unwrap();
        let probe = |state: Value, pr: Option<PullRequest>| {
            let (fixture, find) = (&fixture, &find);
            async move {
                enrich(
                    &fixture.ctx,
                    &find().await,
                    &state,
                    pr.as_ref(),
                    &ConflictCache::default(),
                    &fixture.ctx.cancellation,
                )
                .await
                .0
                .landed_on
            }
        };
        let anchored =
            serde_json::json!({"slugs": {&slug: {"baseBranch": "main", "baseSha": anchor}}});
        let unanchored = serde_json::json!({"slugs": {&slug: {}}});

        // Merged by a merge commit at the pushed head, with no anchor.
        assert_eq!(
            probe(unanchored.clone(), None).await,
            Some(LandingKind::Base)
        );
        // Rebased since: the head is new, and only the merged pull request
        // says the matching patch in the base is this branch's work.
        git(&worktree, &["rebase", "-q", &moved]);
        assert_ne!(git(&worktree, &["rev-parse", "HEAD"]), pushed);
        assert_eq!(probe(anchored.clone(), None).await, None);
        assert_eq!(
            probe(anchored.clone(), Some(merged.clone())).await,
            Some(LandingKind::Base)
        );
        // One commit the base does not hold is work that has not landed.
        std::fs::write(worktree.join("own.txt"), "more\n").unwrap();
        git(&worktree, &["commit", "-qam", "after the merge"]);
        assert_eq!(probe(anchored.clone(), Some(merged.clone())).await, None);
        // Nor has a merge commit, whose resolution no patch comparison sees.
        git(&worktree, &["reset", "-q", "--hard", "HEAD~1"]);
        git(
            &worktree,
            &["merge", "-q", "--no-ff", "--no-commit", &pushed],
        );
        std::fs::write(worktree.join("own.txt"), "resolved by hand\n").unwrap();
        git(&worktree, &["commit", "-qam", "merge the old head"]);
        assert_eq!(probe(anchored, Some(merged)).await, None);
        // Without an anchor, a head that is only the base's own tip is a
        // snapshot of the base, not work that landed.
        git(&worktree, &["reset", "-q", "--hard", "main"]);
        assert_eq!(probe(unanchored, None).await, None);
        fixture.close().await.unwrap();
    }

    /// A worktree started on a newer base tip than its recorded anchor has
    /// no commits of its own, so it is not landed, clean or dirty. Once its
    /// own commit merges into the base, it is.
    #[tokio::test]
    async fn a_fresh_worktree_on_a_newer_base_tip_is_not_landed() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        use wt_app_core::test_support::git_at as git;
        let main = fixture.ctx.config.paths.main_clone.clone();
        let anchor = git(&main, &["rev-parse", "HEAD"]);
        std::fs::write(main.join("tracked.txt"), "trunk moved\n").unwrap();
        git(&main, &["commit", "-qam", "trunk moved"]);
        let tip = git(&main, &["rev-parse", "HEAD"]);
        let find = || async {
            fixture
                .ctx
                .repository
                .inventory_status(&fixture.ctx.cancellation)
                .await
                .unwrap()
                .into_iter()
                .find(|row| row.worktree.target.branch == "feature/one")
                .unwrap()
        };
        let row = find().await;
        let worktree = PathBuf::from(&row.worktree.target.path);
        // Fresh on the newer tip, with the older anchor still recorded.
        git(&worktree, &["reset", "-q", "--hard", &tip]);
        let slug = row.worktree.target.slug().to_owned();
        let state = serde_json::json!({"slugs": {slug: {"baseBranch": "main", "baseSha": anchor}}});
        let probe = |row| {
            let state = state.clone();
            let fixture = &fixture;
            async move {
                enrich(
                    &fixture.ctx,
                    &row,
                    &state,
                    None,
                    &ConflictCache::default(),
                    &fixture.ctx.cancellation,
                )
                .await
                .0
                .landed_on
            }
        };
        assert_eq!(probe(find().await).await, None);
        std::fs::write(worktree.join("scratch.txt"), "dirty\n").unwrap();
        assert_eq!(probe(find().await).await, None);
        std::fs::remove_file(worktree.join("scratch.txt")).unwrap();
        // Its own commit, merged into the base, is landed work.
        std::fs::write(worktree.join("own.txt"), "own\n").unwrap();
        git(&worktree, &["add", "own.txt"]);
        git(&worktree, &["commit", "-qm", "own work"]);
        git(
            &main,
            &["merge", "-q", "--no-ff", "-m", "merge one", "feature/one"],
        );
        assert_eq!(probe(find().await).await, Some(LandingKind::Base));
    }

    /// With a deploy probe for a stage, a landed row also says whether that
    /// stage runs it, read from the stage's deployed ref; moving the ref
    /// invalidates the row's cached facts.
    #[tokio::test]
    async fn a_landed_row_reports_whether_each_probed_stage_runs_it() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        Arc::make_mut(&mut fixture.ctx.config).environments.staging =
            Some(wt_config::EnvironmentConfig {
                deployed: vec!["unused".into()],
                ..Default::default()
            });
        use wt_app_core::test_support::git_at as git;
        let main = fixture.ctx.config.paths.main_clone.clone();
        let anchor = git(&main, &["rev-parse", "HEAD"]);
        let find = || async {
            fixture
                .ctx
                .repository
                .inventory_status(&fixture.ctx.cancellation)
                .await
                .unwrap()
                .into_iter()
                .find(|row| row.worktree.target.branch == "feature/one")
                .unwrap()
        };
        let worktree = PathBuf::from(&find().await.worktree.target.path);
        let slug = find().await.worktree.target.slug().to_owned();
        let state = serde_json::json!({"slugs": {slug: {"baseBranch": "main", "baseSha": anchor}}});
        let facts = || async {
            let row = find().await;
            let presentation = enrich(
                &fixture.ctx,
                &row,
                &state,
                None,
                &ConflictCache::default(),
                &fixture.ctx.cancellation,
            )
            .await
            .0;
            let signature = serde_json::to_string(
                &row_signature(
                    &row,
                    &state,
                    None,
                    &fixture.ctx,
                    &deployed_ref_stamps(&fixture.ctx).await,
                )
                .await,
            )
            .unwrap();
            (presentation.landed_on, presentation.deploys, signature)
        };
        // Not landed: nothing is looked up, and the probed stage reads not
        // deployed rather than as a stage without a probe.
        assert_eq!(
            facts().await.1,
            wt_core::StageDeploys {
                staging: Some(false),
                production: None,
            }
        );
        std::fs::write(worktree.join("own.txt"), "own\n").unwrap();
        git(&worktree, &["add", "own.txt"]);
        git(&worktree, &["commit", "-qm", "own work"]);
        git(
            &main,
            &["merge", "-q", "--no-ff", "-m", "merge one", "feature/one"],
        );
        let waiting = wt_core::StageDeploys {
            staging: Some(false),
            production: None,
        };
        // Landed, and the probe has reported nothing yet.
        let (landed, deploys, before) = facts().await;
        assert_eq!(landed, Some(LandingKind::Base));
        assert_eq!(deploys, waiting);
        // Staging still runs the commit before the merge.
        git(&main, &["update-ref", "refs/wt/deployed/staging", &anchor]);
        let (_, deploys, stale) = facts().await;
        assert_eq!(deploys, waiting);
        assert_ne!(before, stale);
        // A row that is its own clone has another common directory; the
        // ref it depends on is still the main clone's.
        let mut independent = find().await;
        independent.worktree.common_dir = independent.worktree.git_dir.clone();
        let signature = |row: WorktreeSnapshot| {
            let (state, ctx) = (&state, &fixture.ctx);
            async move {
                serde_json::to_string(
                    &row_signature(&row, state, None, ctx, &deployed_ref_stamps(ctx).await).await,
                )
                .unwrap()
            }
        };
        let own_clone_before = signature(independent.clone()).await;
        git(&main, &["update-ref", "refs/wt/deployed/staging", "HEAD"]);
        assert_ne!(own_clone_before, signature(independent).await);
        let (_, deploys, current) = facts().await;
        assert_eq!(
            deploys,
            wt_core::StageDeploys {
                staging: Some(true),
                production: None,
            }
        );
        assert_ne!(stale, current);
    }

    /// A recorded base that exists only as a remote-tracking ref, or not at
    /// all, settles instead of failing every probe and retrying forever.
    #[tokio::test]
    async fn an_origin_only_or_missing_base_does_not_retry_forever() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        use wt_app_core::test_support::git_at as git;
        let main = fixture.ctx.config.paths.main_clone.clone();
        git(
            &main,
            &["update-ref", "refs/remotes/origin/coworker", "HEAD"],
        );
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|row| row.worktree.target.branch == "feature/one")
            .unwrap();
        let worktree = PathBuf::from(&row.worktree.target.path);
        std::fs::write(worktree.join("tracked.txt"), "feature\n").unwrap();
        git(&worktree, &["commit", "-qam", "feature change"]);
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|row| row.worktree.target.branch == "feature/one")
            .unwrap();
        let slug = row.worktree.target.slug().to_owned();
        for base in ["coworker", "deleted-by-hand"] {
            let state = serde_json::json!({"slugs": {slug.clone(): {"baseBranch": base}}});
            let (presentation, needs_retry, _) = enrich(
                &fixture.ctx,
                row,
                &state,
                None,
                &ConflictCache::default(),
                &fixture.ctx.cancellation,
            )
            .await;
            assert!(!needs_retry, "{base}: {:?}", presentation.error);
            assert_eq!(presentation.error, None);
            assert_eq!(presentation.landed_on, None);
        }
        let state = serde_json::json!({"slugs": {slug.clone(): {"baseBranch": "coworker"}}});
        let (presentation, _, _) = enrich(
            &fixture.ctx,
            row,
            &state,
            None,
            &ConflictCache::default(),
            &fixture.ctx.cancellation,
        )
        .await;
        assert_eq!(
            presentation.first_commit_title.as_deref(),
            Some("feature change")
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn enrichment_reads_diff_activity_base_counts_and_conflicts() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        use wt_app_core::test_support::git_at as git;
        let main = fixture.ctx.config.paths.main_clone.clone();
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let worktree = PathBuf::from(
            &rows
                .iter()
                .find(|row| row.worktree.target.branch == "feature/one")
                .unwrap()
                .worktree
                .target
                .path,
        );
        std::fs::write(worktree.join("tracked.txt"), "feature\n").unwrap();
        git(&worktree, &["commit", "-qam", "feature change"]);
        std::fs::write(main.join("tracked.txt"), "trunk\n").unwrap();
        git(&main, &["commit", "-qam", "trunk change"]);
        std::fs::write(worktree.join("new.txt"), "one\ntwo\n").unwrap();
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|row| row.worktree.target.branch == "feature/one")
            .unwrap();
        let state = serde_json::json!({"slugs": {}});
        let conflicts = ConflictCache::default();
        let (presentation, _, anchors) = enrich(
            &fixture.ctx,
            row,
            &state,
            None,
            &conflicts,
            &fixture.ctx.cancellation,
        )
        .await;
        assert_eq!(
            presentation.diff,
            Some(wt_board::DiffStat {
                files: 2,
                added: 3,
                removed: 1
            })
        );
        assert_eq!(presentation.base_ahead, Some(1));
        assert_eq!(presentation.base_behind, Some(1));
        assert_eq!(
            presentation.base_conflicts.as_deref(),
            Some(&["tracked.txt".to_owned()][..])
        );
        assert!(presentation.last_commit_ms.is_some_and(|ms| ms > 0));
        assert!(presentation.created_ms.is_some_and(|ms| ms > 0));

        // The probe result is cached for the exact commit pair, and a cached
        // entry answers later passes without probing again.
        let pair = anchors.conflict_pair.clone().unwrap();
        assert_eq!(pair.0, presentation.head_sha.clone().unwrap());
        assert_eq!(
            conflicts.lock().unwrap().get(&pair).cloned(),
            Some(Some(vec!["tracked.txt".to_owned()]))
        );
        conflicts
            .lock()
            .unwrap()
            .insert(pair.clone(), Some(vec!["cached.rs".into()]));
        let (cached, _, _) = enrich(
            &fixture.ctx,
            row,
            &state,
            None,
            &conflicts,
            &fixture.ctx.cancellation,
        )
        .await;
        assert_eq!(
            cached.base_conflicts.as_deref(),
            Some(&["cached.rs".to_owned()][..])
        );

        // The epoch refresh reruns only the working-tree diff from the
        // recorded fork point.
        std::fs::write(worktree.join("new.txt"), "one\ntwo\nthree\n").unwrap();
        let merge_base = anchors.merge_base.unwrap();
        assert_eq!(
            diff_stat(
                &fixture.ctx,
                &worktree,
                &merge_base,
                &fixture.ctx.cancellation
            )
            .await,
            Some(wt_board::DiffStat {
                files: 2,
                added: 4,
                removed: 1
            })
        );

        // An unresolvable commit is unknown, never clean, and is not cached.
        assert!(matches!(
            merge_conflicts(
                &fixture.ctx,
                &worktree,
                "0000000000000000000000000000000000000001",
                &pair.0,
                GIT_TIMEOUT,
                &fixture.ctx.cancellation,
            )
            .await,
            ConflictProbe::Failed { timed_out: false }
        ));
        // A clean pair settles without listing.
        assert!(matches!(
            merge_conflicts(
                &fixture.ctx,
                &worktree,
                &pair.0,
                &pair.0,
                GIT_TIMEOUT,
                &fixture.ctx.cancellation,
            )
            .await,
            ConflictProbe::Settled(Some(files)) if files.is_empty()
        ));
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn untracked_line_counting_stops_at_the_row_byte_budget() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let rows = fixture
            .ctx
            .repository
            .inventory_status(&fixture.ctx.cancellation)
            .await
            .unwrap();
        let worktree = PathBuf::from(
            &rows
                .iter()
                .find(|row| row.worktree.target.branch == "feature/one")
                .unwrap()
                .worktree
                .target
                .path,
        );
        // Five files of just under the per-file cap exceed the row budget.
        let per_file = usize::try_from(MAX_UNTRACKED_FILE_BYTES).unwrap() - 1;
        for index in 0..5 {
            std::fs::write(
                worktree.join(format!("big-{index}.txt")),
                vec![b'\n'; per_file],
            )
            .unwrap();
        }
        let (files, lines) = untracked_lines(&fixture.ctx, &worktree, &fixture.ctx.cancellation)
            .await
            .unwrap();
        assert_eq!(files, 5);
        assert_eq!(u64::from(lines), MAX_UNTRACKED_TOTAL_BYTES);
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn overlay_publishes_board_without_waiting_for_git_facts() {
        let scope = TaskScope::new();
        let (board_input, board_publisher) = derived_channel(&scope, "test-board");
        let (facts_input, _facts_publisher) = derived_channel(&scope, "test-facts");
        let (git_input, _git_publisher) = derived_channel(&scope, "test-git");
        let (metadata_input, _metadata_publisher) = derived_channel(&scope, "test-metadata");
        let (github_input, _github_publisher) = derived_channel(&scope, "test-github");
        let output = overlay(
            &scope,
            board_input.clone(),
            facts_input,
            git_input,
            metadata_input,
            github_input,
            "main".into(),
        );
        let mut updates = output.subscribe();

        let publish_board = |publisher: &DerivedPublisher<Board>, title: &str, head: &str| {
            publisher.publish(SourceSnapshot::test_live(
                Some(Board {
                    rows: vec![BoardRow {
                        key: "alpha".into(),
                        title: title.into(),
                        git: GitPresentation {
                            head_sha: Some(head.into()),
                            ..GitPresentation::default()
                        },
                        ..BoardRow::default()
                    }],
                    ..Board::default()
                }),
                SourceState::Ready,
                Domain::Git,
            ));
        };
        publish_board(&board_publisher, "first title", "old-head");
        tokio::time::timeout(
            Duration::from_secs(1),
            updates.wait_for(|snapshot| {
                snapshot.data().is_some_and(|board| {
                    board
                        .rows
                        .first()
                        .is_some_and(|row| row.title == "first title")
                })
            }),
        )
        .await
        .unwrap()
        .unwrap();

        publish_board(&board_publisher, "updated title", "new-head");
        tokio::time::timeout(
            Duration::from_secs(1),
            updates.wait_for(|snapshot| {
                snapshot.data().is_some_and(|board| {
                    board.rows.first().is_some_and(|row| {
                        row.title == "updated title"
                            && row.git.head_sha.as_deref() == Some("new-head")
                    })
                })
            }),
        )
        .await
        .unwrap()
        .unwrap();

        let current = updates.borrow().data().unwrap().rows[0].clone();
        assert_eq!(current.title, "updated title");
        assert_eq!(current.git.head_sha.as_deref(), Some("new-head"));
        assert_eq!(current.git.landed_on, None);
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn git_presentation_facts_meet_the_persisted_source_contract() {
        let sample = PresentationMap::from([(
            "feature-one".to_owned(),
            GitFact {
                identity: FactIdentity {
                    path: "/repo/worktrees/feature-one".into(),
                    branch: "feature/one".into(),
                    head: Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904".into()),
                    base_branch: "main".into(),
                    base_sha: Some("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".into()),
                    pr: Some(PrIdentity {
                        number: 812,
                        title: "Batch GitHub reads".into(),
                        head_oid: Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904".into()),
                        state: "OPEN".into(),
                        base: "main".into(),
                        merge_oid: None,
                    }),
                },
                presentation: GitPresentation {
                    head_sha: Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904".into()),
                    pr_title: Some("Batch GitHub reads".into()),
                    first_commit_title: Some("Batch reads by chunk".into()),
                    base_conflicts: Some(Vec::new()),
                    diff: Some(wt_board::DiffStat {
                        files: 4,
                        added: 120,
                        removed: 14,
                    }),
                    last_commit_ms: Some(1_760_000_000_000),
                    created_ms: Some(1_759_900_000_000),
                    base_ahead: Some(3),
                    base_behind: Some(1),
                    ..GitPresentation::default()
                },
                merge_base: None,
            },
        )]);
        wt_runtime::conformance::persisted_source("git-presentation", Domain::Presentation, sample)
            .await;
    }
}
