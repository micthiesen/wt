//! Which worktrees will conflict with each other: every pair heading for
//! the same base is test-merged, commit against commit, before either lands.
//!
//! A warning that is wrong or cannot be acted on teaches the reader to
//! ignore it, so what is left out is as much the design as what is shown:
//!
//! - Only commits count. Uncommitted edits are not looked at.
//! - A pair is compared while both sides are still going to merge into the
//!   same branch. A row that landed, was dropped or set aside for later, has
//!   no commits, or has had none for [`IDLE_AFTER`] with no open pull request
//!   is not ([`standing`]). Neither is a row with the one it is stacked on:
//!   that is the row's own base conflict.
//! - A row answers for its own commits only. A HEAD also carries the trunk
//!   it forked from and the parent it is stacked on, squash-merged or not,
//!   so a file those alone conflict on is dropped ([`own_conflicts`]).
//! - A file that already conflicts with a row's base is reported there.
//! - Lockfiles and files marked `linguist-generated` are left out: they are
//!   regenerated, not merged.
//!
//! It costs no Git process while no HEAD moves. Results are kept by commit
//! pair, so a base that moves, a status or a GitHub read re-derives the list
//! from memory, and a new commit re-reads only that row's pairs, and of those
//! only the ones that changed a file in common. Two files that Git clashes on
//! under different names (one side renames a directory the other adds to, or
//! puts a file where the other has a directory) are therefore missed.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use wt_app_core::context::AppContext;
use wt_board::{Board, PairConflictView};
use wt_config::BranchConfig;
use wt_core::Domain;
use wt_ops::host_facts;
use wt_platform::process::ProcessError;
use wt_runtime::{
    DiskCache, Persistence, RefreshPolicy, SourceHandle, SourceSnapshot, SourceSpec, SourceState,
    Stamp, TaskScope, derived_channel, leaf_channel,
};
use wt_vcs::WorktreeSnapshot;

use crate::git_presentation::{ConflictProbe, GitFact, PresentationMap, merge_conflicts, try_git};
use crate::local_source::Metadata;

const SOURCE: &str = "pair-conflicts";
/// Git processes this lane runs at once. It is the least urgent Git work wt
/// does, on a machine its agents keep busy.
const MAX_CONCURRENT: usize = 2;
/// Waited out after a change, so a burst of commits is compared once.
const SETTLE: Duration = Duration::from_secs(2);
/// A merge of two branches takes tens of milliseconds even in a large
/// repository. One that takes this long is not worth its cost.
const TIMEOUT: Duration = Duration::from_secs(4);
/// How long a failed read is left alone, and how long the whole lane rests
/// after one that timed out.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// A guess at when a branch nobody opened a pull request for stopped being
/// work in progress.
const IDLE_AFTER: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Files named per pair; the rest are counted.
const MAX_FILES: usize = 20;
const LOCKFILES: [&str; 16] = [
    "Cargo.lock",
    "Gemfile.lock",
    "Package.resolved",
    "Pipfile.lock",
    "Podfile.lock",
    "bun.lock",
    "bun.lockb",
    "composer.lock",
    "deno.lock",
    "flake.lock",
    "go.sum",
    "npm-shrinkwrap.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "uv.lock",
    "yarn.lock",
];

