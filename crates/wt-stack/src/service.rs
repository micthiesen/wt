use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use wt_github::{GithubClient, GithubError};
use wt_platform::{
    lock::{FileLock, LockError},
    process::{ProcessError, ProcessRunner},
};
use wt_store::{RepositoryIdentity, Store, StoreError};
use wt_vcs::{GitRepository, RepositoryError};

use crate::{
    backup::{PruneBackupsResult, prune_backups},
    chain::{RestackChain, resolve_chain},
    git::{git_sha, is_ancestor},
    replay::{ReplayContext, replay_chain},
};

#[derive(Clone, Debug)]
pub struct StateConfig {
    pub path: PathBuf,
    pub identity: RepositoryIdentity,
}

#[derive(Clone, Debug)]
pub struct StackConfig {
    pub main_clone: PathBuf,
    pub lock_dir: PathBuf,
    pub trunk_branch: String,
    pub fetch_options: wt_vcs::FetchOriginOptions,
    pub state: StateConfig,
}

#[derive(Clone, Debug, Default)]
pub struct RestackOptions {
    pub onto: Option<String>,
    /// Checked under the stack's locks, after the chain is resolved and
    /// before anything is fetched or rewritten.
    pub guard: Option<RestackGuard>,
}

/// What a guard holds for the length of the restack.
pub type GuardHolds = Vec<Box<dyn Send>>;

/// The future a [`RestackGuard`] returns.
pub type GuardCheck =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<GuardHolds, String>> + Send>>;

/// A check a caller runs under the stack's locks: it receives the slugs of
/// the locked chain and refuses the restack with a reason, or returns what
/// it must keep held (other locks) until the restack ends.
#[derive(Clone)]
pub struct RestackGuard(pub std::sync::Arc<dyn Fn(Vec<String>) -> GuardCheck + Send + Sync>);

impl std::fmt::Debug for RestackGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RestackGuard")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestackOutcome {
    Complete {
        replayed: usize,
        total: usize,
    },
    Conflict {
        branch: String,
        backup_ref: String,
        error: String,
    },
    Refused {
        error: String,
    },
    /// The engine stopped before it could finish, in a state a person or
    /// the worktree's agent must settle: uncommitted changes, a rebase left
    /// mid-way, no fork point it can find, or a push origin refused.
    Stuck {
        /// Where it stopped.
        branch: String,
        /// Other members found in the same state (uncommitted changes are
        /// looked for in every member before anything is rewritten).
        others: Vec<String>,
        reason: StuckReason,
        error: String,
        /// Members replayed (rewritten) before the stop.
        replayed: usize,
    },
}

/// Why a restack stopped where it did (see [`RestackOutcome::Stuck`]). A
/// refusal that protects another writer (a held lock, a changed stack, a
/// stale fetch, landed work) is never one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StuckReason {
    Dirty,
    MidRebase,
    NoAnchor,
    /// Origin refused the push for a reason of its own (permissions, a
    /// hook, the network); nothing on origin was someone else's.
    Push,
    /// Origin could not be shown to hold only this checkout's work: it has
    /// commits this checkout never had, it moved since the fetch, it could
    /// not be asked, or git could not report how the push ended. Nothing
    /// there was overwritten by this restack.
    OriginMoved,
}