/// What the last pass found. Rows are named by their target key.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairConflicts {
    /// Every row the pass could judge. One missing here, as during a rebase,
    /// may conflict with any other.
    rows: BTreeMap<String, Judged>,
    pairs: Vec<PairConflict>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Judged {
    head: String,
    /// Whether no pair for this row means it conflicts with none: false for
    /// one left out on purpose, or with a pair that could not be read.
    complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PairConflict {
    sides: [Side; 2],
    files: Vec<String>,
    file_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Side {
    key: String,
    branch: String,
    head: String,
}

/// One worktree another conflicts with, for a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict<'a> {
    /// The other worktree's target key.
    pub key: &'a str,
    pub files: &'a [String],
    pub file_count: usize,
}

impl PairConflicts {
    /// What the running engine last saved, for a command. `None` without a
    /// running one: a row dropped or landed since would still be warned of.
    pub fn recorded(context: &AppContext) -> Option<Self> {
        let paths = &context.config.paths;
        let engine = host_facts::directory(&paths.cache_root, &context.config.repo_id);
        if !host_facts::writer_alive(&engine) {
            return None;
        }
        let (saved, _) = DiskCache::<Self>::new(&context.caches).peek(SOURCE)?;
        Some(saved)
    }

    /// The live worktrees `key` conflicts with, `heads` being where every
    /// live worktree is now. `None` when none is known and that is not proof
    /// of none: the row or another has not been compared where it is now.
    pub fn of<'a>(
        &'a self,
        key: &str,
        heads: &BTreeMap<String, Option<String>>,
    ) -> Option<Vec<Conflict<'a>>> {
        let at = |key: &str| heads.get(key).and_then(Option::as_deref);
        let found = self
            .partners(key)
            .filter(|(own, other, _)| {
                at(&own.key) == Some(&own.head) && at(&other.key) == Some(&other.head)
            })
            .map(|(_, other, pair)| Conflict {
                key: &other.key,
                files: &pair.files,
                file_count: pair.file_count,
            })
            .collect::<Vec<_>>();
        let judged = |key: &str, head: &str| self.rows.get(key).filter(|row| row.head == head);
        let none = || {
            judged(key, at(key)?).filter(|row| row.complete)?;
            // A checkout with no commit yet has nothing to conflict.
            heads
                .iter()
                .filter_map(|(key, head)| Some((key, head.as_deref()?)))
                .all(|(key, head)| judged(key, head).is_some())
                .then(Vec::new)
        };
        if found.is_empty() {
            none()
        } else {
            Some(found)
        }
    }

    /// The pairs `key` is in, as its own side and the other's.
    fn partners(&self, key: &str) -> impl Iterator<Item = (&Side, &Side, &PairConflict)> {
        self.pairs.iter().filter_map(move |pair| {
            let [first, second] = &pair.sides;
            if first.key == key {
                Some((first, second, pair))
            } else if second.key == key {
                Some((second, first, pair))
            } else {
                None
            }
        })
    }
}

fn spec(context: &AppContext) -> SourceSpec<PairConflicts> {
    SourceSpec {
        name: SOURCE,
        domain: Domain::Presentation,
        // Also how a command reads it (`PairConflicts::recorded`).
        persistence: Persistence::Disk(DiskCache::new(&context.caches)),
        policy: RefreshPolicy::default(),
    }
}

/// Whether and how a row takes part.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Standing {
    Compared(Candidate),
    /// It has nothing left to merge, so it conflicts with nobody.
    Done,
    /// It may conflict once it is picked up again, and nobody asks now.
    Aside,
    /// It cannot be judged now, as during a rebase.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    path: PathBuf,
    commits: Commits,
    base_conflicts: Vec<String>,
}

/// The commits that settle which work is a row's own.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Commits {
    head: String,
    /// Of HEAD and the row's base branch.
    merge_base: String,
    /// The recorded fork point.
    fork: Option<String>,
}

fn standing(fact: &GitFact, entry: &Value, now_ms: u64) -> Standing {
    let git = &fact.presentation;
    if git.landed_on.is_some() || entry["work"]["state"] == "dropped" {
        return Standing::Done;
    }
    // Before the count: HEAD is on the base until the first commit is replayed.
    if git.rebasing {
        return Standing::Unknown;
    }
    if git.base_ahead == Some(0) {
        return Standing::Done;
    }
    let open_pr = fact
        .identity
        .pr
        .as_ref()
        .is_some_and(|pr| pr.state == "OPEN");
    let idle = git
        .last_commit_ms
        .is_some_and(|at| u128::from(now_ms.saturating_sub(at)) > IDLE_AFTER.as_millis());
    if entry["later"] == true || (idle && !open_pr) {
        return Standing::Aside;
    }
    match (&fact.identity.head, &fact.merge_base, git.base_ahead) {
        (Some(head), Some(merge_base), Some(_)) => Standing::Compared(Candidate {
            path: PathBuf::from(&fact.identity.path),
            commits: Commits {
                head: head.clone(),
                merge_base: merge_base.clone(),
                fork: fact.identity.base_sha.clone(),
            },
            base_conflicts: git.base_conflicts.clone().unwrap_or_default(),
        }),
        _ => Standing::Unknown,
    }
}

fn local_name(branch: &str) -> &str {
    branch.strip_prefix("origin/").unwrap_or(branch)
}

/// The branches that are only merged into: trunk, production and those kept
/// fresh. Each may have a worktree of its own.
fn landing_branches(config: &BranchConfig) -> BTreeSet<&str> {
    std::iter::once(&config.base)
        .chain(&config.production)
        .chain(&config.keep_fresh)
        .map(|branch| local_name(branch))
        .collect()
}

/// The rows `key` is stacked on, nearest first, and the branch the whole
/// stack lands on: one of `landing`, or one that no row is on.
fn ancestry<'a>(
    key: &'a str,
    facts: &'a PresentationMap,
    landing: &BTreeSet<&str>,
) -> (Vec<&'a str>, &'a str) {
    let row_on = |branch: &str| {
        facts
            .iter()
            .find(|(_, fact)| fact.identity.branch == branch)
            .map(|(key, _)| key.as_str())
    };
    let mut parents = Vec::new();
    let mut at = key;
    loop {
        let base = local_name(&facts[at].identity.base_branch);
        match row_on(base) {
            // A cycle in the recorded bases ends the walk.
            Some(parent)
                if parent != key && !parents.contains(&parent) && !landing.contains(base) =>
            {
                parents.push(parent);
                at = parent;
            }
            _ => return (parents, base),
        }
    }
}

/// Two rows to compare, by key.
type Pair<'a> = (&'a str, &'a str);

/// Every pair of `candidates` that will merge into the same branch and is
/// not one stack's ancestor and descendant.
fn pairs<'a>(
    candidates: &[&'a str],
    facts: &'a PresentationMap,
    landing: &BTreeSet<&str>,
) -> Vec<Pair<'a>> {
    let ancestry = candidates
        .iter()
        .map(|key| ancestry(key, facts, landing))
        .collect::<Vec<_>>();
    let mut pairs = Vec::new();
    for (at, first) in candidates.iter().enumerate() {
        for (offset, second) in candidates[at + 1..].iter().enumerate() {
            let (above_first, lands_first) = &ancestry[at];
            let (above_second, lands_second) = &ancestry[at + 1 + offset];
            if lands_first == lands_second
                && !above_first.contains(second)
                && !above_second.contains(first)
            {
                pairs.push((*first, *second));
            }
        }
    }
    pairs
}

/// Whether a file is regenerated from others rather than merged by hand.
fn is_lockfile(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    LOCKFILES.contains(&name)
}

/// A read that is not repeated for the same commits, or not before a time.
#[derive(Clone, Debug)]
enum Kept<T> {
    Known(T),
    Failed { retry_at: Instant },
}

impl<T> Kept<T> {
    fn known(&self) -> Option<&T> {
        match self {
            Self::Known(value) => Some(value),
            Self::Failed { .. } => None,
        }
    }

    /// Whether this answers for now, with a value or with a failure too
    /// recent to try again.
    fn holds(&self, now: Instant) -> bool {
        match self {
            Self::Known(_) => true,
            Self::Failed { retry_at } => *retry_at > now,
        }
    }
}

/// A row's own work.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Own {
    /// The commit it starts from: trunk, or the parent it is stacked on.
    start: String,
    /// The paths it changed since. `None` when Git lists more than is read:
    /// a change to that much overlaps everything.
    changed: Option<Arc<BTreeSet<String>>>,
}

/// The files a merge of two rows leaves in conflict ([`own_conflicts`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Clashes {
    own: Vec<String>,
    /// Those that conflict without one row's own work already.
    carried: Vec<String>,
}

/// Two rows, in the order they are merged.
type Merge = (Commits, Commits);