impl StuckReason {
    /// What was found, as a handoff note says it.
    pub fn found(self) -> &'static str {
        match self {
            Self::Dirty => "it has uncommitted or untracked changes",
            Self::MidRebase => "a rebase was left mid-way in it",
            Self::NoAnchor => "wt could not find where the branch forks from its base",
            Self::Push => "the branch could not be pushed",
            Self::OriginMoved => {
                "origin could not be shown to hold only this checkout's work on this branch"
            }
        }
    }

    /// How the stop reads on its row and in the attention feed.
    pub fn label(self) -> &'static str {
        match self {
            Self::Dirty => "stopped on uncommitted changes",
            Self::MidRebase => "stopped on a rebase left mid-way",
            Self::NoAnchor => "stopped: no fork point found",
            Self::Push => "stopped on a refused push",
            Self::OriginMoved => "kept: origin has work this checkout lacks",
        }
    }

    /// Whether the worktree's agent may be handed this to settle. Commits
    /// someone else pushed are theirs to reconcile with, not an agent's to
    /// push over, so that stop is only reported.
    pub fn hand_off(self) -> bool {
        self != Self::OriginMoved
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StackEvent {
    Log(String),
    Attention(String),
}

#[derive(Debug, Error)]
pub enum StackError {
    #[error("invalid stack operation: {0}")]
    Invalid(String),
    #[error("Git operation failed: {0}")]
    Process(#[from] ProcessError),
    #[error("worktree inventory failed: {0}")]
    Repository(#[from] RepositoryError),
    #[error("wt state operation failed: {0}")]
    Store(#[from] StoreError),
    #[error("GitHub operation failed: {0}")]
    Github(#[from] GithubError),
    #[error("operation lock failed: {0}")]
    Lock(#[from] LockError),
    #[error("blocking store operation failed: {0}")]
    Join(String),
    #[error("stack operation cancelled")]
    Cancelled,
    #[error("another wt operation is already running on this stack's worktrees")]
    Busy,
}

#[derive(Clone)]
pub struct StackService {
    config: StackConfig,
    repository: GitRepository,
    processes: ProcessRunner,
    github: GithubClient,
}

impl StackService {
    pub fn new(
        config: StackConfig,
        repository: GitRepository,
        processes: ProcessRunner,
        github: GithubClient,
    ) -> Self {
        Self {
            config,
            repository,
            processes,
            github,
        }
    }

    /// Check whether a restack could acquire every lifecycle lock for the
    /// currently resolved chain without waiting. This is advisory: `restack`
    /// resolves and acquires the chain again before doing any work.
    pub async fn is_busy(
        &self,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, StackError> {
        if cancellation.is_cancelled() {
            return Err(StackError::Cancelled);
        }
        let Some(chain) = self
            .resolve_chain(branch, &self.config.trunk_branch, cancellation)
            .await?
        else {
            return Ok(false);
        };
        let mut slugs = chain
            .steps
            .iter()
            .map(|step| step.slug.clone())
            .collect::<Vec<_>>();
        slugs.sort();
        slugs.dedup();
        let mut locks = Vec::with_capacity(slugs.len());
        for slug in slugs {
            match FileLock::try_acquire(&self.config.lock_dir, &slug, "restack").await? {
                Some(lock) => locks.push(lock),
                None => return Ok(true),
            }
        }
        drop(locks);
        Ok(false)
    }

    pub async fn restack(
        &self,
        branch: &str,
        options: RestackOptions,
        cancellation: &CancellationToken,
        on_event: &mut (dyn FnMut(StackEvent) + Send),
    ) -> Result<RestackOutcome, StackError> {
        let result = self
            .restack_inner(branch, options, cancellation, on_event)
            .await;
        if cancellation.is_cancelled() {
            Err(StackError::Cancelled)
        } else {
            result
        }
    }

    async fn restack_inner(
        &self,
        branch: &str,
        options: RestackOptions,
        cancellation: &CancellationToken,
        on_event: &mut (dyn FnMut(StackEvent) + Send),
    ) -> Result<RestackOutcome, StackError> {
        let stack_trunk = self.config.trunk_branch.clone();
        let guard = options.guard.clone();
        let trunk = options.onto.unwrap_or_else(|| stack_trunk.clone());
        let Some(_) = self
            .resolve_chain(branch, &stack_trunk, cancellation)
            .await?
        else {
            return Ok(RestackOutcome::Refused {
                error: format!("{branch} has no live worktree to restack"),
            });
        };
        let Some((chain, _locks)) = self.lock_chain(branch, &stack_trunk, cancellation).await?
        else {
            return Ok(RestackOutcome::Refused {
                error: format!("{branch} has no live worktree to restack"),
            });
        };
        let locked_slugs = chain
            .steps
            .iter()
            .map(|step| step.slug.as_str())
            .collect::<BTreeSet<_>>();
        let _holds = match &guard {
            Some(guard) => {
                match (guard.0)(locked_slugs.iter().map(|s| (*s).to_owned()).collect()).await {
                    Ok(holds) => holds,
                    Err(error) => return Ok(RestackOutcome::Refused { error }),
                }
            }
            None => Vec::new(),
        };
        match self
            .repository
            .fetch_origin(self.config.fetch_options.clone(), cancellation)
            .await
        {
            Ok(report) => {
                for warning in report.warnings {
                    on_event(StackEvent::Log(warning));
                }
            }
            Err(error) => {
                return Ok(RestackOutcome::Refused {
                    error: format!("{error}; refusing to restack onto possibly stale refs"),
                });
            }
        }
        let landed = match self
            .reconcile_locked(&chain, &trunk, cancellation, on_event)
            .await?
        {
            Ok(landed) => landed,
            Err(error) => return Ok(RestackOutcome::Refused { error }),
        };
        let mut landed = landed;
        let queued = self
            .settled_members(&chain, &mut landed, cancellation, on_event)
            .await?;
        let mut candidates = chain
            .steps
            .iter()
            .filter(|step| !landed.contains(&step.branch))
            .map(|step| step.branch.clone())
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Ok(RestackOutcome::Refused {
                error: format!("every member of {branch} has landed; clean them first"),
            });
        }

        let mut replayed_roots = BTreeSet::new();
        let mut moved_count = 0;
        let mut total = 0;
        for candidate in candidates.drain(..) {
            let Some(mut candidate_chain) = self
                .resolve_chain(&candidate, &stack_trunk, cancellation)
                .await?
            else {
                continue;
            };
            if !replayed_roots.insert(candidate_chain.root.clone()) {
                continue;
            }
            if candidate_chain
                .steps
                .iter()
                .any(|step| !locked_slugs.contains(step.slug.as_str()))
            {
                return Ok(RestackOutcome::Refused {
                    error: "stack membership changed during restack; retry after refreshing".into(),
                });
            }
            // A landed member can still sit in a surviving ancestor's layout
            // (it merged into a non-trunk parent). Replaying it would re-apply
            // its merged commits and force-push, resurrecting the branch.
            // A queued member cannot be pushed at all: GitHub rejects any
            // update of a branch in the merge queue, after the local branch
            // was already rewritten.
            candidate_chain
                .steps
                .retain(|step| !landed.contains(&step.branch) && !queued.contains(&step.branch));
            let result = replay_chain(
                &ReplayContext {
                    service: self,
                    config: &self.config,
                    runner: &self.processes,
                    github: &self.github,
                },
                &candidate_chain,
                &trunk,
                cancellation,
                on_event,
            )
            .await?;
            total += result.total;
            moved_count += result.replayed;
            if let Some(conflict) = result.conflict {
                return Ok(RestackOutcome::Conflict {
                    branch: conflict.branch,
                    backup_ref: conflict.backup_ref,
                    error: conflict.error,
                });
            }
            if let Some(error) = result.error {
                return Ok(match result.stuck {
                    Some((mut branches, reason)) if !branches.is_empty() => {
                        let branch = branches.remove(0);
                        RestackOutcome::Stuck {
                            branch,
                            others: branches,
                            reason,
                            error,
                            replayed: moved_count,
                        }
                    }
                    _ => RestackOutcome::Refused { error },
                });
            }
        }
        if replayed_roots.is_empty() {
            return Ok(RestackOutcome::Refused {
                error: format!("{branch} has no live worktree to restack"),
            });
        }
        Ok(RestackOutcome::Complete {
            replayed: moved_count,
            total,
        })
    }

    pub async fn prune_backups(
        &self,
        older_than_days: u64,
        cancellation: &CancellationToken,
        on_event: &mut (dyn FnMut(StackEvent) + Send),
    ) -> Result<PruneBackupsResult, StackError> {
        prune_backups(
            &self.config,
            &self.repository,
            &self.processes,
            older_than_days,
            cancellation,
            on_event,
        )
        .await
    }

    async fn resolve_chain(
        &self,
        branch: &str,
        trunk: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<RestackChain>, StackError> {
        let rows = self.repository.inventory(cancellation).await?;
        let state = self.read_state().await?;
        Ok(resolve_chain(branch, trunk, &rows, &state))
    }

    async fn lock_chain(
        &self,
        branch: &str,
        trunk: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<(RestackChain, Vec<FileLock>)>, StackError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut attempt: u32 = 0;
        loop {
            if cancellation.is_cancelled() {
                return Err(StackError::Cancelled);
            }
            let Some(probe) = self.resolve_chain(branch, trunk, cancellation).await? else {
                return Ok(None);
            };
            let mut slugs = probe
                .steps
                .iter()
                .map(|step| step.slug.clone())
                .collect::<Vec<_>>();
            slugs.sort();
            slugs.dedup();
            let mut locks = Vec::with_capacity(slugs.len());
            let mut contended = false;
            for slug in &slugs {
                match FileLock::try_acquire(&self.config.lock_dir, slug, "restack").await? {
                    Some(lock) => locks.push(lock),
                    None => {
                        contended = true;
                        break;
                    }
                }
            }
            if !contended {
                let Some(current) = self.resolve_chain(branch, trunk, cancellation).await? else {
                    return Ok(None);
                };
                let locked = slugs.iter().map(String::as_str).collect::<BTreeSet<_>>();
                if current
                    .steps
                    .iter()
                    .all(|step| locked.contains(step.slug.as_str()))
                {
                    return Ok(Some((current, locks)));
                }
            }
            drop(locks);
            if tokio::time::Instant::now() >= deadline {
                return Err(StackError::Busy);
            }
            attempt += 1;
            let delay = Duration::from_millis(250 * u64::from(attempt) + jitter_ms(attempt));
            tokio::select! {
                _ = cancellation.cancelled() => return Err(StackError::Cancelled),
                _ = tokio::time::sleep(delay.min(deadline - tokio::time::Instant::now())) => {}
            }
        }
    }

    async fn read_state(&self) -> Result<Value, StackError> {
        let path = self.config.state.path.clone();
        let identity = self.config.state.identity.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = Store::open(path, identity)?;
            store.read_wt_state()
        })
        .await
        .map_err(|error| StackError::Join(error.to_string()))?
        .map_err(Into::into)
    }

    pub(crate) async fn advance_anchor(
        &self,
        slug: &str,
        expected_parent: &str,
        sha: &str,
    ) -> Result<bool, StackError> {
        let path = self.config.state.path.clone();
        let identity = self.config.state.identity.clone();
        let slug = slug.to_owned();
        let expected_parent = expected_parent.to_owned();
        let sha = sha.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut store = Store::open(path, identity)?;
            store.advance_base_anchor(&slug, &expected_parent, &sha)
        })
        .await
        .map_err(|error| StackError::Join(error.to_string()))?
        .map_err(Into::into)
    }

    /// Reparent members whose parent landed. The outer error is an operation
    /// failure; the inner one refuses the restack before any rewrite.
    async fn reconcile_locked(
        &self,
        chain: &RestackChain,
        trunk: &str,
        cancellation: &CancellationToken,
        on_event: &mut (dyn FnMut(StackEvent) + Send),
    ) -> Result<Result<BTreeSet<String>, String>, StackError> {
        let in_chain = chain
            .steps
            .iter()
            .map(|step| (step.branch.clone(), step.clone()))
            .collect::<BTreeMap<_, _>>();
        let parents = chain
            .steps
            .iter()
            .filter_map(|step| step.parent_branch.clone())
            .collect::<BTreeSet<_>>();
        let mut landed = BTreeSet::new();
        for parent in parents {
            let live = self.github.view_pr(&parent, cancellation).await?;
            if let Some(pr) = live.as_ref().filter(|pr| pr.state == "MERGED") {
                // A merged PR proves only the head it merged. A reused branch
                // name or commits added after the merge must neither be dropped
                // by reparenting nor resurrected by replaying the parent.
                let parent_path = in_chain
                    .get(&parent)
                    .map_or(self.config.main_clone.as_path(), |step| {
                        std::path::Path::new(&step.worktree_path)
                    });
                if !self
                    .merged_head_covers_branch(parent_path, &parent, &pr.head_ref_oid, cancellation)
                    .await?
                {
                    return Ok(Err(format!(
                        "parent {parent}'s PR #{} merged, but {parent} has commits beyond the merged head; reconcile it before restacking",
                        pr.number
                    )));
                }
                on_event(StackEvent::Log(format!(
                    "parent {parent} merged (#{})",
                    pr.number
                )));
                landed.insert(parent);
                continue;
            }
            if live.is_some() || in_chain.contains_key(&parent) {
                continue;
            }
            if !self.branch_exists(&parent, cancellation).await? {
                on_event(StackEvent::Log(format!("parent {parent} is gone")));
                landed.insert(parent);
            }
        }
        if landed.is_empty() {
            return Ok(Ok(landed));
        }
        for step in &chain.steps {
            let Some(parent) = step.parent_branch.as_deref() else {
                continue;
            };
            if !landed.contains(parent) || landed.contains(&step.branch) {
                continue;
            }
            let mut candidate = Some(parent.to_owned());
            while candidate
                .as_ref()
                .is_some_and(|value| landed.contains(value))
            {
                candidate = candidate
                    .as_deref()
                    .and_then(|value| in_chain.get(value))
                    .and_then(|ancestor| ancestor.parent_branch.clone());
            }
            let new_parent = candidate.unwrap_or_else(|| trunk.to_owned());
            self.set_base(&step.slug, &new_parent, step.base_sha.as_deref())
                .await?;
            on_event(StackEvent::Log(format!(
                "reparented {} onto {new_parent}",
                step.branch
            )));
        }
        Ok(Ok(landed))
    }

    /// Members whose pull request has settled their branch: one that merged
    /// (added to `landed`, as [`Self::reconcile_locked`] does for parents)
    /// and, returned, those in the merge queue. Neither is replayed; what is
    /// stacked on a queued member replays onto its tip as it stands.
    async fn settled_members(
        &self,
        chain: &RestackChain,
        landed: &mut BTreeSet<String>,
        cancellation: &CancellationToken,
        on_event: &mut (dyn FnMut(StackEvent) + Send),
    ) -> Result<BTreeSet<String>, StackError> {
        let mut open = BTreeMap::new();
        for step in &chain.steps {
            if landed.contains(&step.branch) {
                continue;
            }
            let Some(pr) = self.github.view_pr(&step.branch, cancellation).await? else {
                continue;
            };
            if pr.state == "OPEN" {
                if !pr.id.is_empty() {
                    open.insert(pr.id, (step.branch.clone(), pr.number));
                }
            } else if pr.state == "MERGED"
                && self
                    .merged_head_covers_branch(
                        std::path::Path::new(&step.worktree_path),
                        &step.branch,
                        &pr.head_ref_oid,
                        cancellation,
                    )
                    .await?
            {
                on_event(StackEvent::Log(format!(
                    "{} merged (#{}); not replayed",
                    step.branch, pr.number
                )));
                landed.insert(step.branch.clone());
            }
        }
        let ids = open.keys().cloned().collect::<Vec<_>>();
        let mut queued = BTreeSet::new();
        for id in self.github.queued_pull_requests(&ids, cancellation).await? {
            if let Some((branch, number)) = open.remove(&id) {
                on_event(StackEvent::Log(format!(
                    "{branch} is in the merge queue (#{number}); left as it is"
                )));
                queued.insert(branch);
            }
        }
        Ok(queued)
    }

    /// Whether a merged PR head contains the branch's current tip. A branch
    /// gone everywhere has nothing left to lose; an unknown head proves nothing.
    async fn merged_head_covers_branch(
        &self,
        cwd: &std::path::Path,
        branch: &str,
        merged_head: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, StackError> {
        let mut tip = None;
        for (repository, reference) in [
            (cwd, format!("refs/heads/{branch}")),
            (cwd, format!("refs/remotes/origin/{branch}")),
            (
                self.config.main_clone.as_path(),
                format!("refs/remotes/origin/{branch}"),
            ),
        ] {
            tip = git_sha(&self.processes, repository, &reference, cancellation).await?;
            if tip.is_some() {
                break;
            }
        }
        let Some(tip) = tip else {
            return Ok(true);
        };
        if merged_head.is_empty() {
            return Ok(false);
        }
        is_ancestor(&self.processes, cwd, &tip, merged_head, cancellation).await
    }

    async fn set_base(
        &self,
        slug: &str,
        parent: &str,
        anchor: Option<&str>,
    ) -> Result<(), StackError> {
        let path = self.config.state.path.clone();
        let identity = self.config.state.identity.clone();
        let slug = slug.to_owned();
        let parent = parent.to_owned();
        let anchor = anchor.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let mut store = Store::open(path, identity)?;
            store.set_slug_base(&slug, Some((&parent, anchor.as_deref())))
        })
        .await
        .map_err(|error| StackError::Join(error.to_string()))??;
        Ok(())
    }

    async fn branch_exists(
        &self,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, StackError> {
        for reference in wt_vcs::stack_parent_refs(branch) {
            if git_sha(
                &self.processes,
                &self.config.main_clone,
                &reference,
                cancellation,
            )
            .await?
            .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn jitter_ms(attempt: u32) -> u64 {
    u64::from((attempt.wrapping_mul(73)) % 251)
}