#[derive(Default)]
struct Lane {
    own: HashMap<Commits, Kept<Own>>,
    merged: HashMap<Merge, Kept<Clashes>>,
    /// Git is too slow here to go on now.
    resting_until: Option<Instant>,
    /// Pairs test-merged so far.
    merges: usize,
}

/// Why a read has no answer.
#[derive(Debug)]
enum Unread {
    /// These commits have none.
    Here,
    /// Git is too slow, or too old, for the next to have one either.
    Anywhere,
}

impl From<ProcessError> for Unread {
    fn from(error: ProcessError) -> Self {
        match error {
            ProcessError::Timeout { .. } => Self::Anywhere,
            _ => Self::Here,
        }
    }
}

impl Lane {
    /// The conflicts between `facts`' rows, reading from Git only what no
    /// earlier pass read.
    async fn compare(
        &mut self,
        context: &AppContext,
        facts: &PresentationMap,
        state: &Value,
        now_ms: u64,
        cancel: &CancellationToken,
    ) -> PairConflicts {
        let started = Instant::now();
        let landing = landing_branches(&context.config.branch);
        let mut candidates = BTreeMap::<&str, Candidate>::new();
        let mut result = PairConflicts::default();
        for (key, fact) in facts {
            let standing = standing(fact, &state["slugs"][key], now_ms);
            let complete = match &standing {
                Standing::Unknown => continue,
                Standing::Done => true,
                Standing::Aside => false,
                // Any other base may be a parent whose worktree went: what
                // the row lands on is not known.
                Standing::Compared(_) => landing.contains(ancestry(key, facts, &landing).1),
            };
            if let Some(head) = fact.identity.head.clone() {
                let judged = Judged { head, complete };
                result.rows.insert(key.clone(), judged);
            }
            if let Standing::Compared(candidate) = standing {
                candidates.insert(key, candidate);
            }
        }
        let keys = candidates.keys().copied().collect::<Vec<_>>();
        let pairs = pairs(&keys, facts, &landing)
            .into_iter()
            .map(|(first, second)| Compared {
                keys: [first, second],
                rows: [&candidates[first], &candidates[second]],
            })
            .collect::<Vec<_>>();
        self.read_own(context, &pairs, cancel).await;
        let merges = self.merges;
        self.read_merges(context, &pairs, cancel).await;
        self.forget_unused(&pairs);

        for pair in &pairs {
            let found = match self.overlap(pair) {
                Some(false) => continue,
                Some(true) => self.merged.get(&pair.merge()).and_then(Kept::known),
                None => None,
            };
            // A carried conflict hides one of the rows' own in the same file.
            let hidden = |found: &Clashes| {
                let changed = |row: &&Candidate, file| {
                    self.own(row)
                        .and_then(|own| own.changed.as_ref())
                        .is_none_or(|changed| changed.contains(file))
                };
                found
                    .carried
                    .iter()
                    .any(|file| pair.rows.iter().all(|row| changed(row, file)))
            };
            if found.is_none_or(hidden) {
                for key in pair.keys {
                    if let Some(row) = result.rows.get_mut(key) {
                        row.complete = false;
                    }
                }
            }
            let Some(found) = found else { continue };
            let mut files = found
                .own
                .iter()
                .filter(|file| {
                    !pair
                        .rows
                        .iter()
                        .any(|row| row.base_conflicts.contains(file))
                })
                .cloned()
                .collect::<Vec<_>>();
            if files.is_empty() {
                continue;
            }
            let file_count = files.len();
            files.truncate(MAX_FILES);
            let side = |at: usize| Side {
                key: pair.keys[at].to_owned(),
                branch: facts[pair.keys[at]].identity.branch.clone(),
                head: pair.rows[at].commits.head.clone(),
            };
            result.pairs.push(PairConflict {
                sides: [side(0), side(1)],
                files,
                file_count,
            });
        }
        if self.merges > merges {
            tracing::debug!(
                rows = candidates.len(),
                pairs = pairs.len(),
                merged = self.merges - merges,
                conflicts = result.pairs.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "compared worktrees with each other"
            );
        }
        result
    }

    fn own(&self, row: &Candidate) -> Option<&Own> {
        self.own.get(&row.commits).and_then(Kept::known)
    }

    /// Whether two rows changed a file in common; `None` when that could
    /// not be read. Without one there is nothing to conflict on.
    fn overlap(&self, pair: &Compared<'_>) -> Option<bool> {
        let [one, two] = pair.rows;
        if one.commits.head == two.commits.head {
            return Some(false);
        }
        Some(match (&self.own(one)?.changed, &self.own(two)?.changed) {
            (Some(one), Some(two)) => !one.is_disjoint(two),
            _ => true,
        })
    }

    async fn read_own(
        &mut self,
        context: &AppContext,
        pairs: &[Compared<'_>],
        cancel: &CancellationToken,
    ) {
        let wanted = pairs
            .iter()
            .flat_map(|pair| pair.rows)
            .map(|row| (row.commits.clone(), row.path.clone()))
            .collect::<BTreeMap<_, _>>();
        let read = read_each(
            wanted.into_iter().collect(),
            &self.own,
            &mut self.resting_until,
            cancel,
            |commits, path| {
                let (context, cancel) = (context.clone(), cancel.clone());
                async move { own_work(&context, &path, commits, &cancel).await }
            },
        )
        .await;
        self.own.extend(read);
    }

    async fn read_merges(
        &mut self,
        context: &AppContext,
        pairs: &[Compared<'_>],
        cancel: &CancellationToken,
    ) {
        let mut wanted = BTreeMap::new();
        for pair in pairs {
            if self.overlap(pair) != Some(true) {
                continue;
            }
            let merge = pair.merge();
            let own = |commits: &Commits| self.own.get(commits).and_then(Kept::known);
            if let (Some(ours), Some(theirs)) = (own(&merge.0), own(&merge.1)) {
                let starts = [ours.start.clone(), theirs.start.clone()];
                wanted.insert(merge, (pair.rows[0].path.clone(), starts));
            }
        }
        let read = read_each(
            wanted.into_iter().collect(),
            &self.merged,
            &mut self.resting_until,
            cancel,
            |(ours, theirs), (path, starts)| {
                let (context, cancel) = (context.clone(), cancel.clone());
                async move {
                    let heads = [ours.head, theirs.head];
                    own_conflicts(&context, &path, heads, starts, &cancel).await
                }
            },
        )
        .await;
        self.merges += read.len();
        self.merged.extend(read);
    }

    /// Drop what no current pair asks for: a failed read kept for a row that
    /// is in none would wake the lane for nothing.
    fn forget_unused(&mut self, pairs: &[Compared<'_>]) {
        let rows = pairs
            .iter()
            .flat_map(|pair| pair.rows)
            .map(|row| &row.commits)
            .collect::<HashSet<_>>();
        self.own.retain(|commits, _| rows.contains(commits));
        let merges = pairs.iter().map(Compared::merge).collect::<HashSet<_>>();
        self.merged.retain(|merge, _| merges.contains(merge));
    }

    /// When a read that failed may be tried again.
    fn retry_at(&self) -> Option<Instant> {
        fn failed<T>(kept: &Kept<T>) -> Option<Instant> {
            match kept {
                Kept::Known(_) => None,
                Kept::Failed { retry_at } => Some(*retry_at),
            }
        }
        self.resting_until.or_else(|| {
            self.own
                .values()
                .filter_map(failed)
                .chain(self.merged.values().filter_map(failed))
                .min()
        })
    }
}

/// Two rows being compared.
struct Compared<'a> {
    keys: [&'a str; 2],
    rows: [&'a Candidate; 2],
}

impl Compared<'_> {
    /// The same whichever row comes first on the board.
    fn merge(&self) -> Merge {
        let [one, two] = self.rows.map(|row| row.commits.clone());
        if one <= two { (one, two) } else { (two, one) }
    }
}

/// Read each of `wanted` that `kept` does not answer, [`MAX_CONCURRENT`] at
/// a time, and none after one that says the rest will fail.
async fn read_each<K, I, T, Read>(
    wanted: Vec<(K, I)>,
    kept: &HashMap<K, Kept<T>>,
    resting_until: &mut Option<Instant>,
    cancel: &CancellationToken,
    read: impl Fn(K, I) -> Read,
) -> Vec<(K, Kept<T>)>
where
    K: Clone + Eq + std::hash::Hash,
    Read: Future<Output = Result<T, Unread>>,
{
    let now = Instant::now();
    if resting_until.is_some_and(|until| until > now) {
        return Vec::new();
    }
    *resting_until = None;
    let due = wanted
        .into_iter()
        .filter(|(key, _)| !kept.get(key).is_some_and(|kept| kept.holds(now)))
        .map(|(key, input)| {
            let answer = read(key.clone(), input);
            async move { (key, answer.await) }
        })
        .collect::<Vec<_>>();
    let mut reads = stream::iter(due).buffer_unordered(MAX_CONCURRENT);
    let mut results = Vec::new();
    while let Some((key, answer)) = reads.next().await {
        if cancel.is_cancelled() {
            break;
        }
        let retry_at = Instant::now() + RETRY_AFTER;
        match answer {
            Ok(value) => results.push((key, Kept::Known(value))),
            Err(Unread::Here) => results.push((key, Kept::Failed { retry_at })),
            Err(Unread::Anywhere) => {
                tracing::info!("cannot compare worktrees here: Git is too slow or too old");
                *resting_until = Some(retry_at);
                // Later than the lane, which reads the others first: they
                // would never get a turn behind one that is always slow.
                let retry_at = retry_at + RETRY_AFTER;
                results.push((key, Kept::Failed { retry_at }));
                break;
            }
        }
    }
    results
}

async fn is_ancestor(
    context: &AppContext,
    path: &Path,
    ancestor: &str,
    of: &str,
    cancel: &CancellationToken,
) -> Result<bool, Unread> {
    let args = ["merge-base", "--is-ancestor", ancestor, of];
    let output = try_git(context, path, args, TIMEOUT, cancel).await?;
    // A recorded fork point that is gone from the repository exits 128.
    Ok(output.status.success())
}

/// Where a row's own work starts and which files it changed. That is its
/// merge base, unless the recorded fork point is further along: once a
/// parent is squash-merged and gone, the row's base is trunk, which holds
/// none of the parent's commits, and only the record tells them from its own.
async fn own_work(
    context: &AppContext,
    path: &Path,
    commits: Commits,
    cancel: &CancellationToken,
) -> Result<Own, Unread> {
    let Commits {
        head,
        merge_base,
        fork,
    } = commits;
    let start = match fork.filter(|fork| *fork != merge_base) {
        Some(fork)
            if is_ancestor(context, path, &merge_base, &fork, cancel).await?
                && is_ancestor(context, path, &fork, &head, cancel).await? =>
        {
            fork
        }
        _ => merge_base,
    };
    // Both names of a renamed file: another row knows it by its old one.
    let args = ["diff", "--name-only", "--no-renames", "-z", &start, &head];
    let output = try_git(context, path, args, TIMEOUT, cancel).await?;
    if !output.stdout_truncated && !output.status.success() {
        return Err(Unread::Here);
    }
    let changed = (!output.stdout_truncated).then(|| {
        Arc::new(
            output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .collect(),
        )
    });
    Ok(Own { start, changed })
}

/// The files a merge of two rows leaves in conflict through their own work,
/// less those that are regenerated. A file that one row's HEAD conflicts on
/// with where the other's work starts would conflict without that work, on
/// the trunk or parent commits a HEAD carries.
async fn own_conflicts(
    context: &AppContext,
    path: &Path,
    heads: [String; 2],
    starts: [String; 2],
    cancel: &CancellationToken,
) -> Result<Clashes, Unread> {
    let merge = async |ours: &str, theirs: &str| match merge_conflicts(
        context, path, ours, theirs, TIMEOUT, cancel,
    )
    .await
    {
        ConflictProbe::Settled(Some(files)) => Ok(files),
        ConflictProbe::Settled(None) | ConflictProbe::Failed { timed_out: true } => {
            Err(Unread::Anywhere)
        }
        ConflictProbe::Failed { timed_out: false } => Err(Unread::Here),
    };
    let mut files = merge(&heads[0], &heads[1]).await?;
    files.retain(|file| !is_lockfile(file));
    let mut clashes = Clashes::default();
    if files.is_empty() {
        return Ok(clashes);
    }
    if starts[0] != starts[1] {
        for (ours, theirs) in [(&starts[0], &heads[1]), (&heads[0], &starts[1])] {
            let without = merge(ours, theirs).await?;
            let carried = files.extract_if(.., |file| without.contains(file));
            clashes.carried.extend(carried);
        }
        if files.is_empty() {
            return Ok(clashes);
        }
    }
    let mut args = ["check-attr", "-z", "linguist-generated", "--"]
        .map(str::to_owned)
        .to_vec();
    args.extend(files.iter().cloned());
    let output = try_git(context, path, args, TIMEOUT, cancel).await?;
    if output.status.success() {
        let text = output.stdout_text();
        let generated = generated_files(&text);
        files.retain(|file| !generated.contains(file.as_str()));
    }
    clashes.own = files;
    Ok(clashes)
}

/// The paths `git check-attr -z` (path, attribute, value) says are generated.
fn generated_files(text: &str) -> HashSet<&str> {
    let fields = text.split('\0').collect::<Vec<_>>();
    fields
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|field| matches!(field[2], "set" | "true"))
        .map(|field| field[0])
        .collect()
}

/// Whether `facts` were read by this process and name every worktree the
/// live scan does. A lane that has only read some rows yet would take the
/// others' conflicts off the board and put them back.
fn complete(
    facts: &SourceSnapshot<PresentationMap>,
    git: &SourceSnapshot<Vec<WorktreeSnapshot>>,
) -> bool {
    let live = |domains: &wt_runtime::DomainMap, domain| {
        domains.get(&domain).is_some_and(|meta| meta.is_live())
    };
    let (Some(facts_data), Some(rows)) = (facts.data(), git.data()) else {
        return false;
    };
    live(facts.domains(), Domain::Presentation)
        && live(git.domains(), Domain::Git)
        && rows
            .iter()
            .filter(|row| !row.worktree.is_main)
            .all(|row| facts_data.contains_key(&wt_core::worktree_target_key(&row.worktree.target)))
}

pub fn start(
    scope: &TaskScope,
    context: &AppContext,
    facts: SourceHandle<PresentationMap>,
    git: SourceHandle<Vec<WorktreeSnapshot>>,
    metadata: SourceHandle<Metadata>,
) -> SourceHandle<PairConflicts> {
    let (source, mut publisher) = leaf_channel(scope, spec(context));
    let cancellation = scope.token();
    let context = context.clone();
    scope.spawn(async move {
        let mut fact_updates = facts.subscribe();
        let mut metadata_updates = metadata.subscribe();
        fact_updates.mark_changed();
        let mut lane = Lane::default();
        let mut published: Option<PairConflicts> = None;
        loop {
            let retry_at = lane.retry_at();
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                // Its inputs are refreshed by the lanes that read them.
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    continue;
                }
                changed = fact_updates.changed() => if changed.is_err() { break; },
                changed = metadata_updates.changed() => if changed.is_err() { break; },
                _ = tokio::time::sleep_until(retry_at.unwrap_or_else(Instant::now)),
                    if retry_at.is_some() => {},
            }
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                _ = tokio::time::sleep(SETTLE) => {}
            }
            let observed = Stamp::now();
            let facts = fact_updates.borrow_and_update().clone();
            let metadata = metadata_updates.borrow_and_update().clone();
            let git = git.snapshot();
            if !complete(&facts, &git) {
                continue;
            }
            let (Some(facts), Some(state), Some(rows)) =
                (facts.data(), metadata.data(), git.data())
            else {
                continue;
            };
            // A row removed since the facts were read is not compared.
            let live = rows
                .iter()
                .filter(|row| !row.worktree.is_main)
                .map(|row| wt_core::worktree_target_key(&row.worktree.target))
                .collect::<HashSet<_>>();
            let mut facts = facts.as_ref().clone();
            facts.retain(|key, _| live.contains(key));
            let now_ms = wt_app_core::feeds::epoch_ms();
            let next = lane
                .compare(&context, &facts, state, now_ms, &cancellation)
                .await;
            if cancellation.is_cancelled() {
                break;
            }
            if published.as_ref() != Some(&next) {
                publisher.publish_live_with_state(next.clone(), observed, SourceState::Ready);
                published = Some(next);
            }
        }
    });
    source.view()
}

/// Name on each row the live rows it will conflict with.
pub fn overlay(
    scope: &TaskScope,
    board: SourceHandle<Board>,
    conflicts: SourceHandle<PairConflicts>,
) -> SourceHandle<Board> {
    let (source, mut publisher) = derived_channel(scope, "pair-conflict-board");
    let cancellation = scope.token();
    scope.spawn(async move {
        let mut board_updates = board.subscribe();
        let mut conflict_updates = conflicts.subscribe();
        board_updates.mark_changed();
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    board.forward(&publisher.take_demand());
                    continue;
                }
                changed = board_updates.changed() => if changed.is_err() { break; },
                changed = conflict_updates.changed() => if changed.is_err() { break; },
            }
            let base = board_updates.borrow_and_update().clone();
            let conflicts = conflict_updates.borrow_and_update().clone();
            publisher.publish_if_changed(compose(base, &conflicts));
        }
    });
    source
}

fn compose(
    base: SourceSnapshot<Board>,
    conflicts: &SourceSnapshot<PairConflicts>,
) -> SourceSnapshot<Board> {
    let (Some(board), Some(found)) = (base.data(), conflicts.data()) else {
        return base;
    };
    let restored = conflicts.is_restored();
    let views = views(board, found, restored);
    if views.is_empty() {
        return base;
    }
    let mut board = board.as_ref().clone();
    for (index, view) in views {
        board.rows[index].pair_conflicts = view;
    }
    let next = base.with_data(Some(Arc::new(board)));
    // The first pass after a start comes seconds after the rows' own facts.
    // What was restored until then holds for the exact commits it is shown
    // on, so it does not make those facts look restored too.
    if restored {
        next
    } else {
        next.with_input(conflicts)
    }
}

/// Each row's conflicts, by its place on the board. A pair keeps showing
/// while a new commit on either side is compared, so it does not blink at
/// every commit; it goes at once when a side leaves the branch it was
/// compared on, lands, or is being removed or rebased. One `restored` from
/// before a restart shows only on the commits it was found on.
fn views(
    board: &Board,
    conflicts: &PairConflicts,
    restored: bool,
) -> Vec<(usize, Vec<PairConflictView>)> {
    let shown = board
        .rows
        .iter()
        .filter(|row| {
            row.removal.is_none()
                && row.git.landed_on.is_none()
                && !row.git.rebasing
                && !row.is_main
        })
        .map(|row| (row.key.as_str(), row))
        .collect::<HashMap<_, _>>();
    let current = |side: &Side| {
        shown.get(side.key.as_str()).filter(|row| {
            row.branch == side.branch
                && (!restored || row.git.head_sha.as_ref() == Some(&side.head))
        })
    };
    board
        .rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let mut views = conflicts
                .partners(&row.key)
                .filter(|(own, _, _)| current(own).is_some())
                .filter_map(|(_, other, pair)| {
                    let other = current(other)?;
                    Some(PairConflictView {
                        slug: other.slug.clone(),
                        id: other.id,
                        files: pair.files.clone(),
                        file_count: pair.file_count,
                    })
                })
                .collect::<Vec<_>>();
            views.sort_by(|one, two| one.slug.cmp(&two.slug));
            (!views.is_empty()).then_some((index, views))
        })
        .collect()
}

#[cfg(test)]
#[path = "pair_conflicts_tests.rs"]
mod tests;
