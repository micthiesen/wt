use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{collections::BTreeSet, future::Future, pin::Pin, sync::Arc};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use wt_config::{BackendKind, Config};
use wt_core::{WorktreeTarget, configured_base, local_worktree_target, logical_base_branch};
use wt_platform::{
    lock::{FileLock, LockError},
    process::{CommandSpec, ProcessError, ProcessRunner, ProcessStream},
};
use wt_store::{RemovedWorktree, RepositoryIdentity, Store, StoreError};
use wt_vcs::{GitRepository, WorktreeRecord};

use crate::removal_trace::{RemovalPhase, timed};

/// Refusal when the removal shown to the user is no longer the current one.
/// Callers match it to report a stale request rather than a failure.
pub const REMOVED_CHANGED: &str = "removed worktree changed after the history view was rendered";
const PROCESS_TIMEOUT: Duration = Duration::from_secs(60);
/// `git worktree add` writes a whole checkout, and several creations at
/// once on a large repository each take minutes of disk time.
const WORKTREE_ADD_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const PROCESS_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
/// How old a completed origin fetch may be for a creation to resolve its refs
/// from it instead of fetching again. The events daemon and the board fetch
/// on every push they hear of, and a creation queued behind another used to
/// repeat the fetch that one had just made. Within the window a push to
/// origin is not seen yet, so a new branch forks from a base at most this
/// stale. What must not be stale is fetched for after all: a base that does
/// not resolve, a branch origin already has, and a review's pinned head.
const CREATE_FETCH_REUSE: Duration = Duration::from_secs(30);
/// Bounded retries of `rm` on an already-verified quarantine. Only
/// `Directory not empty` (entries created mid-deletion) is retried.
const QUARANTINE_DELETE_ATTEMPTS: u32 = 4;

#[derive(Clone, Debug)]
pub struct StoreLocation {
    pub path: PathBuf,
    pub identity: RepositoryIdentity,
}

#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub main_clone: PathBuf,
    pub worktree_root: PathBuf,
    pub lock_dir: PathBuf,
    pub state: StoreLocation,
    pub branch_prefix: String,
    pub base_branch: String,
    pub keep_fresh: Vec<String>,
    /// The promotion branch (`[branch] production`), when one is set.
    pub production_branch: Option<String>,
    pub branch_id_pattern: String,
    pub slug_max_len: usize,
    pub backend: BackendKind,
    pub copy_files: Vec<String>,
    pub copy_globs: Vec<String>,
    pub install_command: Option<String>,
    pub destroy_command: Option<String>,
    pub reserved_slugs: BTreeSet<String>,
    pub rift_binary: OsString,
    pub shell: OsString,
}

impl ServiceConfig {
    pub fn from_config(config: &Config) -> Self {
        Self {
            main_clone: config.paths.main_clone.clone(),
            worktree_root: config.paths.worktree_root.clone(),
            lock_dir: config.paths.lock_dir.clone(),
            state: StoreLocation {
                path: config.paths.state_db.clone(),
                identity: RepositoryIdentity::new(
                    config.repo_id.clone(),
                    config.repo_path.to_string_lossy(),
                ),
            },
            branch_prefix: config.branch.prefix.clone(),
            base_branch: config.branch.base.clone(),
            keep_fresh: config.branch.keep_fresh.clone(),
            production_branch: config.branch.production.clone(),
            branch_id_pattern: config.branch.id_pattern.clone(),
            slug_max_len: config.branch.slug_max_len.max(1.0) as usize,
            backend: config.backend.kind,
            copy_files: config.lifecycle.env_files_to_copy.clone(),
            copy_globs: config.lifecycle.copy_globs.clone(),
            install_command: config.lifecycle.install_command.clone(),
            destroy_command: config.lifecycle.destroy_command.clone(),
            reserved_slugs: ["wt", "main", "dotfiles", "manager"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rift_binary: "rift".into(),
            shell: std::env::var_os("SHELL")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "bash".into()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CreateOptions {
    pub base: Option<String>,
    /// Fetch origin before resolving a default base. False for isolated fixtures
    /// and callers that already refreshed repository refs.
    pub fetch_origin: bool,
    pub run_install: bool,
}

impl Default for CreateOptions {
    fn default() -> Self {
        Self {
            base: None,
            fetch_origin: true,
            run_install: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateResult {
    pub target: WorktreeTarget,
    pub is_main: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RemoveOptions {
    pub force: bool,
    pub delete_branch: bool,
    pub landed: bool,
    /// Caller snapshot captured while the row was visible. Its display data is
    /// persisted at the removal commit point after identity is revalidated.
    pub removed_snapshot: Option<RemovedWorktree>,
    /// Cleanup, not a removal a person asked for: refuse unless the idle
    /// agent check passes under the remove lock (`with_idle_agent_check`).
    pub require_idle_agents: bool,
}

/// Bounded snapshot of the exact checkout that was shown in a destructive
/// confirmation. It is checked again under the per-slug remove lock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovalRevision {
    pub key: String,
    pub path: String,
    pub branch: String,
    pub head: String,
    pub digest: String,
    pub hazards: Vec<String>,
    /// A local-ancestry landing claim must survive delayed/background execution.
    /// The worker rechecks this exact advertised base before destructive work.
    #[serde(default)]
    pub published_base: Option<Box<(String, String)>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveResult {
    pub removed: bool,
    pub deleted_branch: bool,
    /// Why the branch the checkout was on was kept although its deletion was
    /// asked for, as a whole line (`kept branch main: ...`).
    pub kept_branch: Option<String>,
    pub warnings: Vec<String>,
}

/// A checkout that a finished removal moved aside and has not deleted yet.
/// The removal itself is complete: nothing still refers to this directory.
/// Dropping it undeleted leaves the directory to
/// [`LifecycleService::sweep_abandoned_quarantines`].
#[derive(Debug)]
pub struct QuarantinedCheckout {
    original: PathBuf,
    quarantine: PathBuf,
    /// Advisory lock on the directory itself, taken before the rename and
    /// held until this process drops it or exits. It is how the sweep tells
    /// a quarantine whose deletion is still coming from an abandoned one.
    _owner: Option<std::fs::File>,
}

impl QuarantinedCheckout {
    pub fn path(&self) -> &Path {
        &self.quarantine
    }
}

#[derive(Clone, Debug)]
pub struct CleanupCandidate {
    pub target: WorktreeTarget,
    /// Set only after an authoritative PR/merge-state read confirms the branch
    /// landed. The cleanup operation still rechecks dirt and obligations.
    pub landed: bool,
}

#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error("invalid lifecycle request: {0}")]
    Invalid(String),
    #[error("refusing lifecycle operation: {0}")]
    Refused(String),
    /// The checkout changed while its removal evidence was read: active
    /// work, not a broken checkout. Callers may retry later.
    #[error("refusing lifecycle operation: {0}")]
    CheckoutChanging(String),
    /// A cleanup found the worktree's agent not idle, or could not tell,
    /// under its lock. Nothing was removed; callers may retry later.
    #[error("refusing lifecycle operation: {0}")]
    AgentNotIdle(String),
    #[error("{operation} at {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{operation} in {path}: {source}")]
    Process {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: ProcessError,
    },
    #[error(
        "removal did not finish for {path}; files may already be missing; inspect the remaining checkout before retrying: {source}"
    )]
    IncompleteRemoval {
        path: PathBuf,
        #[source]
        source: ProcessError,
    },
    #[error("Git repository inventory: {0}")]
    Repository(#[from] wt_vcs::RepositoryError),
    #[error("durable wt state: {0}")]
    Store(#[from] StoreError),
    #[error("operation lock: {0}")]
    Lock(#[from] LockError),
    #[error("stop development server before removal: {0}")]
    Dev(#[from] wt_dev::DevServerError),
    #[error("background blocking task failed: {0}")]
    Join(String),
    #[error("lifecycle operation cancelled")]
    Cancelled,
    #[error("creation failed: {primary}; rollback also failed: {rollback}")]
    Rollback { primary: String, rollback: String },
}

#[derive(Clone)]
pub struct LifecycleService {
    config: ServiceConfig,
    repository: GitRepository,
    runner: ProcessRunner,
    id_pattern: Option<Regex>,
    dev: Option<wt_dev::DevServerService>,
    before_remove: Option<BeforeRemoveHook>,
    idle_agent_check: Option<IdleAgentCheck>,
    deferred_maintenance: Option<Arc<dyn Fn() + Send + Sync>>,
    resolved_rift: Arc<tokio::sync::OnceCell<OsString>>,
}

type BeforeRemoveHook = Arc<
    dyn Fn(WorktreeTarget, CancellationToken) -> Pin<Box<dyn Future<Output = Vec<String>> + Send>>
        + Send
        + Sync,
>;

/// What an idle agent check holds until the removal ends, or why the
/// worktree is kept.
pub type IdleAgentHold = Result<Box<dyn Send>, String>;

type IdleAgentCheck = Arc<
    dyn Fn(WorktreeTarget, CancellationToken) -> Pin<Box<dyn Future<Output = IdleAgentHold> + Send>>
        + Send
        + Sync,
>;

#[derive(Default)]
struct CreateProgress {
    checkout_created: bool,
    checkout_attempted: bool,
    /// Nothing was at the target path just before `git worktree add` ran,
    /// so whatever is there after a failed add is what that add left.
    path_was_absent: bool,
    branch_created: bool,
    prior_state: Option<PriorSlugState>,
}

/// What a slug's record held before a create cleared it. A create that fails
/// puts this back, and a restore of the same branch keeps the fork base and
/// an owed post-merge check, so neither a failed attempt nor a restore drops
/// the stack anchor or an obligation.
struct PriorSlugState {
    entry: Option<Value>,
    base: Option<(String, Option<String>)>,
    removed: Option<RemovedWorktree>,
}

struct ReviewHead {
    number: u64,
    expected: String,
}

/// A dependency install that holds its install slot and may run.
pub struct PreparedInstall {
    /// The package manager's command, with its directory and time limit.
    pub spec: CommandSpec,
    _slot: crate::slots::Slot,
    phase: crate::creation_trace::CreationPhase,
}

impl PreparedInstall {
    /// Record how the install ended, for a caller that ran the command
    /// itself. `None` is an install that was killed or never started.
    pub fn finished(self, exit_code: Option<i32>) {
        self.phase.exit(exit_code);
    }
}

/// What the starter of a durable removal needs from its worker: the moment
/// the worker holds the worktree's lifecycle lock.
pub struct RemovalHandover {
    /// How long the worker waits for that lock before it refuses the
    /// removal, having changed nothing.
    pub lock_wait: Duration,
    /// Runs once the lock is held and before anything is checked or removed.
    pub locked: Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>,
}

/// A finished creation, and whether it made the origin fetch whose ref
/// maintenance it therefore owes.
struct Created {
    result: CreateResult,
    owes_maintenance: bool,
}

impl LifecycleService {
    pub fn new(config: ServiceConfig, repository: GitRepository, runner: ProcessRunner) -> Self {
        let id_pattern = regex::RegexBuilder::new(&config.branch_id_pattern)
            .case_insensitive(true)
            .build()
            .ok();
        Self {
            config,
            repository,
            runner,
            id_pattern,
            dev: None,
            before_remove: None,
            idle_agent_check: None,
            deferred_maintenance: None,
            resolved_rift: Arc::new(tokio::sync::OnceCell::new()),
        }
    }

    pub fn with_dev_server(mut self, dev: wt_dev::DevServerService) -> Self {
        self.dev = Some(dev);
        self
    }

    /// Install the check a removal with `require_idle_agents` makes under
    /// the slug lock, after the hazard checks and before `before_remove`
    /// stops anything. It lives above this crate because it reads agent
    /// sessions. Its hold is kept until the removal returns; an `Err`
    /// refuses the removal with nothing touched. Without a check such a
    /// removal is refused.
    pub fn with_idle_agent_check<F, Fut>(mut self, check: F) -> Self
    where
        F: Fn(WorktreeTarget, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = IdleAgentHold> + Send + 'static,
    {
        self.idle_agent_check = Some(Arc::new(move |target, cancellation| {
            Box::pin(check(target, cancellation))
        }));
        self
    }

    /// Install app-owned teardown that runs after the slug lock and removal
    /// revision/hazard checks have passed, before project hooks or deletion.
    /// Cleanup failures are retained as warnings; cancellation still aborts.
    pub fn with_before_remove<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(WorktreeTarget, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Vec<String>> + Send + 'static,
    {
        self.before_remove = Some(Arc::new(move |target, cancellation| {
            Box::pin(hook(target, cancellation))
        }));
        self
    }

    /// Hand the ref maintenance a creation owes to work that outlives the
    /// call, so the creation returns as soon as its checkout is usable.
    /// `start` must not block and must start work that neither the caller
    /// returning nor this process exiting interrupts: maintenance can
    /// fast-forward the main clone's checkout and install its dependencies,
    /// and neither is safe to cut short. Without it the creation runs the
    /// maintenance itself before returning.
    pub fn with_deferred_maintenance(mut self, start: impl Fn() + Send + Sync + 'static) -> Self {
        self.deferred_maintenance = Some(Arc::new(start));
        self
    }

    /// The ref maintenance a creation that fetched origin owes: local base
    /// branches, the main clone's checkout and dependencies, Rift trunk
    /// refs. It works on the refs as last fetched and fetches nothing.
    pub async fn maintain_origin(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<wt_vcs::FetchOriginReport, LifecycleError> {
        Ok(self
            .repository
            .maintain_fetched_refs(self.maintenance_options(), cancellation)
            .await?)
    }

    /// The stable inventory key a branch will use under this host's naming
    /// policy. Preparation does not create directories or Git objects.
    pub fn creation_key(&self, branch: &str) -> String {
        wt_core::worktree_ledger_key(&wt_core::WorktreeRef::Local {
            slug: self.dir_slug(branch),
        })
    }

    pub async fn create(
        &self,
        branch: &str,
        options: CreateOptions,
        cancellation: &CancellationToken,
    ) -> Result<CreateResult, LifecycleError> {
        let branch = branch.trim();
        if branch.is_empty() {
            return Err(LifecycleError::Invalid("branch must not be empty".into()));
        }
        let slug = self.dir_slug(branch);
        let lock = self.acquire_lock(&slug, "create", cancellation).await?;
        let created = self
            .create_locked(branch, &slug, options, cancellation)
            .await?;
        drop(lock);
        Ok(self.settle_creation(created, cancellation).await)
    }

    /// Create a worktree from a pinned GitHub pull-request head when the
    /// request's branch is absent from both local and origin branch refs.
    /// The branch lock covers collision checks, fetch, and checkout. The
    /// synthetic fetch ref is never persisted as stack metadata.
    pub async fn create_from_pull_request(
        &self,
        branch: &str,
        pull_number: u64,
        expected_head: &str,
        options: CreateOptions,
        cancellation: &CancellationToken,
    ) -> Result<CreateResult, LifecycleError> {
        let branch = branch.trim();
        if branch.is_empty() {
            return Err(LifecycleError::Invalid("branch must not be empty".into()));
        }
        if !valid_object_id(expected_head) {
            return Err(LifecycleError::Invalid(
                "pull request head must be a full hexadecimal object id".into(),
            ));
        }
        let slug = self.dir_slug(branch);
        let lock = self
            .acquire_lock(&slug, "create review worktree", cancellation)
            .await?;
        let created = self
            .create_locked_inner(
                branch,
                &slug,
                options,
                Some(ReviewHead {
                    number: pull_number,
                    expected: expected_head.to_ascii_lowercase(),
                }),
                cancellation,
            )
            .await?;
        drop(lock);
        Ok(self.settle_creation(created, cancellation).await)
    }

    /// Restore a removed checkout only if the exact removal shown to the user
    /// is still current. The check and create run under the same per-slug lock
    /// used by create/remove, so a newer removal cannot be consumed by a stale
    /// history selection.
    pub async fn create_from_removed(
        &self,
        slug: &str,
        expected_branch: &str,
        expected_removed_at: &str,
        options: CreateOptions,
        cancellation: &CancellationToken,
    ) -> Result<CreateResult, LifecycleError> {
        let lock = self.acquire_lock(slug, "restore", cancellation).await?;
        let expected_slug = slug.to_owned();
        let expected_branch_owned = expected_branch.to_owned();
        let expected_removed_at_owned = expected_removed_at.to_owned();
        let record = self
            .mutate_store(cancellation, move |store| {
                Ok(store.read_removed_worktrees()?.into_iter().find(|entry| {
                    entry.slug == expected_slug
                        && entry.branch == expected_branch_owned
                        && entry.removed_at == expected_removed_at_owned
                }))
            })
            .await?
            .ok_or_else(|| LifecycleError::Refused(REMOVED_CHANGED.into()))?;
        let branch_slug = self.dir_slug(&record.branch);
        if branch_slug != slug {
            return Err(LifecycleError::Refused(format!(
                "removed branch {:?} no longer maps to the recorded slug {slug:?}",
                record.branch
            )));
        }
        match self
            .create_locked(&record.branch, slug, options, cancellation)
            .await
        {
            Ok(created) => {
                drop(lock);
                Ok(self.settle_creation(created, cancellation).await)
            }
            Err(error) => {
                let record_to_restore = record.clone();
                let slug_to_restore = slug.to_owned();
                if let Err(restore_error) = self
                    .mutate_store(&CancellationToken::new(), move |store| {
                        store.restore_removed_worktree_if_absent(
                            &slug_to_restore,
                            &record_to_restore,
                        )?;
                        Ok(())
                    })
                    .await
                {
                    return Err(LifecycleError::Rollback {
                        primary: error.to_string(),
                        rollback: format!("preserve removed-worktree history: {restore_error}"),
                    });
                }
                Err(error)
            }
        }
    }

    /// Finish a creation once its slug lock is released: the worktree is
    /// usable, and nothing that waits on the slug waits on the main clone.
    async fn settle_creation(
        &self,
        created: Created,
        cancellation: &CancellationToken,
    ) -> CreateResult {
        if created.owes_maintenance {
            match &self.deferred_maintenance {
                Some(start) => start(),
                None => {
                    self.maintain_after_checkout(
                        Path::new(&created.result.target.path),
                        cancellation,
                    )
                    .await
                }
            }
        }
        created.result
    }

    async fn create_locked(
        &self,
        branch: &str,
        slug: &str,
        options: CreateOptions,
        cancellation: &CancellationToken,
    ) -> Result<Created, LifecycleError> {
        self.create_locked_inner(branch, slug, options, None, cancellation)
            .await
    }

    async fn create_locked_inner(
        &self,
        branch: &str,
        slug: &str,
        options: CreateOptions,
        review_head: Option<ReviewHead>,
        cancellation: &CancellationToken,
    ) -> Result<Created, LifecycleError> {
        let phase = crate::creation_trace::CreationPhase::new(
            &self.config.worktree_root.join(slug),
            "create-transaction",
        );
        let result = self
            .create_transaction(branch, slug, options, review_head, cancellation)
            .await;
        phase.lifecycle(&result);
        result
    }

    async fn create_transaction(
        &self,
        branch: &str,
        slug: &str,
        options: CreateOptions,
        review_head: Option<ReviewHead>,
        cancellation: &CancellationToken,
    ) -> Result<Created, LifecycleError> {
        if self.config.reserved_slugs.contains(slug) {
            return Err(LifecycleError::Refused(format!(
                "{slug:?} is a reserved worktree/session slug"
            )));
        }
        self.validate_branch(branch, cancellation).await?;
        fs::create_dir_all(&self.config.worktree_root)
            .await
            .map_err(|source| LifecycleError::Io {
                operation: "create worktree root",
                path: self.config.worktree_root.clone(),
                source,
            })?;
        let main = canonicalize(&self.config.main_clone, "resolve main clone").await?;
        let root = canonicalize(&self.config.worktree_root, "resolve worktree root").await?;
        let path = root.join(slug);
        self.ensure_managed_path(&path, &root)?;
        if let Some(other) = session_name_collision(&root, slug) {
            return Err(LifecycleError::Refused(format!(
                "slug {slug:?} would share tmux session names with worktree {other:?}; choose another slug"
            )));
        }
        if fs::try_exists(&path)
            .await
            .map_err(|source| LifecycleError::Io {
                operation: "check target path",
                path: path.clone(),
                source,
            })?
        {
            return Err(LifecycleError::Refused(format!(
                "path already exists: {}",
                path.display()
            )));
        }
        // Whether this creation resolved its refs from another caller's
        // fetch, and whether it made one whose maintenance it now owes.
        let mut reused_fetch = false;
        let mut owes_maintenance = false;
        if options.fetch_origin {
            if self.maintains_before_checkout(options.base.as_deref()) {
                let phase = crate::creation_trace::CreationPhase::new(
                    &path,
                    "fetch-origin-including-maintenance",
                );
                let report = self
                    .repository
                    .fetch_origin(self.maintenance_options(), cancellation)
                    .await
                    .map_err(LifecycleError::from);
                phase.lifecycle(&report);
                let report = report?;
                for warning in report.warnings {
                    tracing::warn!(%warning, "Git ref maintenance before creation");
                }
            } else {
                // A review pins a head GitHub named a moment ago, so it is
                // compared only with refs fetched after the request.
                let reuse = if review_head.is_some() {
                    Duration::ZERO
                } else {
                    CREATE_FETCH_REUSE
                };
                let fetched = self.fetch_refs(&path, reuse, cancellation).await?;
                reused_fetch = fetched == wt_vcs::FetchedRefs::Reused;
                owes_maintenance = !reused_fetch;
            }
        }
        let local_ref = format!("refs/heads/{branch}");
        let remote_ref = format!("refs/remotes/origin/{branch}");
        let local_oid = self.resolve_ref(&main, &local_ref, cancellation).await?;
        let mut remote_oid = self.resolve_ref(&main, &remote_ref, cancellation).await?;
        if reused_fetch && remote_oid.is_some() {
            // The checkout will be of origin's branch itself, so it gets the
            // tip origin has now rather than one up to the window old.
            reused_fetch = false;
            owes_maintenance |= self.fetch_refs(&path, Duration::ZERO, cancellation).await?
                == wt_vcs::FetchedRefs::Fetched;
            remote_oid = self.resolve_ref(&main, &remote_ref, cancellation).await?;
        } else if reused_fetch
            && local_oid.is_none()
            && self.origin_has_branch(&main, branch, cancellation).await?
        {
            // Pushed since the reused fetch. Created from the base instead,
            // this name would diverge from origin's branch, and a later
            // force-push from here would destroy the commits it holds.
            reused_fetch = false;
            owes_maintenance |= self.fetch_refs(&path, Duration::ZERO, cancellation).await?
                == wt_vcs::FetchedRefs::Fetched;
            remote_oid = self.resolve_ref(&main, &remote_ref, cancellation).await?;
            if remote_oid.is_none() {
                return Err(LifecycleError::Refused(format!(
                    "origin has a branch {branch:?} that could not be fetched; nothing was created"
                )));
            }
        }
        let (existing, base_ref, logical_base) = if let Some(review_head) = &review_head {
            for (name, oid) in [("local", &local_oid), ("origin", &remote_oid)] {
                if let Some(oid) = oid
                    && !oid.eq_ignore_ascii_case(&review_head.expected)
                {
                    return Err(LifecycleError::Refused(format!(
                        "review branch {branch:?} already exists on {name} at {oid}, not the reviewed PR head {}; refusing to check out a collision",
                        review_head.expected
                    )));
                }
            }
            if local_oid.is_some() || remote_oid.is_some() {
                (true, None, None)
            } else {
                let pinned_ref = format!("refs/wt/reviews/{}", review_head.number);
                let refspec = format!("+refs/pull/{}/head:{pinned_ref}", review_head.number);
                let fetched_output = self
                    .run_git_raw(
                        &main,
                        ["fetch", "--no-tags", "origin", &refspec],
                        cancellation,
                        "fetch reviewed pull-request head",
                    )
                    .await?;
                if !fetched_output.status.success() {
                    return Err(process_error(
                        "fetch reviewed pull-request head",
                        &main,
                        fetched_output
                            .checked("fetch reviewed pull-request head")
                            .unwrap_err(),
                    ));
                }
                let fetched = self
                    .resolve_ref(&main, &pinned_ref, cancellation)
                    .await?
                    .ok_or_else(|| {
                        LifecycleError::Refused(
                            "GitHub pull-request head fetch produced no pinned commit".into(),
                        )
                    })?;
                if !fetched.eq_ignore_ascii_case(&review_head.expected) {
                    return Err(LifecycleError::Refused(format!(
                        "pull request #{} changed during checkout: expected head {}, fetched {fetched}",
                        review_head.number, review_head.expected
                    )));
                }
                let configured_base = self.config.base_branch.clone();
                let logical_name = configured_base
                    .strip_prefix("origin/")
                    .unwrap_or(&configured_base)
                    .to_owned();
                let logical_ref = if configured_base.starts_with("origin/") {
                    configured_base
                } else {
                    format!("origin/{configured_base}")
                };
                if !self.ref_exists(&main, &logical_ref, cancellation).await? {
                    return Err(LifecycleError::Refused(format!(
                        "configured base {logical_ref:?} is unavailable for the review branch anchor"
                    )));
                }
                (
                    false,
                    Some(review_head.expected.clone()),
                    Some((logical_ref, logical_name)),
                )
            }
        } else {
            let existing = local_oid.is_some() || remote_oid.is_some();
            let base = if existing {
                None
            } else {
                Some(options.base.clone().unwrap_or_else(|| {
                    if self.config.base_branch.starts_with("origin/") {
                        self.config.base_branch.clone()
                    } else {
                        format!("origin/{}", self.config.base_branch)
                    }
                }))
            };
            (existing, base, None)
        };
        let base_source = match (base_ref.as_deref(), review_head.is_some()) {
            (Some(base), false) if !base.starts_with("origin/") => {
                let branch_name = base.strip_prefix("refs/heads/").unwrap_or(base);
                let parent = root.join(self.dir_slug(branch_name));
                fs::try_exists(&parent)
                    .await
                    .ok()
                    .filter(|exists| *exists)
                    .map(|_| parent)
            }
            _ => None,
        };
        if let Some(base) = &base_ref {
            let mut in_main = self.ref_exists(&main, base, cancellation).await?;
            let in_parent = if let Some(source) = &base_source {
                self.ref_exists(source, base, cancellation).await?
            } else {
                false
            };
            if !in_main && !in_parent && reused_fetch {
                // The reused fetch may predate the base: ask origin itself
                // before refusing it.
                owes_maintenance |= self.fetch_refs(&path, Duration::ZERO, cancellation).await?
                    == wt_vcs::FetchedRefs::Fetched;
                in_main = self.ref_exists(&main, base, cancellation).await?;
            }
            if !in_main && !in_parent {
                return Err(LifecycleError::Refused(format!(
                    "base ref {base:?} does not resolve in the main clone or configured parent checkout"
                )));
            }
        }
        let mut progress = CreateProgress::default();
        let created = self
            .create_inner(
                branch,
                slug,
                &path,
                &main,
                base_ref.as_deref(),
                base_source.as_deref(),
                existing,
                logical_base
                    .as_ref()
                    .map(|(reference, name)| (reference.as_str(), name.as_str())),
                &options,
                &mut progress,
                cancellation,
            )
            .await;
        match created {
            Ok(target) => Ok(Created {
                result: CreateResult {
                    target,
                    is_main: false,
                },
                owes_maintenance,
            }),
            Err(primary) => {
                let prior = progress.prior_state.take();
                let rollback = self
                    .rollback_create(&path, &main, branch, progress, &CancellationToken::new())
                    .await;
                let restored = match prior {
                    Some(prior) => {
                        let slug = slug.to_owned();
                        self.mutate_store(&CancellationToken::new(), move |store| {
                            // Nothing was created, so the whole record
                            // returns: title, section and issue too.
                            if let Some(entry) = prior.entry {
                                store.restore_slug_state(&slug, entry)?;
                            }
                            restore_slug_record(store, &slug, None, None, prior.removed)
                        })
                        .await
                    }
                    None => Ok(()),
                };
                match rollback.and(restored) {
                    Ok(()) => Err(primary),
                    Err(rollback) => Err(LifecycleError::Rollback {
                        primary: primary.to_string(),
                        rollback: rollback.to_string(),
                    }),
                }
            }
        }
    }

    /// Whether origin advertises `branch` right now: one round trip for one
    /// ref, where a fetch moves every ref. An origin that cannot be read is
    /// an error, as a failed fetch is: it is no proof the name is free.
    async fn origin_has_branch(
        &self,
        main: &Path,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, LifecycleError> {
        let reference = format!("refs/heads/{branch}");
        let phase = crate::creation_trace::CreationPhase::new(main, "origin-branch-probe");
        let mut spec = git_spec(
            main,
            vec![
                "ls-remote".into(),
                "--exit-code".into(),
                "--refs".into(),
                "origin".into(),
                reference.clone().into(),
            ],
        );
        spec.timeout = PROCESS_TIMEOUT;
        let result = self.runner.bulk().run(spec, cancellation).await;
        phase.process(&result, false);
        let output =
            result.map_err(|source| process_error("ask origin for the branch", main, source))?;
        // `--exit-code` exits 2 when origin answered without the ref.
        match output.status.code() {
            Some(0) => Ok(output.stdout_text().lines().any(|line| {
                line.split_once('\t')
                    .is_some_and(|(_, name)| name == reference)
            })),
            Some(2) => Ok(false),
            _ => Err(process_error(
                "ask origin for the branch",
                main,
                output.checked("git").unwrap_err(),
            )),
        }
    }

    fn maintenance_options(&self) -> wt_vcs::FetchOriginOptions {
        wt_vcs::FetchOriginOptions {
            keep_fresh: self.config.keep_fresh.clone(),
            sync_install: Some(wt_platform::install::InstallPolicy {
                command: self.config.install_command.clone(),
                shell: self.config.shell.clone(),
            }),
            install_lock_dir: Some(self.config.lock_dir.clone()),
        }
    }

    /// Whether the checkout is made from something ref maintenance updates,
    /// so maintenance has to finish first. A Rift clone copies the main
    /// clone, packages included. A base named as the trunk's or a kept-fresh
    /// local branch forks from that branch, which only maintenance advances.
    /// Every other checkout forks from a remote-tracking ref or a stacked
    /// parent, which the fetch alone settles.
    fn maintains_before_checkout(&self, base: Option<&str>) -> bool {
        if self.config.backend == BackendKind::Rift {
            return true;
        }
        let Some(base) = base.filter(|base| !base.starts_with("origin/")) else {
            return false;
        };
        let base = base.strip_prefix("refs/heads/").unwrap_or(base);
        let trunk = &self.config.base_branch;
        base == trunk.strip_prefix("origin/").unwrap_or(trunk)
            || self.config.keep_fresh.iter().any(|kept| kept == base)
    }

    async fn fetch_refs(
        &self,
        path: &Path,
        reuse: Duration,
        cancellation: &CancellationToken,
    ) -> Result<wt_vcs::FetchedRefs, LifecycleError> {
        let phase = crate::creation_trace::CreationPhase::new(path, "fetch-origin");
        let fetched = self
            .repository
            .fetch_origin_refs(reuse, cancellation)
            .await
            .map_err(LifecycleError::from);
        phase.lifecycle(&fetched);
        fetched
    }

    /// The maintenance a creation owes for the fetch it made, run once its
    /// checkout is usable. The worktree exists, so a failure here is logged
    /// like any other fetch's and never fails or rolls back the creation.
    async fn maintain_after_checkout(&self, path: &Path, cancellation: &CancellationToken) {
        let phase = crate::creation_trace::CreationPhase::new(path, "origin-maintenance");
        let report = self.maintain_origin(cancellation).await;
        phase.lifecycle(&report);
        match report {
            Ok(report) => {
                for warning in report.warnings {
                    tracing::warn!(%warning, "Git ref maintenance after creation");
                }
            }
            Err(_) if cancellation.is_cancelled() => {}
            Err(error) => tracing::warn!(%error, "Git ref maintenance after creation failed"),
        }
    }

    // This is the creation transaction context; splitting the immutable paths
    // from the options would obscure which values are held through rollback.
    #[allow(clippy::too_many_arguments)]
    async fn create_inner(
        &self,
        branch: &str,
        slug: &str,
        path: &Path,
        main: &Path,
        base_ref: Option<&str>,
        base_source: Option<&Path>,
        existing: bool,
        logical_base: Option<(&str, &str)>,
        options: &CreateOptions,
        progress: &mut CreateProgress,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeTarget, LifecycleError> {
        // The row is on the board while its checkout is prepared and its
        // install runs; history made in that window belongs to this
        // worktree, so its creation is dated from here.
        let began = now_ms();
        let prior = self.reset_slug_state(slug, cancellation).await?;
        // The slug alone does not identify a branch: only the removal record
        // proves the previous state belonged to this one.
        let restoring = existing
            && prior
                .removed
                .as_ref()
                .is_some_and(|removed| removed.branch == branch);
        let prior = progress.prior_state.insert(prior);
        let restores_anchor = restoring && prior.base.is_some();
        // What the removed row still owed comes back with it. The removal
        // record is where a check or a step was closed after the removal,
        // so it says what is owed now; the slug's old status does not.
        let mut owed_steps = Vec::new();
        if restoring {
            let base = prior.base.clone();
            let owed = prior
                .removed
                .as_ref()
                .and_then(RemovedWorktree::work_with_checks)
                .filter(|work| !work.open_checks().is_empty());
            owed_steps = prior
                .removed
                .as_ref()
                .map(RemovedWorktree::owed)
                .unwrap_or_default();
            // Due steps belong to an incarnation and are attached once
            // this one has its creation stamp. Until then they stay where
            // they are, on the removal record: a wt that dies in between
            // has lost nothing, and the restore can be asked for again.
            let kept = prior.removed.clone().filter(|_| !owed_steps.is_empty());
            self.mutate_store(cancellation, {
                let slug = slug.to_owned();
                move |store| restore_slug_record(store, &slug, base, owed, kept)
            })
            .await?;
        }
        self.create_backend(
            branch,
            slug,
            path,
            main,
            base_ref,
            base_source,
            progress,
            cancellation,
        )
        .await?;
        let head = self
            .checked_text(
                path,
                ["rev-parse", "--verify", "HEAD"],
                cancellation,
                "record fork point",
            )
            .await?;
        self.mutate_store(cancellation, {
            let (slug, branch) = (slug.to_owned(), branch.to_owned());
            move |store| store.set_slug_branch(&slug, &branch)
        })
        .await?;
        if let Some((base_reference, base_branch)) = logical_base {
            let anchor = self
                .checked_text(
                    path,
                    ["merge-base", base_reference, "HEAD"],
                    cancellation,
                    "record review branch fork point",
                )
                .await?;
            let slug = slug.to_owned();
            let base_branch = base_branch.to_owned();
            self.mutate_store(cancellation, move |store| {
                store
                    .set_slug_base(&slug, Some((&base_branch, Some(anchor.trim()))))
                    .map(|_| ())
            })
            .await?;
        } else if let Some(base) = base_ref {
            let base_branch = logical_base_branch(base);
            self.mutate_store(cancellation, {
                let slug = slug.to_owned();
                let base_branch = base_branch.to_owned();
                let head = head.clone();
                move |store| {
                    store
                        .set_slug_base(&slug, Some((&base_branch, Some(head.trim()))))
                        .map(|_| ())
                }
            })
            .await?;
        } else if existing && !restores_anchor {
            self.anchor_adopted_branch(slug, path, cancellation).await?;
        }
        let configured_base = logical_base.map(|(reference, _)| reference).or(base_ref);
        self.configure_branch(branch, path, configured_base, existing, cancellation)
            .await?;
        let phase = crate::creation_trace::CreationPhase::new(path, "configured-file-copy");
        let copied = self.copy_files(main, path, cancellation).await;
        phase.lifecycle(&copied);
        copied?;
        if self.backend_for(path).await? == BackendKind::GitWorktree && options.run_install {
            self.install(path, cancellation).await?;
        }
        let created_at = now_iso();
        self.mutate_store(cancellation, {
            let slug = slug.to_owned();
            move |store| {
                store.record_slug_created_since(&slug, &created_at, began)?;
                store.ensure_worktree_id(&slug, now_ms())?;
                if store.restore_owed(&slug, &owed_steps)? {
                    // They are the worktree's own now: the removal record
                    // kept for them is spent.
                    store.clear_removed_worktree(&slug)?;
                }
                Ok(())
            }
        })
        .await?;
        Ok(local_worktree_target(slug, branch, path.to_string_lossy()))
    }

    pub async fn remove(
        &self,
        target: &WorktreeTarget,
        options: RemoveOptions,
        cancellation: &CancellationToken,
    ) -> Result<RemoveResult, LifecycleError> {
        let removed = self
            .remove_inner(target, options, false, None, None, cancellation)
            .await;
        self.delete_inline(removed, cancellation).await
    }

    pub async fn removal_revision(
        &self,
        target: &WorktreeTarget,
        landed: bool,
        cancellation: &CancellationToken,
    ) -> Result<RemovalRevision, LifecycleError> {
        self.removal_revision_on(target, landed, None, cancellation)
            .await
    }

    /// [`Self::removal_revision`] for a landing proven against the base tip
    /// origin advertises. The caller stores that tip as the revision's
    /// `published_base`, so removal rechecks it and reads the same hazards.
    pub async fn removal_revision_on(
        &self,
        target: &WorktreeTarget,
        landed: bool,
        base_tip: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<RemovalRevision, LifecycleError> {
        let row = self.find_live_target(target, cancellation).await?;
        if checkout_missing(&row).await {
            return Ok(RemovalRevision {
                key: wt_core::worktree_target_key(&row.target),
                path: row.target.path.clone(),
                branch: row.target.branch.clone(),
                head: String::new(),
                digest: MISSING_CHECKOUT_DIGEST.into(),
                hazards: self.missing_checkout_hazards(&row, cancellation).await?,
                published_base: None,
            });
        }
        let phase = RemovalPhase::quiet(Path::new(&target.path), "prepare-revision");
        let result = self
            .stable_removal_revision(&row, landed, base_tip, cancellation)
            .await;
        phase.lifecycle(&result);
        result
    }

    async fn stable_removal_revision(
        &self,
        row: &WorktreeRecord,
        landed: bool,
        base_tip: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<RemovalRevision, LifecycleError> {
        for _ in 0..2 {
            let before = self.capture_revision_for_row(row, cancellation).await?;
            let hazards = self
                .collect_removal_hazards(row, landed, base_tip, cancellation)
                .await?;
            let mut after = self
                .capture_revision_like(row, &before, cancellation)
                .await?;
            if before == after {
                after.hazards = with_capture_hazards(hazards, &after);
                return Ok(after);
            }
        }
        Err(LifecycleError::CheckoutChanging(
            "checkout kept changing while preparing its removal warning".into(),
        ))
    }

    pub async fn remove_with_revision(
        &self,
        target: &WorktreeTarget,
        options: RemoveOptions,
        expected: &RemovalRevision,
        cancellation: &CancellationToken,
    ) -> Result<RemoveResult, LifecycleError> {
        let removed = self
            .remove_inner(target, options, false, Some(expected), None, cancellation)
            .await;
        self.delete_inline(removed, cancellation).await
    }

    /// Like `remove_with_revision`, but returns as soon as the worktree is
    /// removed and its slug is free. A returned checkout still holds the
    /// files; the caller reports the removal first and then passes it to
    /// `delete_quarantined`.
    pub async fn remove_with_revision_deferred(
        &self,
        target: &WorktreeTarget,
        options: RemoveOptions,
        expected: &RemovalRevision,
        cancellation: &CancellationToken,
    ) -> Result<(RemoveResult, Option<QuarantinedCheckout>), LifecycleError> {
        self.remove_inner(target, options, false, Some(expected), None, cancellation)
            .await
    }

    /// [`Self::remove_with_revision_deferred`] for a worker whose starter
    /// waits to hear that the worktree is locked. Until `handover.locked`
    /// has run, another operation can still take the worktree first; from
    /// then on this removal owns it until it returns.
    pub async fn remove_with_revision_handover(
        &self,
        target: &WorktreeTarget,
        options: RemoveOptions,
        expected: &RemovalRevision,
        handover: RemovalHandover,
        cancellation: &CancellationToken,
    ) -> Result<(RemoveResult, Option<QuarantinedCheckout>), LifecycleError> {
        self.remove_inner(
            target,
            options,
            false,
            Some(expected),
            Some(handover),
            cancellation,
        )
        .await
    }

    /// Delete the files of a removal that already finished. A failure is a
    /// warning naming the directory, never a failed removal.
    pub async fn delete_quarantined(
        &self,
        checkout: QuarantinedCheckout,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        let source = self
            .delete_quarantine_directory(&checkout.original, &checkout.quarantine, cancellation)
            .await
            .err()?;
        Some(format!(
            "{} was removed, but deleting the directory it was moved to failed; delete {} manually: {source}",
            checkout.original.display(),
            checkout.quarantine.display()
        ))
    }

    /// Delete quarantined checkouts no live process is going to delete: a
    /// worker died after moving one aside, or its deletion failed. Runs off
    /// the removal's critical path; each returned string is one that is
    /// still there.
    pub async fn sweep_abandoned_quarantines(
        &self,
        cancellation: &CancellationToken,
    ) -> Vec<String> {
        self.sweep_quarantines(cancellation).await.warnings
    }

    /// [`Self::sweep_abandoned_quarantines`], also naming what it deleted.
    pub async fn sweep_quarantines(&self, cancellation: &CancellationToken) -> QuarantineSweep {
        let mut sweep = QuarantineSweep::default();
        let Ok(root) = fs::canonicalize(&self.config.worktree_root).await else {
            return sweep;
        };
        let Ok(mut entries) = fs::read_dir(&root).await else {
            return sweep;
        };
        let mut candidates = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            if GitRepository::is_removal_quarantine(&entry.file_name()) {
                candidates.push(entry.path());
            }
        }
        for quarantine in candidates {
            if cancellation.is_cancelled() {
                break;
            }
            // The claim refuses symlinks and non-directories, and fails while
            // the process that moved this checkout aside is still alive. A
            // child forked by any thread also holds the lock until it execs,
            // so one refusal is not proof of a live owner; a real owner
            // outlasts the retries.
            let mut owner = None;
            for attempt in 0..SWEEP_CLAIM_ATTEMPTS {
                match claim_directory(&quarantine) {
                    Ok(Some(claimed)) => {
                        owner = Some(claimed);
                        break;
                    }
                    Ok(None) if attempt + 1 < SWEEP_CLAIM_ATTEMPTS => {
                        tokio::time::sleep(SWEEP_CLAIM_RETRY).await;
                    }
                    _ => break,
                }
            }
            let Some(_owner) = owner else {
                continue;
            };
            tracing::info!(target: "wt::removal", quarantine = %quarantine.display(),
                "deleting a quarantined checkout left by an earlier removal");
            match self
                .delete_quarantine_directory(&quarantine, &quarantine, cancellation)
                .await
            {
                Ok(()) => sweep.deleted.push(quarantine),
                Err(source) => sweep.warnings.push(format!(
                    "could not delete the removed checkout left at {}; delete it manually: {source}",
                    quarantine.display()
                )),
            }
        }
        sweep
    }

    async fn delete_inline(
        &self,
        removed: Result<(RemoveResult, Option<QuarantinedCheckout>), LifecycleError>,
        cancellation: &CancellationToken,
    ) -> Result<RemoveResult, LifecycleError> {
        let (mut result, quarantined) = removed?;
        if let Some(checkout) = quarantined {
            result
                .warnings
                .extend(self.delete_quarantined(checkout, cancellation).await);
        }
        Ok(result)
    }

    /// Remove only candidates already established as landed by the caller.
    /// This path never forces, and rechecks dirty state and verification debt.
    pub async fn cleanup(
        &self,
        candidates: &[CleanupCandidate],
        cancellation: &CancellationToken,
    ) -> Vec<Result<RemoveResult, LifecycleError>> {
        let mut results = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            if !candidate.landed {
                results.push(Err(LifecycleError::Refused(format!(
                    "{} is not confirmed landed",
                    candidate.target.slug()
                ))));
                continue;
            }
            let removed = self
                .remove_inner(
                    &candidate.target,
                    RemoveOptions {
                        force: false,
                        delete_branch: true,
                        landed: true,
                        removed_snapshot: None,
                        require_idle_agents: true,
                    },
                    true,
                    None,
                    None,
                    cancellation,
                )
                .await;
            results.push(self.delete_inline(removed, cancellation).await);
        }
        results
    }

    async fn remove_inner(
        &self,
        target: &WorktreeTarget,
        options: RemoveOptions,
        cleanup: bool,
        expected_revision: Option<&RemovalRevision>,
        handover: Option<RemovalHandover>,
        cancellation: &CancellationToken,
    ) -> Result<(RemoveResult, Option<QuarantinedCheckout>), LifecycleError> {
        let total = RemovalPhase::new(Path::new(&target.path), "total");
        let result = self
            .remove_locked(
                target,
                options,
                cleanup,
                expected_revision,
                handover,
                cancellation,
            )
            .await;
        total.lifecycle(&result);
        result
    }

    async fn remove_locked(
        &self,
        target: &WorktreeTarget,
        options: RemoveOptions,
        cleanup: bool,
        expected_revision: Option<&RemovalRevision>,
        handover: Option<RemovalHandover>,
        cancellation: &CancellationToken,
    ) -> Result<(RemoveResult, Option<QuarantinedCheckout>), LifecycleError> {
        let slug = target.slug();
        let trace = Path::new(&target.path);
        let lock_wait = handover.as_ref().map(|handover| handover.lock_wait);
        let lock = timed(trace, "slug-lock-wait", async {
            let acquire = self.acquire_lock(slug, "remove", cancellation);
            match lock_wait {
                None => acquire.await,
                Some(wait) => tokio::time::timeout(wait, acquire).await.unwrap_or_else(|_| {
                    Err(LifecycleError::Refused(format!(
                        "another operation held {slug} for {}s; nothing was removed; retry when it has finished",
                        wait.as_secs()
                    )))
                }),
            }
        })
        .await?;
        if let Some(handover) = handover {
            (handover.locked)().await;
        }
        let root = canonicalize(&self.config.worktree_root, "resolve worktree root").await?;
        let main = canonicalize(&self.config.main_clone, "resolve main clone").await?;
        let requested = PathBuf::from(&target.path);
        // A checkout that is already gone keeps its registered path, which
        // is also how the inventory reports it.
        let path = match fs::canonicalize(&requested).await {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => requested.clone(),
            Err(source) => {
                return Err(LifecycleError::Io {
                    operation: "resolve target checkout",
                    path: requested,
                    source,
                });
            }
        };
        if path == main {
            return Err(LifecycleError::Refused(
                "cannot remove the configured main clone".into(),
            ));
        }
        self.ensure_managed_path(&path, &root)?;
        let row = timed(
            trace,
            "find-live-target",
            self.find_live_target(target, cancellation),
        )
        .await?;
        if row.is_main {
            return Err(LifecycleError::Refused(
                "cannot remove the configured main clone".into(),
            ));
        }
        if let Some(snapshot) = &options.removed_snapshot
            && (snapshot.slug != slug || snapshot.branch != row.target.branch)
        {
            return Err(LifecycleError::Refused(
                "removed-history snapshot no longer matches this worktree".into(),
            ));
        }
        if checkout_missing(&row).await {
            return self
                .finish_missing_checkout(
                    &row,
                    &main,
                    options,
                    expected_revision,
                    &lock,
                    cancellation,
                )
                .await
                .map(|result| (result, None));
        }
        if let Some(expected) = expected_revision {
            timed(
                trace,
                "verify-revision-initial",
                self.verify_removal_revision(
                    &row,
                    options.landed || cleanup,
                    expected,
                    cancellation,
                ),
            )
            .await?;
        }
        if !options.force {
            timed(
                trace,
                "guard-hazards",
                self.guard_removal(
                    &row,
                    options.landed || cleanup,
                    // Just rechecked against origin by the revision above.
                    expected_revision
                        .and_then(|expected| expected.published_base.as_deref())
                        .map(|(_, tip)| tip.as_str()),
                    cancellation,
                ),
            )
            .await?;
        }
        let _agents = self.hold_idle_agents(&row, &options, cancellation).await?;
        let mut warnings = Vec::new();
        if let Some(before_remove) = &self.before_remove {
            let phase = RemovalPhase::new(trace, "before-remove-sessions-and-listeners");
            warnings.extend(before_remove(row.target.clone(), cancellation.clone()).await);
            phase.finish(if cancellation.is_cancelled() {
                "cancelled"
            } else {
                "success"
            });
            if cancellation.is_cancelled() {
                return Err(LifecycleError::Cancelled);
            }
        }
        if let Some(dev) = &self.dev {
            // Keep the slug lock through supervision cleanup and checkout
            // removal. A new server cannot start in the gap, and a failed
            // external teardown leaves its checkout available for recovery.
            let stopped = timed(trace, "dev-server-stop", async {
                dev.stop_under_lifecycle_lock(&wt_dev::DevWorktree::from(&row), &lock, cancellation)
                    .await
                    .map_err(LifecycleError::from)
            })
            .await;
            match stopped {
                Ok(()) => {}
                Err(_) if cancellation.is_cancelled() => return Err(LifecycleError::Cancelled),
                // Forcing is a decision to remove whatever is in the way. A
                // teardown hook that can no longer succeed for this checkout
                // would otherwise keep it forever.
                // Only the hook itself: with the session still running or
                // the port unread, the server may be alive in the checkout.
                Err(error) if options.force && dev_stop_hook_failed(&error) => {
                    warnings.push(format!(
                        "the dev server's stop_command failed and the worktree was removed anyway; \
                     whatever that hook cleans up (containers, databases, ports) may be left \
                     behind: {}",
                        dev_stop_failure(&error)
                    ))
                }
                Err(error) if dev_stop_hook_failed(&error) => {
                    return Err(LifecycleError::Refused(format!(
                        "the dev server's stop_command failed, so nothing was removed: {}; \
                         fix the hook, or run `wt rm {slug} --force` to remove the worktree \
                         anyway and leave behind whatever the hook would have cleaned up",
                        dev_stop_failure(&error)
                    )));
                }
                Err(error) => return Err(error),
            }
        }
        let force = options.force;
        let verified_revision = expected_revision.cloned();
        if let Err(error) = timed(
            trace,
            "destroy-hook",
            self.run_destroy_hook(&path, slug, cancellation),
        )
        .await
        {
            if cancellation.is_cancelled() {
                return Err(LifecycleError::Cancelled);
            }
            warnings.push(error.to_string());
        }
        let backend = self.backend_for(&path).await?;
        // Quiesce wt's own writers before the final witness. Background origin
        // sync skips this clone from here on and any in-flight sync of it
        // finishes first, so the verified state is also the deleted state.
        let _clone_maintenance = if backend == BackendKind::Rift {
            Some(
                timed(trace, "clone-maintenance-lock-wait", async {
                    self.repository
                        .lock_clone_maintenance(slug, cancellation)
                        .await
                        .map_err(|error| match error {
                            wt_vcs::RepositoryError::Cancelled => LifecycleError::Cancelled,
                            error => error.into(),
                        })
                })
                .await?,
            )
        } else {
            None
        };
        // Only a caller's witness may stand in for Git's own dirty check, so
        // only then is the checkout moved aside instead of unlinked by Git.
        // Its identity is pinned before the final witness: the directory
        // moved aside is the one that witness verified.
        let witnessed_identity =
            if backend == BackendKind::GitWorktree && expected_revision.is_some() {
                fs::symlink_metadata(&path)
                    .await
                    .ok()
                    .filter(std::fs::Metadata::is_dir)
                    .map(|metadata| directory_identity(&metadata))
            } else {
                None
            };
        // Git's own refusals are applied before the final witness, so that
        // nothing but the rename stands between that witness and the move.
        let movable = self
            .movable_linked_worktree(&row, &path, witnessed_identity, force)
            .await?;
        if let Some(expected) = verified_revision.as_ref() {
            timed(
                trace,
                "verify-revision-final",
                self.verify_removal_revision(
                    &row,
                    options.landed || cleanup,
                    expected,
                    cancellation,
                ),
            )
            .await?;
        }
        let mut quarantined = None;
        if let Some(identity) = movable {
            quarantined = self
                .quarantine_linked_worktree(&path, identity, cancellation)
                .await?;
        }
        match backend {
            BackendKind::GitWorktree => {
                if let Some(moved) = quarantined.as_ref() {
                    // The rename was the commit point. The daemon is stopped
                    // through the moved checkout while its `.git` pointer
                    // still resolves; the pointer then goes, so nothing left
                    // running in the old files can reach the administration
                    // directory a recreated slug will reuse.
                    self.stop_fsmonitor(&row, moved.path(), &CancellationToken::new())
                        .await;
                    if let Err(error) = fs::remove_file(moved.path().join(".git")).await {
                        tracing::warn!(target: "wt::removal", path = %moved.path().display(), %error,
                            "could not detach the moved checkout from its Git directory");
                    }
                    // With the checkout gone Git only drops this worktree's
                    // own registration, which `git worktree prune` would do
                    // for every missing checkout in the repository. A failure
                    // here is settled by the registration check below.
                    let _ = timed(
                        trace,
                        "git-worktree-remove",
                        self.remove_git_worktree(&path, &main, false, &CancellationToken::new()),
                    )
                    .await;
                } else {
                    // Status reads above may have started an fsmonitor
                    // daemon; it writes cookies under the Git dir and makes
                    // a concurrent `rm` fail.
                    self.stop_fsmonitor(&row, &path, cancellation).await;
                    timed(
                        trace,
                        "git-worktree-remove",
                        self.remove_git_worktree(&path, &main, force, cancellation),
                    )
                    .await?;
                }
                // Git can exit 0 with the checkout gone and its metadata still
                // registered; that row would stay on the board as live.
                if let Err(error) = self
                    .prune_registration(&row, &main, &CancellationToken::new())
                    .await
                {
                    warnings.push(error.to_string());
                }
            }
            BackendKind::Rift => warnings.extend(
                timed(
                    trace,
                    "rift-remove",
                    self.remove_rift(&path, &main, force, cancellation),
                )
                .await?,
            ),
        }
        // The checkout removal is the irreversible commit point. Finish branch
        // cleanup and durable bookkeeping even if cancellation arrives now.
        let result = self
            .finish_removal(&row, &main, backend, &options, warnings)
            .await;
        Ok((result, quarantined))
    }

    /// Whether a witnessed linked worktree may be moved aside instead of
    /// unlinked by Git. `Ok(None)` leaves the removal to `git worktree
    /// remove`. The rename would bypass Git's refusals, so they are applied
    /// here.
    async fn movable_linked_worktree(
        &self,
        row: &WorktreeRecord,
        path: &Path,
        witnessed: Option<DirectoryIdentity>,
        force: bool,
    ) -> Result<Option<DirectoryIdentity>, LifecycleError> {
        let Some(identity) = witnessed else {
            return Ok(None);
        };
        let Some(admin) = linked_admin_dir(path).await else {
            return Ok(None);
        };
        match fs::try_exists(admin.join("locked")).await {
            Ok(false) if !row.locked => {}
            Ok(_) => {
                return Err(LifecycleError::Refused(format!(
                    "{} is locked in Git; run `git worktree unlock` on it before removing",
                    row.target.slug()
                )));
            }
            Err(_) => return Ok(None),
        }
        // Unforced, Git refuses a worktree with submodules; let it decide.
        if !force {
            for marker in [path.join(".gitmodules"), admin.join("modules")] {
                if !matches!(fs::symlink_metadata(&marker).await,
                    Err(error) if error.kind() == io::ErrorKind::NotFound)
                {
                    return Ok(None);
                }
            }
        }
        Ok(Some(identity))
    }

    /// Move a witnessed linked worktree aside so that deleting its files
    /// happens after the removal, outside the slug lock. `Ok(None)` leaves
    /// the removal to `git worktree remove`; nothing was changed.
    async fn quarantine_linked_worktree(
        &self,
        path: &Path,
        identity: DirectoryIdentity,
        cancellation: &CancellationToken,
    ) -> Result<Option<QuarantinedCheckout>, LifecycleError> {
        if cancellation.is_cancelled() {
            return Err(LifecycleError::Cancelled);
        }
        match timed(
            path,
            "quarantine-rename",
            quarantine_checkout(path, identity, true),
        )
        .await
        {
            Ok(quarantined) => Ok(Some(quarantined)),
            // The checkout could not be moved (another filesystem,
            // permissions): Git still removes it in place, with its own checks.
            Err(LifecycleError::Io {
                operation, source, ..
            }) => {
                tracing::warn!(target: "wt::removal", path = %path.display(), operation, %source,
                    "could not move the checkout aside; removing it in place with Git");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Branch cleanup and durable bookkeeping after the checkout is gone.
    async fn finish_removal(
        &self,
        row: &WorktreeRecord,
        main: &Path,
        backend: BackendKind,
        options: &RemoveOptions,
        mut warnings: Vec<String>,
    ) -> RemoveResult {
        let slug = row.target.slug();
        let durable_write = CancellationToken::new();
        let mut deleted_branch = false;
        let mut kept_branch = None;
        if options.delete_branch
            && backend == BackendKind::GitWorktree
            && !row.target.branch.is_empty()
        {
            match self.kept_branch(row, options.force, &durable_write).await {
                Ok(Some(kept)) => kept_branch = Some(kept),
                Ok(None) => match self
                    .delete_branch(main, &row.target.branch, &durable_write)
                    .await
                {
                    Ok(deleted) => deleted_branch = deleted,
                    Err(error) => warnings.push(error.to_string()),
                },
                // What wt recorded for the row could not be read: the
                // branch may be one it has no claim to.
                Err(error) => {
                    kept_branch = Some(format!(
                        "kept branch {}: could not check whether removal may delete it: {error}",
                        row.target.branch
                    ))
                }
            }
        } else if backend == BackendKind::Rift && !row.target.branch.is_empty() {
            deleted_branch = true;
        }
        // An unmerged parent that origin still carries keeps its children:
        // moving them to its base would make the next restack drop its
        // commits from under them and retarget their PRs.
        let release_children = deleted_branch
            && !row.target.branch.is_empty()
            && (options.landed
                || match self
                    .stack_parent_gone(main, &row.target.branch, &durable_write)
                    .await
                {
                    Ok(gone) => gone,
                    Err(error) => {
                        warnings.push(format!("check stack parent refs: {error}"));
                        false
                    }
                });
        if release_children
            && let Err(error) = self
                .mutate_store(&durable_write, {
                    let branch = row.target.branch.clone();
                    let trunk = self.config.base_branch.clone();
                    let slug = slug.to_owned();
                    move |store| {
                        store
                            .reparent_base_references(&branch, &trunk, Some(&slug))
                            .map(|_| ())
                    }
                })
                .await
        {
            warnings.push(format!("reparent stack references: {error}"));
        }
        let removed = options
            .removed_snapshot
            .clone()
            .unwrap_or_else(|| RemovedWorktree {
                slug: slug.to_owned(),
                branch: row.target.branch.clone(),
                removed_at: now_iso(),
                work: None,
                automations_paused: None,
                extra: Default::default(),
            });
        let removed = RemovedWorktree {
            removed_at: now_iso(),
            ..removed
        };
        if let Err(error) = self
            .mutate_store(&durable_write, move |store| {
                let slug = removed.slug.clone();
                store.record_removed_worktrees(&[removed], now_ms())?;
                store.retire_worktree_id(&slug, now_ms()).map(|_| ())
            })
            .await
        {
            warnings.push(format!("record removed worktree: {error}"));
        }
        RemoveResult {
            removed: true,
            deleted_branch,
            kept_branch,
            warnings,
        }
    }

    /// A cleanup's idle agent check, run under the slug lock. Its hold is
    /// kept by the caller until the removal returns.
    async fn hold_idle_agents(
        &self,
        row: &WorktreeRecord,
        options: &RemoveOptions,
        cancellation: &CancellationToken,
    ) -> Result<Option<Box<dyn Send>>, LifecycleError> {
        if !options.require_idle_agents {
            return Ok(None);
        }
        let slug = row.target.slug();
        let why = match &self.idle_agent_check {
            None => "whether its agent is idle cannot be checked here".to_owned(),
            Some(check) => match check(row.target.clone(), cancellation.clone()).await {
                Ok(hold) => return Ok(Some(hold)),
                Err(_) if cancellation.is_cancelled() => return Err(LifecycleError::Cancelled),
                Err(why) => why,
            },
        };
        Err(LifecycleError::AgentNotIdle(format!(
            "{slug}: {why}; cleanup waits until its agent is idle or closed, so nothing was removed"
        )))
    }

    async fn stack_parent_gone(
        &self,
        main: &Path,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, LifecycleError> {
        for reference in wt_vcs::stack_parent_refs(branch) {
            if self.ref_exists(main, &reference, cancellation).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Finish removing a worktree whose checkout is already gone (Git lists
    /// it as prunable). Nothing in the checkout can be lost, so this only
    /// stops what still runs for it, prunes Git's registration and records
    /// the removal. The branch can't be checked for unpushed commits without
    /// a checkout, so deleting it needs `force`.
    async fn finish_missing_checkout(
        &self,
        row: &WorktreeRecord,
        main: &Path,
        options: RemoveOptions,
        expected_revision: Option<&RemovalRevision>,
        lock: &FileLock,
        cancellation: &CancellationToken,
    ) -> Result<RemoveResult, LifecycleError> {
        let hazards = self.missing_checkout_hazards(row, cancellation).await?;
        if expected_revision.is_some_and(|expected| {
            expected.digest != MISSING_CHECKOUT_DIGEST || expected.hazards != hazards
        }) {
            return Err(LifecycleError::Refused(
                "checkout or removal hazards changed after the warning; review the new state before removing"
                    .into(),
            ));
        }
        if !options.force
            && let Some(owed) = hazards
                .iter()
                .find(|hazard| hazard.starts_with(wt_core::OWED_HAZARD))
        {
            return Err(LifecycleError::Refused(format!(
                "{}: {owed}; explicit force is required",
                row.target.slug()
            )));
        }
        if options.delete_branch && !options.force {
            return Err(LifecycleError::Refused(format!(
                "{}; keep the branch, or force to delete it unchecked",
                MISSING_CHECKOUT_HAZARD
            )));
        }
        let trace = Path::new(&row.target.path);
        let _agents = self.hold_idle_agents(row, &options, cancellation).await?;
        let mut warnings = Vec::new();
        if let Some(before_remove) = &self.before_remove {
            warnings.extend(before_remove(row.target.clone(), cancellation.clone()).await);
            if cancellation.is_cancelled() {
                return Err(LifecycleError::Cancelled);
            }
        }
        if let Some(dev) = &self.dev {
            // Its `stop_command` runs inside the checkout like the two
            // below, so it is skipped the same way: failing the removal for
            // a hook that cannot even start would keep the row for good.
            let skipped = timed(trace, "dev-server-stop", async {
                dev.end_session_under_lifecycle_lock(
                    &wt_dev::DevWorktree::from(row),
                    lock,
                    cancellation,
                )
                .await
                .map_err(LifecycleError::from)
            })
            .await?;
            if skipped {
                warnings.push(
                    "skipped the dev server's stop_command: the checkout is already gone; \
                     whatever that hook cleans up may be left behind"
                        .into(),
                );
            }
        }
        // Both run inside the checkout; without it they can't run safely.
        if self.config.destroy_command.is_some() {
            warnings.push("skipped the destroy command: the checkout is already gone".into());
        }
        timed(
            trace,
            "prune-registration",
            self.prune_registration(row, main, cancellation),
        )
        .await?;
        Ok(self
            .finish_removal(row, main, BackendKind::GitWorktree, &options, warnings)
            .await)
    }

    /// Make sure Git no longer registers `row`'s checkout, pruning metadata
    /// left behind for a checkout that no longer exists.
    async fn prune_registration(
        &self,
        row: &WorktreeRecord,
        main: &Path,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        if !self.still_registered(row, cancellation).await? {
            return Ok(());
        }
        tracing::warn!(target: "wt::removal", path = %row.target.path,
            "Git still registers a removed checkout; pruning its metadata");
        self.run_git(
            main,
            ["worktree", "prune"],
            cancellation,
            "prune Git worktree metadata",
        )
        .await?;
        if self.still_registered(row, cancellation).await? {
            return Err(LifecycleError::Refused(format!(
                "Git still registers {} after pruning; run `git worktree prune` in the main clone",
                row.target.path
            )));
        }
        Ok(())
    }

    async fn still_registered(
        &self,
        row: &WorktreeRecord,
        cancellation: &CancellationToken,
    ) -> Result<bool, LifecycleError> {
        Ok(self
            .repository
            .inventory(cancellation)
            .await?
            .iter()
            .any(|record| !record.is_main && record.target.path == row.target.path))
    }

    async fn acquire_lock(
        &self,
        slug: &str,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<FileLock, LifecycleError> {
        validate_slug(slug)?;
        FileLock::acquire(&self.config.lock_dir, slug, operation, cancellation)
            .await
            .map_err(lock_error)
    }

    async fn mutate_store<R: Send + 'static>(
        &self,
        cancellation: &CancellationToken,
        mutate: impl FnOnce(&mut Store) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, LifecycleError> {
        if cancellation.is_cancelled() {
            return Err(LifecycleError::Cancelled);
        }
        let path = self.config.state.path.clone();
        let identity = self.config.state.identity.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = Store::open(path, identity)?;
            mutate(&mut store)
        })
        .await
        .map_err(|error| LifecycleError::Join(error.to_string()))?
        .map_err(Into::into)
    }

    async fn validate_branch(
        &self,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        self.run_git(
            &self.config.main_clone,
            ["check-ref-format", "--branch", branch],
            cancellation,
            "validate branch name",
        )
        .await?;
        Ok(())
    }

    async fn ref_exists(
        &self,
        cwd: &Path,
        reference: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, LifecycleError> {
        let commit_ref = format!("{reference}^{{commit}}");
        let output = self
            .run_git_raw(
                cwd,
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &commit_ref,
                ],
                cancellation,
                "check Git ref",
            )
            .await?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) | Some(128) => Ok(false),
            _ => Err(process_error(
                "check Git ref",
                cwd,
                output.checked("git").unwrap_err(),
            )),
        }
    }

    async fn resolve_ref(
        &self,
        cwd: &Path,
        reference: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, LifecycleError> {
        let commit_ref = format!("{reference}^{{commit}}");
        let output = self
            .run_git_raw(
                cwd,
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &commit_ref,
                ],
                cancellation,
                "resolve Git ref",
            )
            .await?;
        match output.status.code() {
            Some(1) | Some(128) => Ok(None),
            Some(0) => {
                let resolved = output.stdout_text().trim().to_owned();
                if !valid_object_id(&resolved) {
                    return Err(LifecycleError::Refused(format!(
                        "Git ref {reference:?} resolved to an invalid object id"
                    )));
                }
                Ok(Some(resolved.to_ascii_lowercase()))
            }
            _ => Err(process_error(
                "resolve Git ref",
                cwd,
                output.checked("git").unwrap_err(),
            )),
        }
    }

    async fn checked_text<const N: usize>(
        &self,
        cwd: &Path,
        args: [&str; N],
        cancellation: &CancellationToken,
        operation: &'static str,
    ) -> Result<String, LifecycleError> {
        let output = self.run_git(cwd, args, cancellation, operation).await?;
        Ok(String::from_utf8_lossy(&output).trim().to_owned())
    }

    async fn run_git<const N: usize>(
        &self,
        cwd: &Path,
        args: [&str; N],
        cancellation: &CancellationToken,
        operation: &'static str,
    ) -> Result<Vec<u8>, LifecycleError> {
        let output = self.run_git_raw(cwd, args, cancellation, operation).await?;
        output
            .checked("git")
            .map(|output| output.stdout)
            .map_err(|source| process_error(operation, cwd, source))
    }

    async fn run_git_vec(
        &self,
        cwd: &Path,
        args: Vec<OsString>,
        cancellation: &CancellationToken,
        operation: &'static str,
    ) -> Result<Vec<u8>, LifecycleError> {
        let output = self
            .run_git_vec_raw(cwd, args, cancellation, operation)
            .await?;
        output
            .checked("git")
            .map(|output| output.stdout)
            .map_err(|source| process_error(operation, cwd, source))
    }

    async fn run_git_raw<const N: usize>(
        &self,
        cwd: &Path,
        args: [&str; N],
        cancellation: &CancellationToken,
        operation: &'static str,
    ) -> Result<wt_platform::process::ProcessOutput, LifecycleError> {
        self.run_git_vec_raw(
            cwd,
            args.into_iter().map(OsString::from).collect(),
            cancellation,
            operation,
        )
        .await
    }

    async fn run_git_vec_raw(
        &self,
        cwd: &Path,
        args: Vec<OsString>,
        cancellation: &CancellationToken,
        operation: &'static str,
    ) -> Result<wt_platform::process::ProcessOutput, LifecycleError> {
        let mut spec = git_spec(cwd, args);
        if operation == "create Git worktree" {
            spec.timeout = WORKTREE_ADD_TIMEOUT;
        }
        let phase = match operation {
            "refresh copied Git index" => Some("copied-index-refresh"),
            "switch Rift clone branch" | "create branch in Rift clone" => {
                Some("rift-branch-checkout")
            }
            "create Git worktree" => Some("git-worktree-checkout"),
            "fetch stacked base into Rift clone" => Some("rift-stacked-base-fetch"),
            _ => None,
        }
        .map(|phase| crate::creation_trace::CreationPhase::new(cwd, phase));
        let runner = match operation {
            "create Git worktree" | "switch Rift clone branch" | "create branch in Rift clone" => {
                self.runner.heavy()
            }
            "fetch stacked base into Rift clone" | "fetch reviewed pull-request head" => {
                self.runner.bulk()
            }
            _ => self.runner.clone(),
        };
        let result = runner.run(spec, cancellation).await;
        if let Some(phase) = phase {
            phase.process(&result, operation == "refresh copied Git index");
        }
        result.map_err(|source| process_error(operation, cwd, source))
    }

    fn dir_slug(&self, branch: &str) -> String {
        let mut slug =
            if let Some(rest) = branch.strip_prefix(&format!("{}/", self.config.branch_prefix)) {
                rest.replace('/', "-")
            } else if let Some((_, rest)) = branch.split_once('/') {
                if self
                    .id_pattern
                    .as_ref()
                    .is_some_and(|pattern| pattern.is_match(rest))
                {
                    rest.replace('/', "-")
                } else {
                    branch.replace('/', "-")
                }
            } else {
                branch.to_owned()
            };
        slug = truncate_slug(slug, self.config.slug_max_len.max(1));
        slug
    }

    fn ensure_managed_path(&self, path: &Path, root: &Path) -> Result<(), LifecycleError> {
        if path == root || !path.starts_with(root) {
            return Err(LifecycleError::Refused(format!(
                "checkout path {} is outside configured worktree root {}",
                path.display(),
                root.display()
            )));
        }
        let relative = path.strip_prefix(root).expect("starts_with checked");
        if relative.components().count() != 1 {
            return Err(LifecycleError::Refused(
                "worktrees must be direct children of the configured root".into(),
            ));
        }
        Ok(())
    }

    async fn reset_slug_state(
        &self,
        slug: &str,
        cancellation: &CancellationToken,
    ) -> Result<PriorSlugState, LifecycleError> {
        self.mutate_store(cancellation, {
            let slug = slug.to_owned();
            move |store| {
                let entry = store.read_slug_state(&slug)?;
                let field = |name: &str| {
                    entry
                        .as_ref()
                        .and_then(|entry| entry.get(name))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                };
                let prior = PriorSlugState {
                    entry: entry.clone(),
                    base: field("baseBranch").map(|branch| (branch, field("baseSha"))),
                    removed: store
                        .read_removed_worktrees()?
                        .into_iter()
                        .find(|removed| removed.slug == slug),
                };
                store.clear_slug_state(&slug)?;
                store.clear_removed_worktree(&slug)?;
                // A worktree that had this slug is gone: the new one gets a
                // number of its own, and the old one is held.
                store.retire_worktree_id(&slug, now_ms())?;
                Ok(prior)
            }
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_backend(
        &self,
        branch: &str,
        slug: &str,
        path: &Path,
        main: &Path,
        base_ref: Option<&str>,
        base_source: Option<&Path>,
        progress: &mut CreateProgress,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        let backend = self.config.backend;
        match backend {
            BackendKind::GitWorktree => {
                progress.path_was_absent = matches!(fs::try_exists(path).await, Ok(false));
                progress.checkout_attempted = true;
                let mut args: Vec<OsString> = vec!["worktree".into(), "add".into()];
                if let Some(base) = base_ref {
                    args.extend([
                        "--no-track".into(),
                        "-b".into(),
                        branch.into(),
                        path.to_string_lossy().into_owned().into(),
                        base.into(),
                    ]);
                    progress.branch_created = true;
                } else {
                    args.extend([path.to_string_lossy().into_owned().into(), branch.into()]);
                }
                self.run_git_vec(main, args, cancellation, "create Git worktree")
                    .await?;
                progress.checkout_created = true;
            }
            BackendKind::Rift => {
                progress.checkout_attempted = true;
                let rift = self.rift_binary(cancellation).await?;
                if !fs::try_exists(main.join(".rift")).await.map_err(|source| {
                    LifecycleError::Io {
                        operation: "check Rift registration",
                        path: main.join(".rift"),
                        source,
                    }
                })? && let Err(error) = self
                    .run_external(
                        &rift,
                        main,
                        ["init", "--here"],
                        cancellation,
                        "initialize Rift repository",
                    )
                    .await
                    && !fs::try_exists(main.join(".rift")).await.unwrap_or(false)
                {
                    return Err(error);
                }
                // The clone copies the main clone's installed packages, so
                // the main clone's own install is held off for the copy: a
                // tree a package manager is writing would be copied half
                // done. Taken under the slug lock and released before
                // anything else is locked; the install takes it holding
                // neither the slug lock nor the fetch lock, so the order
                // slug, then this, has no way back.
                let packages = self
                    .repository
                    .lock_main_dependency_sync(cancellation)
                    .await
                    .map_err(|error| match error {
                        wt_vcs::RepositoryError::Cancelled => LifecycleError::Cancelled,
                        error => error.into(),
                    })?;
                let mut output = self.run_rift_create(main, path, slug, cancellation).await?;
                if !output.status.success()
                    && is_stale_rift_registry_error(&output.stderr, &output.stdout)
                    && !fs::try_exists(path).await.unwrap_or(false)
                {
                    self.run_rift_gc(main, cancellation).await?;
                    output = self.run_rift_create(main, path, slug, cancellation).await?;
                }
                drop(packages);
                output
                    .checked("rift")
                    .map_err(|source| process_error("create Rift clone", main, source))?;
                progress.checkout_created = fs::try_exists(path).await.unwrap_or(false);
                if !progress.checkout_created {
                    return Err(LifecycleError::Refused(format!(
                        "rift create did not produce {}",
                        path.display()
                    )));
                }
                let refreshed = self
                    .run_git_raw(
                        path,
                        ["update-index", "--refresh"],
                        cancellation,
                        "refresh copied Git index",
                    )
                    .await?;
                if !matches!(refreshed.status.code(), Some(0 | 1)) {
                    return Err(process_error(
                        "refresh copied Git index",
                        path,
                        refreshed.checked("git").unwrap_err(),
                    ));
                }
                if let Some(source) = base_source {
                    let base = base_ref.expect("stacked base source requires a base ref");
                    let fetch = self
                        .run_git_vec_raw(
                            path,
                            vec![
                                "fetch".into(),
                                "--no-tags".into(),
                                source.as_os_str().to_os_string(),
                                normalize_head_ref(base).into(),
                            ],
                            cancellation,
                            "fetch stacked base into Rift clone",
                        )
                        .await?;
                    if !fetch.status.success()
                        && !self
                            .ref_exists(path, base_ref.unwrap_or_default(), cancellation)
                            .await?
                    {
                        return Err(process_error(
                            "fetch stacked base into Rift clone",
                            path,
                            fetch.checked("git").unwrap_err(),
                        ));
                    }
                }
                match base_ref {
                    None => {
                        self.run_git(
                            path,
                            ["switch", "--discard-changes", branch],
                            cancellation,
                            "switch Rift clone branch",
                        )
                        .await?
                    }
                    Some(_) if base_source.is_some() => {
                        self.run_git(
                            path,
                            [
                                "switch",
                                "--discard-changes",
                                "--no-track",
                                "-c",
                                branch,
                                "FETCH_HEAD",
                            ],
                            cancellation,
                            "create branch in Rift clone",
                        )
                        .await?
                    }
                    Some(base) => {
                        self.run_git(
                            path,
                            [
                                "switch",
                                "--discard-changes",
                                "--no-track",
                                "-c",
                                branch,
                                base,
                            ],
                            cancellation,
                            "create branch in Rift clone",
                        )
                        .await?
                    }
                };
            }
        }
        Ok(())
    }

    async fn configure_branch(
        &self,
        branch: &str,
        path: &Path,
        base_ref: Option<&str>,
        existing: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        if existing {
            let upstream = self
                .run_git_raw(
                    path,
                    ["rev-parse", "--abbrev-ref", "@{u}"],
                    cancellation,
                    "check branch upstream",
                )
                .await?;
            if !upstream.status.success() {
                let remote = format!("refs/remotes/origin/{branch}");
                if self.ref_exists(path, &remote, cancellation).await? {
                    self.run_git(
                        path,
                        [
                            "branch",
                            "--set-upstream-to",
                            &format!("origin/{branch}"),
                            branch,
                        ],
                        cancellation,
                        "set branch upstream",
                    )
                    .await?;
                }
            }
        }
        let configured = self
            .run_git_raw(
                path,
                ["config", "--get", &format!("branch.{branch}.gh-merge-base")],
                cancellation,
                "read GitHub merge base",
            )
            .await?;
        let merge_base = if existing && configured.status.success() {
            None
        } else {
            base_ref
                .map(|base| logical_base_branch(base).to_owned())
                .or_else(|| Some(self.config.base_branch.clone()))
        };
        if let Some(base) = merge_base {
            self.run_git(
                path,
                ["config", &format!("branch.{branch}.gh-merge-base"), &base],
                cancellation,
                "set GitHub merge base",
            )
            .await?;
        }
        Ok(())
    }

    async fn copy_files(
        &self,
        source: &Path,
        destination: &Path,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        for relative in &self.config.copy_files {
            let relative = validate_relative_path(relative)?;
            let from = source.join(&relative);
            let to = destination.join(&relative);
            self.copy_missing(&from, &to, cancellation).await?;
        }
        if self.config.copy_globs.is_empty() {
            return Ok(());
        }
        let globs = crate::copy_globs::CopyGlobs::new(&self.config.copy_globs)
            .map_err(|error| LifecycleError::Invalid(format!("invalid copy glob set: {error}")))?;
        let mut pending = vec![source.to_path_buf()];
        while let Some(directory) = pending.pop() {
            if cancellation.is_cancelled() {
                return Err(LifecycleError::Cancelled);
            }
            let mut entries =
                fs::read_dir(&directory)
                    .await
                    .map_err(|source| LifecycleError::Io {
                        operation: "scan copy glob source",
                        path: directory.clone(),
                        source,
                    })?;
            while let Some(entry) =
                entries
                    .next_entry()
                    .await
                    .map_err(|source| LifecycleError::Io {
                        operation: "read copy glob directory",
                        path: directory.clone(),
                        source,
                    })?
            {
                let name = entry.file_name();
                if name == ".git" {
                    continue;
                }
                let path = entry.path();
                let kind = entry
                    .file_type()
                    .await
                    .map_err(|source| LifecycleError::Io {
                        operation: "inspect copy glob entry",
                        path: path.clone(),
                        source,
                    })?;
                if kind.is_dir() {
                    let relative = path
                        .strip_prefix(source)
                        .expect("walk remains under source");
                    if globs.can_match_descendant(relative) {
                        pending.push(path);
                    }
                } else if kind.is_file() {
                    let relative = path
                        .strip_prefix(source)
                        .expect("walk remains under source");
                    if globs.is_match(relative) {
                        self.copy_missing(&path, &destination.join(relative), cancellation)
                            .await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn copy_missing(
        &self,
        source: &Path,
        destination: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, LifecycleError> {
        let mut input = match fs::File::open(source).await {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(source_error) => {
                return Err(LifecycleError::Io {
                    operation: "open lifecycle copy source",
                    path: source.to_path_buf(),
                    source: source_error,
                });
            }
        };
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|source| LifecycleError::Io {
                    operation: "create copy destination directory",
                    path: parent.to_path_buf(),
                    source,
                })?;
        }
        let mut output = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)
            .await
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(source) => {
                return Err(LifecycleError::Io {
                    operation: "create lifecycle copy destination",
                    path: destination.to_path_buf(),
                    source,
                });
            }
        };
        let copied: Result<(), LifecycleError> = tokio::select! {
            _ = cancellation.cancelled() => Err(LifecycleError::Cancelled),
            result = tokio::io::copy(&mut input, &mut output) => result.map(|_| ()).map_err(|source| LifecycleError::Io {
                operation: "copy lifecycle file",
                path: destination.to_path_buf(),
                source,
            }),
        };
        if let Err(error) = copied {
            drop(output);
            let _ = fs::remove_file(destination).await;
            return Err(error);
        }
        output.flush().await.map_err(|source| LifecycleError::Io {
            operation: "flush lifecycle copy",
            path: destination.to_path_buf(),
            source,
        })?;
        Ok(true)
    }

    async fn install(
        &self,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        let Some(install) = self.prepare_install(path, cancellation, || {}).await? else {
            return Ok(());
        };
        // Bounded by its install slot, not by a heavy slot as well: installs
        // run for minutes, and holding both would leave checkouts queued
        // behind them.
        let result = self
            .runner
            .bulk()
            .run_streaming(install.spec, cancellation, |_, _| {})
            .await;
        install.phase.process(&result, false);
        let output = result.map_err(|source| process_error("run package install", path, source))?;
        output
            .checked("package manager")
            .map(|_| ())
            .map_err(|source| process_error("run package install", path, source))
    }

    /// Resolve the dependency install of the checkout at `path` and take one
    /// of the machine's install slots for it
    /// ([`crate::slots::DEPENDENCY_INSTALLS`]), waiting if none is free.
    /// `on_wait` runs once if it has to queue. The caller runs the returned
    /// command and keeps the value until the package manager and everything
    /// it started are gone. `None` means there is nothing to install.
    pub async fn prepare_install(
        &self,
        path: &Path,
        cancellation: &CancellationToken,
        on_wait: impl FnOnce(),
    ) -> Result<Option<PreparedInstall>, LifecycleError> {
        let policy = wt_platform::install::InstallPolicy {
            command: self.config.install_command.clone(),
            shell: self.config.shell.clone(),
        };
        let Some(plan) =
            policy
                .resolve(path, false)
                .await
                .map_err(|source| LifecycleError::Io {
                    operation: "detect dependency manager",
                    path: path.to_path_buf(),
                    source,
                })?
        else {
            return Ok(None);
        };
        let mut queued = None;
        let slot = crate::slots::DEPENDENCY_INSTALLS
            .acquire(
                &self.config.lock_dir,
                path.file_name().and_then(|slug| slug.to_str()),
                cancellation,
                || {
                    queued = Some(crate::creation_trace::CreationPhase::new(
                        path,
                        "dependency-install-queue",
                    ));
                    on_wait();
                },
            )
            .await
            .map_err(lock_error);
        if let Some(queued) = queued {
            queued.lifecycle(&slot);
        }
        Ok(Some(PreparedInstall {
            spec: plan.spec,
            _slot: slot?,
            phase: crate::creation_trace::CreationPhase::new(path, "dependency-install"),
        }))
    }

    /// Why Git holds the worktree at `path` locked: `None` when it is not
    /// locked, is not registered, or that could not be read.
    async fn git_lock_reason(
        &self,
        path: &Path,
        main: &Path,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        let listed = self
            .run_git(
                main,
                ["worktree", "list", "--porcelain", "-z"],
                cancellation,
                "read Git worktree locks",
            )
            .await
            .ok()?;
        porcelain_lock_reason(&listed, path)
    }

    /// Undo a failed creation. Callers hold the slug's lock from before
    /// `path_was_absent` was sampled, so no other wt operation made what
    /// this removes.
    async fn rollback_create(
        &self,
        path: &Path,
        main: &Path,
        branch: &str,
        progress: CreateProgress,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        // An interrupted `git worktree add` (timed out, so terminated and
        // then killed) can leave two things an immediate retry trips over:
        // a registration still locked as initializing, or, when Git began
        // its own cleanup and was killed during it, a partial directory with
        // no registration at all.
        let mut interrupted_add = false;
        let mut unregistered_leftover = false;
        let checkout_is_ours = if progress.checkout_created {
            true
        } else if progress.checkout_attempted {
            match self.config.backend {
                BackendKind::GitWorktree => {
                    let inventory = self.repository.inventory(cancellation).await?;
                    let registered = inventory
                        .iter()
                        .find(|record| Path::new(&record.target.path) == path);
                    interrupted_add = true;
                    unregistered_leftover = registered.is_none() && progress.path_was_absent;
                    registered.is_some_and(|record| {
                        record.target.branch == branch || progress.path_was_absent
                    })
                }
                BackendKind::Rift => fs::try_exists(path.join(".rift")).await.unwrap_or(false),
            }
        } else {
            false
        };
        if unregistered_leftover && matches!(fs::try_exists(path).await, Ok(true)) {
            fs::remove_dir_all(path)
                .await
                .map_err(|source| LifecycleError::Io {
                    operation: "remove partial worktree after failed creation",
                    path: path.to_owned(),
                    source,
                })?;
            self.run_git(
                main,
                ["worktree", "prune"],
                cancellation,
                "prune Git worktree metadata after failed creation",
            )
            .await?;
        }
        if checkout_is_ours {
            match self.backend_for(path).await.unwrap_or(self.config.backend) {
                BackendKind::GitWorktree => {
                    // Only the lock `git worktree add` holds while it runs
                    // is this creation's to clear; any other is a person's.
                    if interrupted_add
                        && self
                            .git_lock_reason(path, main, cancellation)
                            .await
                            .as_deref()
                            == Some(GIT_ADD_LOCK_REASON)
                    {
                        let _ = self
                            .run_git_vec_raw(
                                main,
                                vec!["worktree".into(), "unlock".into(), path.into()],
                                cancellation,
                                "unlock interrupted Git worktree",
                            )
                            .await;
                    }
                    self.remove_git_worktree(path, main, true, cancellation)
                        .await?
                }
                BackendKind::Rift => {
                    let _ = self.remove_rift(path, main, true, cancellation).await?;
                }
            }
        }
        if progress.branch_created
            && self
                .ref_exists(main, &format!("refs/heads/{branch}"), cancellation)
                .await?
        {
            self.run_git(
                main,
                ["branch", "-D", branch],
                cancellation,
                "remove branch after failed creation",
            )
            .await?;
        }
        Ok(())
    }

    /// Best-effort stop of the checkout's `git fsmonitor--daemon`. It is a
    /// long-lived writer of cookie files under the Git dir and survives the
    /// removal's listener reap. Only contacts a daemon whose IPC exists.
    async fn stop_fsmonitor(
        &self,
        row: &WorktreeRecord,
        path: &Path,
        cancellation: &CancellationToken,
    ) {
        let git_dir = row.git_dir.clone().unwrap_or_else(|| path.join(".git"));
        let ipc = git_dir.join("fsmonitor--daemon.ipc");
        if !matches!(fs::try_exists(&ipc).await, Ok(true)) {
            return;
        }
        let phase = RemovalPhase::new(path, "fsmonitor-stop");
        let mut spec = git_spec(path, args(["fsmonitor--daemon", "stop"]));
        spec.timeout = Duration::from_secs(10);
        match self.runner.run(spec, cancellation).await {
            Ok(output) if output.status.success() => phase.finish("success"),
            Ok(output) => {
                phase.finish("error");
                tracing::debug!(target: "wt::removal", path = %path.display(),
                    exit_code = output.status.code(), "fsmonitor daemon stop did not succeed");
            }
            Err(error) => {
                phase.finish("error");
                tracing::warn!(target: "wt::removal", path = %path.display(), %error,
                    "could not stop fsmonitor daemon before removal");
            }
        }
    }

    async fn backend_for(&self, path: &Path) -> Result<BackendKind, LifecycleError> {
        let marker = path.join(".rift");
        fs::try_exists(&marker)
            .await
            .map(|exists| {
                if exists {
                    BackendKind::Rift
                } else {
                    BackendKind::GitWorktree
                }
            })
            .map_err(|source| LifecycleError::Io {
                operation: "detect worktree backend",
                path: marker,
                source,
            })
    }

    async fn remove_git_worktree(
        &self,
        path: &Path,
        main: &Path,
        force: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        let mut args = vec![OsString::from("worktree"), OsString::from("remove")];
        if force {
            args.push(OsString::from("--force"));
        }
        args.push(path.as_os_str().to_owned());
        // Git unlinks files during this command. A timeout or UI cancellation
        // after spawn cannot safely roll that back. Keep its owner and lock
        // until it exits; ordinary Git reads retain their short deadlines.
        let result = self
            .runner
            .heavy()
            .run_to_completion(git_spec(main, args), cancellation)
            .await
            .map_err(|source| LifecycleError::IncompleteRemoval {
                path: path.to_owned(),
                source,
            })?;
        if result.status.success() {
            return Ok(());
        }
        let prune = self
            .run_git_raw(
                main,
                ["worktree", "prune"],
                cancellation,
                "prune Git worktree metadata",
            )
            .await;
        if matches!(fs::try_exists(path).await, Ok(false))
            && prune.as_ref().is_ok_and(|output| output.status.success())
        {
            return Ok(());
        }
        if let Err(error) = prune {
            tracing::warn!(%error, "Git metadata prune after incomplete removal failed");
        }
        Err(LifecycleError::IncompleteRemoval {
            path: path.to_owned(),
            source: result.checked("git").unwrap_err(),
        })
    }

    async fn rift_binary(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<OsString, LifecycleError> {
        self.resolved_rift
            .get_or_try_init(|| async {
                crate::rift_binary::resolve(
                    &self.config.rift_binary,
                    &self.config.shell,
                    &self.config.main_clone,
                    &std::env::var_os("PATH").unwrap_or_default(),
                    &self.runner,
                    cancellation,
                )
                .await
            })
            .await
            .cloned()
    }

    async fn remove_rift(
        &self,
        path: &Path,
        main: &Path,
        force: bool,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, LifecycleError> {
        // A leftover quarantine is past the commit point: the removal
        // succeeded and its path is a warning, not a failure to retry.
        if self.config.backend == BackendKind::GitWorktree {
            return self.remove_retired_clone(path, cancellation).await;
        }
        let mut spec = CommandSpec::new(self.rift_binary(cancellation).await?);
        spec.args = if force {
            vec![
                "remove".into(),
                "--force".into(),
                path.as_os_str().to_os_string(),
            ]
        } else {
            vec!["remove".into(), path.as_os_str().to_os_string()]
        };
        spec.cwd = Some(main.to_path_buf());
        spec.timeout = PROCESS_TIMEOUT;
        let output = self
            .runner
            .heavy()
            .run(spec, cancellation)
            .await
            .map_err(|source| process_error("remove Rift worktree", main, source))?;
        if !output.status.success() && fs::try_exists(path).await.unwrap_or(false) {
            return Err(process_error(
                "remove Rift worktree",
                main,
                output.checked("rift").unwrap_err(),
            ));
        }
        Ok(self
            .run_rift_gc(main, cancellation)
            .await
            .err()
            .map(|error| format!("Rift garbage collection failed: {error}")))
    }

    /// Retiring Rift must not make previously created independent checkouts
    /// undeletable. The caller holds the same lock and removal witnesses as the
    /// Rift executable path. Never interpret a linked worktree as a clone.
    ///
    /// The verified checkout is first renamed to a quarantine sibling (one
    /// atomic step on the same filesystem); that rename is the commit point.
    /// Deleting the quarantine retries only `Directory not empty`, which means
    /// some process created entries after `rm` listed a directory. Returns a
    /// warning naming the quarantine when it could not be deleted.
    async fn remove_retired_clone(
        &self,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, LifecycleError> {
        let root = canonicalize(&self.config.worktree_root, "resolve worktree root").await?;
        self.ensure_managed_path(path, &root)?;
        let mut identity = None;
        for (candidate, directory) in [
            (path.to_path_buf(), true),
            (path.join(".git"), true),
            (path.join(".rift"), false),
        ] {
            let metadata =
                fs::symlink_metadata(&candidate)
                    .await
                    .map_err(|source| LifecycleError::Io {
                        operation: "validate retired independent clone",
                        path: candidate.clone(),
                        source,
                    })?;
            if metadata.file_type().is_symlink()
                || (directory && !metadata.is_dir())
                || (!directory && !metadata.is_file())
            {
                return Err(LifecycleError::Refused(format!(
                    "retired clone identity changed: {}",
                    candidate.display()
                )));
            }
            identity.get_or_insert_with(|| directory_identity(&metadata));
        }
        if cancellation.is_cancelled() {
            return Err(LifecycleError::Cancelled);
        }
        let identity = identity.expect("checkout metadata was read");
        let quarantined = timed(
            path,
            "quarantine-rename",
            quarantine_checkout(path, identity, false),
        )
        .await?;
        tracing::info!(target: "wt::removal", path = %path.display(), quarantine = %quarantined.quarantine.display(),
            "retired independent clone moved aside for deletion");
        let warning = self.delete_quarantined(quarantined, cancellation).await;
        if warning.is_none() {
            tracing::info!(target: "wt::lifecycle", path = %path.display(),
                "retired independent clone removed; Rift registry unchanged");
        }
        Ok(warning)
    }

    /// Delete a directory already moved aside. Retries only `Directory not
    /// empty`, which means some process created entries after `rm` listed a
    /// directory.
    async fn delete_quarantine_directory(
        &self,
        trace: &Path,
        quarantine: &Path,
        cancellation: &CancellationToken,
    ) -> Result<(), ProcessError> {
        // The removal is already finished and reported, so its files wait
        // their turn: unbounded, these deletions kept the disk busy for over
        // an hour at a time. A quarantine whose deletion never starts is
        // taken up by a later removal's sweep.
        let _slot = crate::slots::QUARANTINE_DELETES
            .acquire(&self.config.lock_dir, None, cancellation, || {
                tracing::info!(target: "wt::removal", quarantine = %quarantine.display(),
                    "removed checkout waits for earlier deletions before its files are deleted");
            })
            .await
            .map_err(|error| match error {
                LockError::Cancelled => ProcessError::Cancelled {
                    program: "rm".into(),
                },
                error => ProcessError::Io {
                    program: "rm".into(),
                    operation: "wait for a deletion slot",
                    source: io::Error::other(error.to_string()),
                },
            })?;
        let phase = RemovalPhase::new(trace, "quarantine-delete");
        for attempt in 1..=QUARANTINE_DELETE_ATTEMPTS {
            let mut spec = quarantine_cleanup(
                &OsString::from("rm"),
                vec!["-rf".into(), "--".into(), quarantine.as_os_str().to_owned()],
            );
            spec.cwd = quarantine.parent().map(Path::to_path_buf);
            // Once recursive deletion starts, retain ownership until the process
            // exits. Cancelling halfway cannot restore an independent object store.
            let result = self
                .runner
                .bulk()
                .run_to_completion(spec, cancellation)
                .await
                .and_then(|output| output.checked("rm").map(|_| ()));
            let source = match result {
                Ok(()) => {
                    phase.finish("success");
                    return Ok(());
                }
                Err(source) => source,
            };
            // Retry only a pure ENOTEMPTY race. Any other error (permissions,
            // I/O) also leaves parents non-empty but will not clear itself.
            let not_empty = matches!(&source, ProcessError::Exit { stderr, .. }
                if stderr.lines().any(|line| !line.trim().is_empty())
                    && stderr.lines().filter(|line| !line.trim().is_empty())
                        .all(|line| line.contains("Directory not empty")));
            let retry =
                not_empty && attempt < QUARANTINE_DELETE_ATTEMPTS && !cancellation.is_cancelled();
            if !retry {
                phase.finish("error");
                return Err(source);
            }
            tracing::warn!(target: "wt::removal", quarantine = %quarantine.display(), attempt,
                "entries appeared during quarantine deletion; retrying");
            tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
        }
        unreachable!("the last attempt always returns")
    }

    async fn run_rift_create(
        &self,
        main: &Path,
        path: &Path,
        slug: &str,
        cancellation: &CancellationToken,
    ) -> Result<wt_platform::process::ProcessOutput, LifecycleError> {
        let mut spec = CommandSpec::new(self.rift_binary(cancellation).await?);
        spec.args = ["create", "--name", slug, "--into"]
            .into_iter()
            .map(OsString::from)
            .chain([path
                .parent()
                .unwrap_or(&self.config.worktree_root)
                .as_os_str()
                .to_os_string()])
            .chain([OsString::from("--copy-all")])
            .collect();
        spec.cwd = Some(main.to_path_buf());
        spec.timeout = PROCESS_TIMEOUT;
        spec.output_limit = PROCESS_OUTPUT_LIMIT;
        // Rift owns its internal postcreate hooks, so this measures its whole
        // command, not just the kernel clonefile call.
        let phase = crate::creation_trace::CreationPhase::new(path, "rift-create-including-hooks");
        let result = self.runner.heavy().run(spec, cancellation).await;
        phase.process(&result, false);
        result.map_err(|source| process_error("create Rift clone", main, source))
    }

    async fn run_rift_gc(
        &self,
        main: &Path,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        let mut spec = prioritized_rift_gc(&self.rift_binary(cancellation).await?);
        spec.cwd = Some(main.to_path_buf());
        spec.timeout = Duration::from_secs(20 * 60);
        spec.output_limit = PROCESS_OUTPUT_LIMIT;
        let output = self
            .runner
            .heavy()
            .run(spec, cancellation)
            .await
            .map_err(|source| process_error("reclaim Rift clone storage", main, source))?;
        output
            .checked("rift gc")
            .map_err(|source| process_error("reclaim Rift clone storage", main, source))?;
        Ok(())
    }

    /// Why removal keeps the branch `row`'s checkout is on instead of
    /// deleting it, as the line to print, or `None` to delete it. Every
    /// removal (CLI, TUI, cleanup, background job) asks here.
    ///
    /// A branch wt has no claim to is never deleted, `force` or not: the
    /// configured trunk, production branch or a kept-fresh base, origin's
    /// default branch, or one another worktree has checked out. A checkout
    /// that left the branch wt made it for (`gh pr close --delete-branch`
    /// switches it to the default branch) keeps its branch unless forced.
    pub async fn kept_branch(
        &self,
        row: &WorktreeRecord,
        force: bool,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, LifecycleError> {
        let branch = row.target.branch.as_str();
        if branch.is_empty() {
            return Ok(None);
        }
        let kept = |why: String| Ok(Some(format!("kept branch {branch}: {why}")));
        if let Some(why) = configured_base(
            branch,
            &self.config.base_branch,
            self.config.production_branch.as_deref(),
            &self.config.keep_fresh,
        ) {
            return kept(why.into());
        }
        let main = &self.config.main_clone;
        if let Ok(head) = self
            .checked_text(
                main,
                ["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
                cancellation,
                "read origin's default branch",
            )
            .await
            && head.trim().strip_prefix("refs/remotes/origin/") == Some(branch)
        {
            return kept("it is the repository's default branch (origin/HEAD)".into());
        }
        let inventory = self.repository.inventory(cancellation).await?;
        if let Some(other) = inventory
            .iter()
            .find(|other| other.target.branch == branch && other.target.path != row.target.path)
        {
            return kept(format!("{} has it checked out", other.target.slug()));
        }
        let (state, _) = self.read_owed(row.target.slug(), cancellation).await?;
        let recorded = state.as_ref().and_then(wt_core::recorded_branch);
        if !force && let Some(recorded) = recorded.filter(|recorded| *recorded != branch) {
            return kept(format!(
                "the checkout is on {branch}, not {recorded}, the branch wt made it for; force to delete it"
            ));
        }
        Ok(None)
    }

    async fn delete_branch(
        &self,
        main: &Path,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, LifecycleError> {
        if !self
            .ref_exists(main, &format!("refs/heads/{branch}"), cancellation)
            .await?
        {
            return Ok(false);
        }
        self.run_git(
            main,
            ["branch", "-D", branch],
            cancellation,
            "delete worktree branch",
        )
        .await?;
        Ok(true)
    }

    async fn find_live_target(
        &self,
        target: &WorktreeTarget,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeRecord, LifecycleError> {
        let inventory = self.repository.inventory(cancellation).await?;
        let requested = Path::new(&target.path);
        let expected = match fs::canonicalize(requested).await {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => requested.to_path_buf(),
            Err(source) => {
                return Err(LifecycleError::Io {
                    operation: "resolve requested target",
                    path: requested.to_path_buf(),
                    source,
                });
            }
        };
        inventory
            .into_iter()
            .find(|row| {
                row.target.slug() == target.slug() && Path::new(&row.target.path) == expected
            })
            .ok_or_else(|| {
                LifecycleError::Refused(format!(
                    "{} is not a live local worktree in the configured inventory",
                    target.slug()
                ))
            })
    }

    /// Capture the checkout's revision. Its `hazards` hold only what the
    /// capture itself found (untracked content it could not hash); callers
    /// join them to the collected hazards with `with_capture_hazards`.
    async fn capture_revision_for_row(
        &self,
        row: &WorktreeRecord,
        cancellation: &CancellationToken,
    ) -> Result<RemovalRevision, LifecycleError> {
        self.capture_revision_hashing(row, true, cancellation).await
    }

    /// Capture the way `expected` was captured, for comparing against it.
    async fn capture_revision_like(
        &self,
        row: &WorktreeRecord,
        expected: &RemovalRevision,
        cancellation: &CancellationToken,
    ) -> Result<RemovalRevision, LifecycleError> {
        self.capture_revision_hashing(row, hashes_untracked(expected), cancellation)
            .await
    }

    async fn capture_revision_hashing(
        &self,
        row: &WorktreeRecord,
        hash_untracked: bool,
        cancellation: &CancellationToken,
    ) -> Result<RemovalRevision, LifecycleError> {
        let path = Path::new(&row.target.path);
        let mut status_args = args([
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--",
        ]);
        status_args.push(".".into());
        let mut worktree_args = args(["diff", "--binary", "--no-ext-diff", "--no-textconv", "--"]);
        worktree_args.push(".".into());
        let mut index_args = args([
            "diff",
            "--cached",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--",
        ]);
        index_args.push(".".into());
        // The four reads are independent, and none takes the index lock
        // (see `git_snapshot_spec`), so they run side by side. Reading them
        // closer together also narrows what a concurrent writer can tear;
        // callers still compare two captures before trusting one.
        let (head, (status, untracked), worktree_diff, index_diff) = tokio::try_join!(
            self.git_snapshot_output(path, ["rev-parse", "--verify", "HEAD"], cancellation),
            self.git_status_snapshot(path, status_args, cancellation),
            self.git_snapshot_digest(path, worktree_args, cancellation),
            self.git_snapshot_digest(path, index_args, cancellation),
        )?;
        let head = head.stdout_text().trim().to_owned();
        if head.is_empty() {
            return Err(LifecycleError::Refused(
                "checkout HEAD could not be captured".into(),
            ));
        }
        let checkout = PathBuf::from(&row.target.path);
        let snapshot_cancellation = cancellation.clone();
        // Hashing a checkout's untracked files takes seconds, and several
        // rows are captured at once: on the runtime's small blocking pool
        // that would stall every `tokio::fs` call behind it.
        let untracked = wt_platform::blocking::run_long(move || {
            untracked_metadata(
                &checkout,
                &untracked,
                hash_untracked.then_some(UNTRACKED_HASH_BUDGET),
                &snapshot_cancellation,
            )
        })
        .await
        .map_err(|error| LifecycleError::Join(error.to_string()))?
        .map_err(|error| match error {
            UntrackedSnapshotError::Changed(message) => LifecycleError::CheckoutChanging(format!(
                "cannot safely snapshot checkout: {message}"
            )),
            UntrackedSnapshotError::Unsafe(message) => {
                LifecycleError::Refused(format!("cannot safely snapshot checkout: {message}"))
            }
        })?;
        let mut digest = Sha256::new();
        for bytes in [
            status.as_slice(),
            worktree_diff.as_slice(),
            index_diff.as_slice(),
            &untracked.metadata,
        ] {
            digest.update((bytes.len() as u64).to_be_bytes());
            digest.update(bytes);
        }
        let digest = digest.finalize();
        Ok(RemovalRevision {
            key: wt_core::worktree_target_key(&row.target),
            path: row.target.path.clone(),
            branch: row.target.branch.clone(),
            head,
            digest: if untracked.stat_only {
                format!("{STAT_ONLY_DIGEST_PREFIX}{digest:x}")
            } else {
                format!("{digest:x}")
            },
            hazards: if untracked.unhashed {
                vec![UNHASHED_UNTRACKED_HAZARD.to_owned()]
            } else {
                Vec::new()
            },
            published_base: None,
        })
    }

    async fn verify_removal_revision(
        &self,
        row: &WorktreeRecord,
        landed: bool,
        expected: &RemovalRevision,
        cancellation: &CancellationToken,
    ) -> Result<RemovalRevision, LifecycleError> {
        if let Some((reference, tip)) = expected.published_base.as_deref() {
            if !reference.starts_with("refs/heads/")
                || !matches!(tip.len(), 40 | 64)
                || !tip.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(LifecycleError::Refused(
                    "invalid published-base removal proof".into(),
                ));
            }
            // Linked worktrees can override remote.origin through worktree
            // config. Revalidate against the same object store and origin that
            // supplied the plan; Rift clones own their independent origin.
            let proof_repository = match self.backend_for(Path::new(&row.target.path)).await? {
                BackendKind::GitWorktree => self.config.main_clone.as_path(),
                BackendKind::Rift => Path::new(&row.target.path),
            };
            let advertised = self
                .run_git_raw(
                    proof_repository,
                    ["ls-remote", "--exit-code", "--refs", "origin", reference],
                    cancellation,
                    "revalidate published removal base",
                )
                .await?;
            let output = advertised.stdout_text();
            let advertised_tip = output.lines().find_map(|line| {
                line.split_once('\t')
                    .filter(|(_, name)| name == reference)
                    .map(|(oid, _)| oid)
            });
            let branch = reference.trim_start_matches("refs/heads/");
            let refusal = match advertised_tip {
                Some(oid) if advertised.status.success() && oid == tip => None,
                Some(_) if advertised.status.success() => Some(format!(
                    "published base changed: origin's {branch} moved after this removal was planned, so its landing evidence is out of date; nothing was removed; retry the removal to plan it against the current {branch}"
                )),
                // `ls-remote --exit-code` exits 2 when origin answered
                // without the ref.
                _ if advertised.status.code() == Some(2) => Some(format!(
                    "published base is gone: origin no longer has {branch}, which this removal was planned against; nothing was removed; retry the removal to plan it again"
                )),
                _ => Some(format!(
                    "published base is unavailable: origin could not be read to recheck {branch} for this removal; nothing was removed; retry once origin is reachable"
                )),
            };
            if let Some(refusal) = refusal {
                return Err(LifecycleError::Refused(refusal));
            }
        }
        let hazards = self
            .collect_removal_hazards(
                row,
                landed,
                expected
                    .published_base
                    .as_deref()
                    .map(|(_, tip)| tip.as_str()),
                cancellation,
            )
            .await?;
        // One capture, taken after every other read: the state it pins is
        // the latest one, and the hazards beside it were read no later.
        let current = self
            .capture_revision_like(row, expected, cancellation)
            .await?;
        if !same_checkout_revision(&current, expected) {
            return Err(LifecycleError::Refused(
                "checkout changed after the removal warning; review the new state before removing"
                    .into(),
            ));
        }
        if with_capture_hazards(hazards, &current) != expected.hazards {
            return Err(LifecycleError::Refused(
                "checkout or removal hazards changed after the warning; review the new state before removing".into(),
            ));
        }
        Ok(current)
    }

    async fn git_snapshot_output<const N: usize>(
        &self,
        path: &Path,
        args: [&str; N],
        cancellation: &CancellationToken,
    ) -> Result<wt_platform::process::ProcessOutput, LifecycleError> {
        self.git_snapshot_output_vec(
            path,
            args.into_iter().map(Into::into).collect(),
            cancellation,
        )
        .await
    }

    /// Fingerprint the entire stream, rather than retaining a patch that can
    /// grow with arbitrary tracked file contents. The runner still owns the
    /// timeout, cancellation, pipe draining and bounded error diagnostics.
    async fn git_snapshot_digest(
        &self,
        path: &Path,
        args: Vec<OsString>,
        cancellation: &CancellationToken,
    ) -> Result<[u8; 32], LifecycleError> {
        self.git_snapshot_stream(path, args, cancellation, |_| {})
            .await
    }

    /// The fingerprint of `git status --porcelain=v2 -z --untracked-files=all`
    /// and, from the same output, the untracked paths as NUL-terminated
    /// names. Status has already walked the tree for them; asking
    /// `git ls-files --others` walked it a second time.
    async fn git_status_snapshot(
        &self,
        path: &Path,
        args: Vec<OsString>,
        cancellation: &CancellationToken,
    ) -> Result<([u8; 32], Vec<u8>), LifecycleError> {
        let untracked = Arc::new(std::sync::Mutex::new(StatusUntracked::default()));
        let observer_untracked = untracked.clone();
        let digest = self
            .git_snapshot_stream(path, args, cancellation, move |bytes| {
                observer_untracked
                    .lock()
                    .expect("untracked list lock poisoned")
                    .feed(bytes);
            })
            .await?;
        let untracked =
            std::mem::take(&mut *untracked.lock().expect("untracked list lock poisoned"));
        if untracked.overflowed {
            return Err(LifecycleError::Process {
                operation: "capture removal revision",
                path: path.to_path_buf(),
                source: ProcessError::OutputLimit {
                    program: "git".into(),
                    stream: "stdout",
                    limit: PROCESS_OUTPUT_LIMIT,
                },
            });
        }
        Ok((digest, untracked.paths))
    }

    async fn git_snapshot_stream(
        &self,
        path: &Path,
        args: Vec<OsString>,
        cancellation: &CancellationToken,
        observe: impl Fn(&[u8]) + Send + Sync + 'static,
    ) -> Result<[u8; 32], LifecycleError> {
        let digest = Arc::new(std::sync::Mutex::new(Sha256::new()));
        let observer_digest = digest.clone();
        let mut command = git_snapshot_spec(path, args);
        command.output_limit = 8192;
        self.runner
            .run_streaming(command, cancellation, move |stream, bytes| {
                if stream == ProcessStream::Stdout {
                    observer_digest
                        .lock()
                        .expect("digest lock poisoned")
                        .update(bytes);
                    observe(bytes);
                }
            })
            .await
            .and_then(|output| output.checked("git"))
            .map_err(|source| LifecycleError::Process {
                operation: "capture removal revision",
                path: path.to_path_buf(),
                source,
            })?;
        Ok(digest
            .lock()
            .expect("digest lock poisoned")
            .clone()
            .finalize()
            .into())
    }

    async fn git_snapshot_output_vec(
        &self,
        path: &Path,
        args: Vec<OsString>,
        cancellation: &CancellationToken,
    ) -> Result<wt_platform::process::ProcessOutput, LifecycleError> {
        let mut command = git_snapshot_spec(path, args);
        command.output_limit = PROCESS_OUTPUT_LIMIT;
        self.runner
            .run(command, cancellation)
            .await
            .map_err(|source| LifecycleError::Process {
                operation: "capture removal revision",
                path: path.to_path_buf(),
                source,
            })
            .and_then(|output| {
                output
                    .checked("git")
                    .map_err(|source| LifecycleError::Process {
                        operation: "capture removal revision",
                        path: path.to_path_buf(),
                        source,
                    })
            })
    }

    /// Read every removal hazard for a confirmation. Removal checks these again
    /// under its operation lock; a displayed plan never grants later safety.
    pub async fn removal_hazards(
        &self,
        target: &WorktreeTarget,
        landed: bool,
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, LifecycleError> {
        self.removal_hazards_on(target, landed, None, cancellation)
            .await
    }

    /// [`Self::removal_hazards`] for a landing proven against `base_tip`.
    pub async fn removal_hazards_on(
        &self,
        target: &WorktreeTarget,
        landed: bool,
        base_tip: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, LifecycleError> {
        let row = self.find_live_target(target, cancellation).await?;
        self.collect_removal_hazards(&row, landed, base_tip, cancellation)
            .await
    }

    async fn guard_removal(
        &self,
        row: &WorktreeRecord,
        landed: bool,
        base_tip: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        let hazards = self
            .collect_removal_hazards(row, landed, base_tip, cancellation)
            .await?;
        if hazards.is_empty() {
            Ok(())
        } else {
            Err(LifecycleError::Refused(format!(
                "{}: {}; explicit force is required",
                row.target.slug(),
                hazards.join("; ")
            )))
        }
    }

    /// The hazards of a registration whose checkout is gone. Nothing in the
    /// checkout can be read, but what the row owes lives in the store and
    /// goes with the row all the same.
    async fn missing_checkout_hazards(
        &self,
        row: &WorktreeRecord,
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, LifecycleError> {
        let (state, owed) = self.read_owed(row.target.slug(), cancellation).await?;
        let mut hazards = vec![MISSING_CHECKOUT_HAZARD.to_owned()];
        hazards.extend(owed);
        // Its other branches' refs live on in the main clone.
        if self.config.backend == BackendKind::GitWorktree {
            hazards.extend(
                self.other_branch_hazards(
                    row,
                    state.as_ref(),
                    &self.config.main_clone,
                    false,
                    cancellation,
                )
                .await?,
            );
        }
        Ok(hazards)
    }

    /// The main clone's registration directory for `row`, found as Git
    /// finds it: the entry under `worktrees/` whose `gitdir` names the
    /// checkout. `None` when none can be read to name it.
    async fn registration_dir(
        &self,
        row: &WorktreeRecord,
        cancellation: &CancellationToken,
    ) -> Option<PathBuf> {
        let args: Vec<OsString> = vec![
            "rev-parse".into(),
            "--path-format=absolute".into(),
            "--git-common-dir".into(),
        ];
        let common = self
            .runner
            .run(git_spec(&self.config.main_clone, args), cancellation)
            .await
            .ok()
            .filter(|output| output.status.success())?
            .stdout_text();
        let checkout = Path::new(&row.target.path);
        let mut entries = fs::read_dir(Path::new(common.trim()).join("worktrees"))
            .await
            .ok()?;
        while let Some(entry) = entries.next_entry().await.ok()? {
            let Ok(pointer) = fs::read_to_string(entry.path().join("gitdir")).await else {
                continue;
            };
            if Path::new(pointer.trim_end_matches(['\r', '\n'])).parent() == Some(checkout) {
                return Some(entry.path());
            }
        }
        None
    }

    /// The branches other than its own that `row`'s checkout has been on:
    /// those its slug state records, those its HEAD reflog names, and the
    /// one checked out now, less any that another worktree has checked out
    /// and the base branches every checkout visits. A reflog name counts
    /// only while a local branch or one of origin's has it: the reflog also
    /// names commits and tags. The flag is false when the reflog exists and
    /// could not be read, or its names could not be checked, which is not
    /// "none".
    pub async fn other_branch_names(
        &self,
        row: &WorktreeRecord,
        slug_state: Option<&Value>,
        cancellation: &CancellationToken,
    ) -> Result<(BTreeSet<String>, bool), LifecycleError> {
        self.other_branch_names_among(row, slug_state, None, cancellation)
            .await
    }

    /// [`Self::other_branch_names`] against an inventory the caller already
    /// read, for a pass over many rows.
    pub async fn other_branch_names_among(
        &self,
        row: &WorktreeRecord,
        slug_state: Option<&Value>,
        inventory: Option<&[WorktreeRecord]>,
        cancellation: &CancellationToken,
    ) -> Result<(BTreeSet<String>, bool), LifecycleError> {
        let git_dir = match &row.git_dir {
            Some(git_dir) => Ok(Some(git_dir.clone())),
            // The checkout's `.git` pointer went with it, but Git keeps the
            // registration, reflog included, in the main clone until the
            // removal prunes it.
            None if checkout_missing(row).await => self
                .registration_dir(row, cancellation)
                .await
                .map(Some)
                .ok_or(()),
            None => Ok(None),
        };
        let (reflog, mut readable) = match git_dir {
            Ok(Some(git_dir)) => match fs::read(git_dir.join("logs/HEAD")).await {
                Ok(bytes) => (String::from_utf8_lossy(&bytes).into_owned(), true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (String::new(), true),
                Err(_) => (String::new(), false),
            },
            Ok(None) => (String::new(), true),
            Err(()) => (String::new(), false),
        };
        let mut names = wt_core::other_branch_names(
            slug_state.unwrap_or(&Value::Null),
            &row.target.branch,
            &wt_core::reflog_branches(&reflog),
        );
        if names.is_empty() {
            return Ok((names, readable));
        }
        let base = self.config.base_branch.as_str();
        names.remove(base.strip_prefix("origin/").unwrap_or(base));
        for kept in &self.config.keep_fresh {
            names.remove(kept.strip_prefix("origin/").unwrap_or(kept));
        }
        if !names.is_empty() {
            let read;
            let inventory = match inventory {
                Some(inventory) => inventory,
                None => {
                    read = self.repository.inventory(cancellation).await?;
                    &read
                }
            };
            for other in inventory {
                if other.target != row.target {
                    names.remove(&other.target.branch);
                }
            }
        }
        let recorded: BTreeSet<String> =
            wt_core::stored_other_branches(slug_state.unwrap_or(&Value::Null))
                .into_iter()
                .map(|other| other.branch)
                .collect();
        let unproven: Vec<String> = names
            .iter()
            .filter(|name| **name != row.target.branch && !recorded.contains(*name))
            .cloned()
            .collect();
        if !unproven.is_empty() {
            // A checkout that is gone left its refs in the main clone.
            let checkout = Path::new(&row.target.path);
            let repository = if fs::try_exists(checkout).await.unwrap_or(false) {
                checkout
            } else {
                self.config.main_clone.as_path()
            };
            let mut args: Vec<OsString> = vec!["for-each-ref".into(), "--format=%(refname)".into()];
            for name in &unproven {
                args.push(format!("refs/heads/{name}").into());
                args.push(format!("refs/remotes/origin/{name}").into());
            }
            let listed = self
                .runner
                .run(git_spec(repository, args), cancellation)
                .await
                .ok()
                .filter(|output| output.status.success() && !output.stdout_truncated)
                .map(|output| output.stdout_text());
            let refs: BTreeSet<&str> = listed.as_deref().unwrap_or_default().lines().collect();
            readable &= listed.is_some();
            for name in unproven {
                if !refs.contains(format!("refs/heads/{name}").as_str())
                    && !refs.contains(format!("refs/remotes/origin/{name}").as_str())
                {
                    names.remove(&name);
                }
            }
        }
        Ok((names, readable))
    }

    /// Hazards for the worktree's other branches (see
    /// [`wt_core::other_branch_names`]). A pull request on one has no row,
    /// so removing the worktree would leave it with nobody watching: an open
    /// one, or one nothing recent vouches against, keeps the worktree.
    /// `unpushed` also holds commits such a branch has nowhere else, and the
    /// recorded branch's while the checkout sits on another.
    async fn other_branch_hazards(
        &self,
        row: &WorktreeRecord,
        slug_state: Option<&Value>,
        repository: &Path,
        unpushed: bool,
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, LifecycleError> {
        let (names, readable) = self
            .other_branch_names(row, slug_state, cancellation)
            .await?;
        let mut hazards = Vec::new();
        if !readable {
            hazards.push(UNREADABLE_BRANCH_HISTORY_HAZARD.to_owned());
        }
        let state = slug_state.unwrap_or(&Value::Null);
        let recorded = wt_core::recorded_branch(state).unwrap_or(&row.target.branch);
        let stored = wt_core::stored_other_branches(state);
        let now = now_ms();
        let mut check_unpushed = Vec::new();
        if unpushed && recorded != row.target.branch {
            check_unpushed.push(recorded.to_owned());
        }
        for branch in &names {
            let on_origin = self
                .ref_exists(
                    repository,
                    &format!("refs/remotes/origin/{branch}"),
                    cancellation,
                )
                .await?;
            let verdict = stored
                .iter()
                .find(|other| &other.branch == branch)
                .map_or(wt_core::OtherPrVerdict::Unknown, |other| other.verdict(now));
            match verdict {
                wt_core::OtherPrVerdict::Open(number) => {
                    let exists = on_origin
                        || self
                            .ref_exists(repository, &format!("refs/heads/{branch}"), cancellation)
                            .await?;
                    hazards.push(wt_core::open_pr_hazard(
                        branch,
                        number,
                        (*branch == row.target.branch).then_some(recorded),
                        exists,
                    ));
                }
                // A branch origin never had cannot be a pull request's head.
                wt_core::OtherPrVerdict::Unknown if on_origin => {
                    hazards.push(wt_core::unknown_pr_hazard(branch));
                }
                _ => {}
            }
            if unpushed && *branch != row.target.branch {
                check_unpushed.push(branch.clone());
            }
        }
        for branch in check_unpushed {
            let local = format!("refs/heads/{branch}");
            if !self.ref_exists(repository, &local, cancellation).await? {
                continue;
            }
            match self
                .count_commits_beyond(
                    repository,
                    &[&local],
                    &["HEAD"],
                    Some("--remotes"),
                    cancellation,
                )
                .await?
            {
                Some(0) => {}
                Some(count) => {
                    let tip = self
                        .checked_text(
                            repository,
                            ["rev-parse", "--verify", local.as_str()],
                            cancellation,
                            "read other branch tip",
                        )
                        .await?;
                    hazards.push(unpushed_branch_hazard(count, &branch, tip.trim()));
                }
                None => hazards.push(format!("could not verify pushed state of branch {branch}")),
            }
        }
        Ok(hazards)
    }

    async fn collect_removal_hazards(
        &self,
        row: &WorktreeRecord,
        landed: bool,
        base_tip: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, LifecycleError> {
        let mut hazards = Vec::new();
        let status = self.repository.status(row, cancellation).await?;
        if status.dirty {
            hazards.push(UNCOMMITTED_HAZARD.to_owned());
        }
        // Commits a stopped rebase already replayed exist only on its
        // detached HEAD, which removal would discard.
        if wt_vcs::operation_in_progress(row.git_dir.as_deref()).await {
            hazards.push(IN_PROGRESS_HAZARD.to_owned());
        }
        let slug = row.target.slug().to_owned();
        let (state, owed) = self.read_owed(&slug, cancellation).await?;
        // A check not yet discharged, a wake its session asked for and a
        // step that came due are promises to come back. They leave the live
        // row with the worktree, so cleanup leaves the worktree until they
        // are kept.
        hazards.extend(owed);
        // Landing evidence covers what was pushed and merged. Commits beyond
        // the branch's own origin ref exist only here, landed or not, so a
        // planning-time `landed` claim never authorizes discarding them.
        let unpushed = if landed {
            self.commits_beyond_origin_branch(row, state.as_ref(), base_tip, cancellation)
                .await?
        } else {
            self.unpushed_count(row, state.as_ref(), cancellation)
                .await?
        };
        match unpushed {
            Some(0) => {}
            Some(count) => hazards.push(unpushed_hazard(count)),
            None => hazards.push("could not verify pushed state".to_owned()),
        }
        // A linked worktree's branches live in the main clone's shared
        // database and survive it. An independent clone owns its refs, so
        // deleting it deletes every branch and stash it alone holds, and
        // that check covers the unpushed commits of every branch.
        let clone = self.backend_for(Path::new(&row.target.path)).await? == BackendKind::Rift;
        hazards.extend(
            self.other_branch_hazards(
                row,
                state.as_ref(),
                Path::new(&row.target.path),
                !clone,
                cancellation,
            )
            .await?,
        );
        if clone {
            match self.clone_only_ref_hazards(row, cancellation).await? {
                Some(found) => hazards.extend(found),
                None => hazards.push(UNVERIFIED_CLONE_REFS_HAZARD.to_owned()),
            }
        }
        Ok(hazards)
    }

    /// Hazards for the branches and stashes, other than the checked-out
    /// branch, that only this independent clone holds: their commits are on
    /// none of its remote-tracking refs and the main clone does not keep
    /// them either. `None` when Git could not answer, which is not safety.
    async fn clone_only_ref_hazards(
        &self,
        row: &WorktreeRecord,
        cancellation: &CancellationToken,
    ) -> Result<Option<Vec<String>>, LifecycleError> {
        let path = Path::new(&row.target.path);
        let main = self.config.main_clone.as_path();
        let Some(listed) = self
            .git_lines(
                path,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    "refs/heads",
                ],
                None,
                cancellation,
            )
            .await?
        else {
            return Ok(None);
        };
        let mut branches = Vec::new();
        for line in &listed {
            let Some((sha, name)) = line
                .split_once(' ')
                .and_then(|(sha, name)| Some((sha, name.strip_prefix("refs/heads/")?)))
            else {
                return Ok(None);
            };
            // The checked-out branch is judged above, against its own base.
            // Its restack backups are earlier copies of that same work, kept
            // as recovery aids; they go with the checkout as the branch does.
            // Another branch's backup, or an unrecognized name, is not ours
            // to discard.
            if name != row.target.branch
                && wt_vcs::backup_owner(name) != Some(row.target.branch.as_str())
            {
                branches.push((sha, name));
            }
        }
        let Some(stashes) = self
            .git_lines(path, &["stash", "list", "--format=%H"], None, cancellation)
            .await?
        else {
            return Ok(None);
        };
        let tips = branches
            .iter()
            .map(|(sha, _)| *sha)
            .chain(stashes.iter().map(String::as_str))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        match self
            .count_commits_beyond(path, &tips, &[], Some("--remotes"), cancellation)
            .await?
        {
            None => return Ok(None),
            Some(0) => return Ok(Some(Vec::new())),
            Some(_) => {}
        }
        // The clone copied the main clone's local branches and stashes; one
        // the main clone still holds is not lost with this checkout.
        let Some(checked) = self
            .git_lines(
                main,
                &["cat-file", "--batch-check"],
                Some(
                    tips.iter()
                        .flat_map(|tip| [tip, "\n"])
                        .collect::<String>()
                        .into_bytes(),
                ),
                cancellation,
            )
            .await?
        else {
            return Ok(None);
        };
        if checked.len() != tips.len() {
            return Ok(None);
        }
        let in_main = tips
            .iter()
            .zip(&checked)
            .filter(|(_, line)| !line.ends_with(" missing"))
            .map(|(tip, _)| *tip)
            .collect::<Vec<_>>();
        let mut kept = std::collections::BTreeSet::new();
        match self
            .count_commits_beyond(main, &in_main, &[], Some("--all"), cancellation)
            .await?
        {
            None => return Ok(None),
            Some(0) => kept.extend(in_main.iter().copied()),
            Some(_) => {
                for tip in &in_main {
                    match self
                        .count_commits_beyond(main, &[tip], &[], Some("--all"), cancellation)
                        .await?
                    {
                        None => return Ok(None),
                        Some(0) => {
                            kept.insert(*tip);
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        let mut lone_stashes = stashes
            .iter()
            .map(String::as_str)
            .filter(|sha| !kept.contains(sha))
            .collect::<Vec<_>>();
        if !lone_stashes.is_empty() {
            // Only the newest stash is reachable from `refs/stash`.
            let Some(main_stashes) = self
                .git_lines(main, &["stash", "list", "--format=%H"], None, cancellation)
                .await?
            else {
                return Ok(None);
            };
            lone_stashes.retain(|sha| !main_stashes.iter().any(|kept| kept == sha));
        }
        let kept = kept.into_iter().collect::<Vec<_>>();
        let mut hazards = Vec::new();
        for (sha, name) in branches {
            if kept.contains(&sha) {
                continue;
            }
            match self
                .count_commits_beyond(path, &[sha], &kept, Some("--remotes"), cancellation)
                .await?
            {
                None => return Ok(None),
                Some(0) => {}
                Some(count) => hazards.push(unpushed_branch_hazard(count, name, sha)),
            }
        }
        if let Some(latest) = lone_stashes.first() {
            hazards.push(stash_hazard(lone_stashes.len(), latest));
        }
        Ok(Some(hazards))
    }

    /// Stdout lines of a read-only Git query, or `None` when Git refused it.
    async fn git_lines(
        &self,
        cwd: &Path,
        args: &[&str],
        input: Option<Vec<u8>>,
        cancellation: &CancellationToken,
    ) -> Result<Option<Vec<String>>, LifecycleError> {
        let mut spec = git_spec(cwd, args.iter().map(OsString::from).collect());
        spec.input = input;
        let output = self
            .runner
            .run(spec, cancellation)
            .await
            .map_err(|source| process_error("read local refs", cwd, source))?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8(output.stdout)
            .ok()
            .map(|text| text.lines().map(str::to_owned).collect()))
    }

    /// Count commits on HEAD that the branch's origin ref lacks. A branch
    /// with no origin ref (deleted after merge, or local-only) relies on the
    /// caller's landing proof and counts as zero here.
    /// An existing branch adopted into a worktree forked from somewhere wt
    /// never saw. Its merge base with the configured base is where its own
    /// work starts; without that record nothing could later tell its commits
    /// from the base's. A base that cannot be read leaves it unrecorded.
    async fn anchor_adopted_branch(
        &self,
        slug: &str,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        let configured = self.config.base_branch.as_str();
        let base_branch = configured.strip_prefix("origin/").unwrap_or(configured);
        let mut anchor = None;
        for reference in [
            format!("refs/remotes/origin/{base_branch}"),
            format!("refs/heads/{base_branch}"),
        ] {
            if !self.ref_exists(path, &reference, cancellation).await? {
                continue;
            }
            let found = self
                .runner
                .run(
                    git_spec(
                        path,
                        ["merge-base", reference.as_str(), "HEAD"]
                            .into_iter()
                            .map(OsString::from)
                            .collect(),
                    ),
                    cancellation,
                )
                .await
                .map_err(|source| {
                    process_error("record adopted branch fork point", path, source)
                })?;
            if found.status.success() {
                anchor = Some(found.stdout_text().trim().to_owned());
            }
            break;
        }
        let Some(anchor) = anchor.filter(|anchor| !anchor.is_empty()) else {
            return Ok(());
        };
        let slug = slug.to_owned();
        let base_branch = base_branch.to_owned();
        self.mutate_store(cancellation, move |store| {
            store
                .set_slug_base(&slug, Some((&base_branch, Some(&anchor))))
                .map(|_| ())
        })
        .await
    }

    async fn commits_beyond_origin_branch(
        &self,
        row: &WorktreeRecord,
        state: Option<&Value>,
        base_tip: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<Option<u32>, LifecycleError> {
        let path = Path::new(&row.target.path);
        let origin_branch = format!("refs/remotes/origin/{}", row.target.branch);
        // A merged branch is usually deleted on origin, and after a squash
        // nothing local says which commits it held. Nothing can be counted
        // here then: the caller's landing proof is what ties this HEAD to
        // the merged head, and the removal witness refuses a HEAD that moved
        // since.
        if row.target.branch.is_empty()
            || !self.ref_exists(path, &origin_branch, cancellation).await?
        {
            return Ok(Some(0));
        }
        let count = self
            .unpushed_beyond(row, state, &origin_branch, true, cancellation)
            .await?;
        let Some(beyond) = count.filter(|count| *count > 0) else {
            return Ok(count);
        };
        let read = |args: Vec<String>| async move {
            let spec = git_spec(path, args.into_iter().map(OsString::from).collect());
            let output = self.runner.run(spec, cancellation).await.ok()?;
            (!output.stdout_truncated).then(|| wt_vcs::GitRead {
                code: output.status.code(),
                stdout: output.stdout_text(),
            })
        };
        // A branch that moved after its last push (rebased onto a newer
        // base, or with the base merged in) holds commits origin never saw
        // under these names. They are nothing to lose when each is a copy of
        // a commit the pushed branch has, or came from the base as origin
        // had it. This needs no claim from the caller: both sides are refs
        // origin gave.
        let configured = self.config.base_branch.as_str();
        let origin_base = format!(
            "refs/remotes/origin/{}",
            configured.strip_prefix("origin/").unwrap_or(configured)
        );
        if self.ref_exists(path, &origin_base, cancellation).await?
            && matches!(
                wt_vcs::published_head_holds_everything(&origin_branch, "HEAD", &origin_base, read)
                    .await,
                wt_vcs::BeyondBase::Nothing(_)
            )
        {
            return Ok(Some(0));
        }
        let Some(tip) = base_tip else {
            return Ok(Some(beyond));
        };
        // A branch rebased after its pull request merged holds local commits
        // whose changes the base already has. They count for nothing only
        // when the advertised base provably holds all of it; a failed read
        // proves nothing and keeps the plain count.
        let held = wt_vcs::base_holds_everything(tip, "HEAD", Some(&origin_branch), read).await;
        Ok(Some(match held {
            wt_vcs::BeyondBase::Nothing(_) => 0,
            wt_vcs::BeyondBase::Commits(unmatched) => unmatched,
            wt_vcs::BeyondBase::Unknown => beyond,
        }))
    }

    /// What removal would lose of the commits `HEAD` has beyond `known`
    /// (`pushed`: it is the branch's own origin ref):
    /// [`wt_vcs::unpushed_beyond`] against origin's refs, the same rule
    /// `wt ls --json` counts `unpushed` by.
    async fn unpushed_beyond(
        &self,
        row: &WorktreeRecord,
        state: Option<&Value>,
        known: &str,
        pushed: bool,
        cancellation: &CancellationToken,
    ) -> Result<Option<u32>, LifecycleError> {
        let path = Path::new(&row.target.path);
        let recorded = state
            .and_then(|v| v.get("baseBranch"))
            .and_then(Value::as_str);
        let origin = pushed
            .then(|| known.to_owned())
            .into_iter()
            .chain(wt_vcs::origin_base_refs(
                recorded,
                &self.config.base_branch,
                &row.target.branch,
            ))
            .collect::<Vec<_>>();
        let read = |args: Vec<String>| async move {
            let spec = git_spec(path, args.into_iter().map(OsString::from).collect());
            let output = self.runner.run(spec, cancellation).await.ok()?;
            (!output.stdout_truncated).then(|| wt_vcs::GitRead {
                code: output.status.code(),
                stdout: output.stdout_text(),
            })
        };
        let count = wt_vcs::unpushed_beyond(known, &origin, read).await;
        if cancellation.is_cancelled() {
            return Err(LifecycleError::Cancelled);
        }
        Ok(count.map(|count| u32::try_from(count).unwrap_or(u32::MAX)))
    }

    /// Count the commits reachable from `tips` in `cwd` that none of `known`
    /// reaches, nor any ref `known_refs` selects (`--remotes` or `--all`).
    /// Every unpushed-commit check counts through here. `None` when Git
    /// could not count, which callers must not read as zero.
    async fn count_commits_beyond(
        &self,
        cwd: &Path,
        tips: &[&str],
        known: &[&str],
        known_refs: Option<&'static str>,
        cancellation: &CancellationToken,
    ) -> Result<Option<u32>, LifecycleError> {
        let mut args = vec![OsString::from("rev-list"), OsString::from("--count")];
        if let Some(selector) = known_refs {
            args.extend([OsString::from("--not"), OsString::from(selector)]);
        }
        args.push(OsString::from("--stdin"));
        // Revisions go through stdin: a clone can hold more branches than an
        // argument list fits, and stdin revisions cannot be read as options.
        let mut input = String::new();
        for tip in tips {
            input.push_str(tip);
            input.push('\n');
        }
        for revision in known {
            input.push('^');
            input.push_str(revision);
            input.push('\n');
        }
        let mut spec = git_spec(cwd, args);
        spec.input = Some(input.into_bytes());
        let count = self
            .runner
            .run(spec, cancellation)
            .await
            .map_err(|source| process_error("count unpushed commits", cwd, source))?;
        if !count.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8_lossy(&count.stdout)
            .trim()
            .parse::<u32>()
            .ok())
    }

    #[cfg(test)]
    async fn read_slug_state(
        &self,
        slug: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<Value>, LifecycleError> {
        Ok(self.read_owed(slug, cancellation).await?.0)
    }

    /// What the store holds that removing `slug` would drop: its entry, and
    /// a hazard for each thing the worktree still owes
    /// ([`wt_core::owes_anything`]).
    async fn read_owed(
        &self,
        slug: &str,
        cancellation: &CancellationToken,
    ) -> Result<(Option<Value>, Vec<String>), LifecycleError> {
        let path = self.config.state.path.clone();
        let identity = self.config.state.identity.clone();
        let slug = slug.to_owned();
        if cancellation.is_cancelled() {
            return Err(LifecycleError::Cancelled);
        }
        tokio::task::spawn_blocking(move || {
            let mut store = Store::open_read_only(path, identity)?;
            let state = store.read_slug_state(&slug)?;
            let created_at = state
                .as_ref()
                .and_then(|state| state.get("createdAt"))
                .and_then(Value::as_str);
            let record = state
                .as_ref()
                .and_then(|state| wt_core::parse_work_status(&state["work"]));
            let watches =
                wt_core::owed::row_watches(&store.list_watches(Some(&slug))?, &slug, created_at);
            let due = wt_core::owed::row_due(&store.list_owed(Some(&slug))?, &slug, created_at);
            // Times read in the zone of whoever set the first of them.
            let utc_offset_minutes = watches
                .first()
                .map(|watch| watch.utc_offset_minutes)
                .or_else(|| due.first().map(|step| step.utc_offset_minutes))
                .unwrap_or(0);
            let owed = wt_core::owed_hazards(
                record.as_ref(),
                &watches,
                &due,
                wt_core::watch::LocalClock {
                    now_ms: now_ms(),
                    utc_offset_minutes,
                },
            );
            Ok::<_, StoreError>((state, owed))
        })
        .await
        .map_err(|error| LifecycleError::Join(error.to_string()))?
        .map_err(Into::into)
    }

    async fn unpushed_count(
        &self,
        row: &WorktreeRecord,
        state: Option<&Value>,
        cancellation: &CancellationToken,
    ) -> Result<Option<u32>, LifecycleError> {
        let path = Path::new(&row.target.path);
        let origin_branch = format!("refs/remotes/origin/{}", row.target.branch);
        // Fully qualified refs: a local branch named `origin/<x>` must not
        // stand in for the remote-tracking ref.
        let pushed = self.ref_exists(path, &origin_branch, cancellation).await?;
        let base = if pushed {
            origin_branch
        } else {
            let recorded_sha = state.and_then(|v| v.get("baseSha")).and_then(Value::as_str);
            let recorded_branch = state
                .and_then(|v| v.get("baseBranch"))
                .and_then(Value::as_str);
            if let Some(sha) = recorded_sha {
                sha.to_owned()
            } else if let Some(branch) = recorded_branch {
                format!("refs/remotes/origin/{branch}")
            } else {
                let remote_base = format!("refs/remotes/origin/{}", self.config.base_branch);
                let local_base = format!("refs/heads/{}", self.config.base_branch);
                if self.ref_exists(path, &remote_base, cancellation).await? {
                    remote_base
                } else if self.ref_exists(path, &local_base, cancellation).await? {
                    local_base
                } else {
                    return Ok(None);
                }
            }
        };
        self.unpushed_beyond(row, state, &base, pushed, cancellation)
            .await
    }

    async fn run_destroy_hook(
        &self,
        path: &Path,
        slug: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        let Some(command) = &self.config.destroy_command else {
            return Ok(());
        };
        let expanded = command
            .replace("{{path}}", &path.to_string_lossy())
            .replace("{{slug}}", slug);
        let mut spec = CommandSpec::new(self.config.shell.clone());
        spec.args = vec!["-lc".into(), expanded.into()];
        spec.cwd = Some(path.to_path_buf());
        spec.timeout = Duration::from_secs(5 * 60);
        let output = self
            .runner
            .heavy()
            .run(spec, cancellation)
            .await
            .map_err(|source| process_error("run destroy command", path, source))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(process_error(
                "run destroy command",
                path,
                output.checked("shell").unwrap_err(),
            ))
        }
    }

    async fn run_external<const N: usize>(
        &self,
        program: &OsString,
        cwd: &Path,
        args: [&str; N],
        cancellation: &CancellationToken,
        operation: &'static str,
    ) -> Result<(), LifecycleError> {
        let mut spec = CommandSpec::new(program.clone()).args(args);
        spec.cwd = Some(cwd.to_path_buf());
        spec.timeout = PROCESS_TIMEOUT;
        spec.output_limit = PROCESS_OUTPUT_LIMIT;
        let output = self
            .runner
            .run(spec, cancellation)
            .await
            .map_err(|source| process_error(operation, cwd, source))?;
        output
            .checked(program)
            .map(|_| ())
            .map_err(|source| process_error(operation, cwd, source))
    }
}

/// The reason `git worktree add` locks a worktree with while creating it.
const GIT_ADD_LOCK_REASON: &str = "initializing";

/// The lock reason of the worktree at `path` in `git worktree list
/// --porcelain -z` output. A lock with no reason reads as the empty string.
fn porcelain_lock_reason(listed: &[u8], path: &Path) -> Option<String> {
    let mut current = false;
    for line in listed.split(|byte| *byte == 0) {
        let line = String::from_utf8_lossy(line);
        if let Some(listed_path) = line.strip_prefix("worktree ") {
            current = Path::new(listed_path) == path;
        } else if current && let Some(rest) = line.strip_prefix("locked") {
            return Some(rest.trim_start().to_owned());
        }
    }
    None
}

fn git_spec(cwd: &Path, args: Vec<OsString>) -> CommandSpec {
    let mut spec = CommandSpec::new("git");
    spec.args = args;
    spec.cwd = Some(cwd.to_path_buf());
    spec.env = vec![
        ("GIT_OPTIONAL_LOCKS".into(), Some("0".into())),
        ("GIT_TERMINAL_PROMPT".into(), Some("0".into())),
        ("LC_ALL".into(), Some("C".into())),
    ];
    spec.timeout = PROCESS_TIMEOUT;
    spec.output_limit = PROCESS_OUTPUT_LIMIT;
    spec
}

/// Whether stopping the dev server failed in the project's `stop_command`
/// itself, after wt had ended the server's session: the hook exited with an
/// error, or ran past its time limit. A hook that hangs keeps a worktree as
/// surely as one that fails. Every other stop error (the session could not
/// be ended, the port record could not be read) is wt not knowing whether
/// the server still runs, which `--force` does not decide.
fn dev_stop_hook_failed(error: &LifecycleError) -> bool {
    matches!(
        error,
        LifecycleError::Dev(
            wt_dev::DevServerError::StopCommandFailed { .. }
                | wt_dev::DevServerError::Process(ProcessError::Timeout { .. })
        )
    )
}

/// What a failed dev-server stop said, cut to the hook's last lines: its
/// output can be a whole teardown log, and the end is where it failed.
fn dev_stop_failure(error: &LifecycleError) -> String {
    let LifecycleError::Dev(wt_dev::DevServerError::StopCommandFailed { output, .. }) = error
    else {
        return format!("it did not finish ({error})");
    };
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return "it exited with an error and printed nothing".into();
    }
    lines[lines.len().saturating_sub(5)..].join(" | ")
}

fn lock_error(error: LockError) -> LifecycleError {
    match error {
        LockError::Cancelled => LifecycleError::Cancelled,
        error => LifecycleError::Lock(error),
    }
}

fn process_error(operation: &'static str, path: &Path, source: ProcessError) -> LifecycleError {
    LifecycleError::Process {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

/// Suffixes wt appends to a slug to name a worktree's tmux sessions.
const SESSION_SUFFIXES: [&str; 7] = [
    "-opencode",
    "-codex",
    "-pi",
    "-action",
    "-shell",
    "-diff",
    "-dev",
];

/// The existing worktree whose session names `slug` would collide with:
/// tmux names are flat, so worktree `x-codex` is also `x`'s Codex slot, and
/// stopping or recycling one would hit the other.
fn session_name_collision(root: &Path, slug: &str) -> Option<String> {
    SESSION_SUFFIXES.iter().find_map(|suffix| {
        let shorter = slug.strip_suffix(suffix).filter(|rest| !rest.is_empty());
        let longer = format!("{slug}{suffix}");
        shorter
            .map(str::to_owned)
            .into_iter()
            .chain([longer])
            .find(|other| root.join(other).is_dir())
    })
}

fn validate_slug(slug: &str) -> Result<(), LifecycleError> {
    if slug.is_empty()
        || slug == "."
        || slug == ".."
        || slug.contains('/')
        || slug.contains('\\')
        || slug.chars().any(char::is_control)
    {
        return Err(LifecycleError::Invalid(format!(
            "unsafe worktree slug {slug:?}"
        )));
    }
    Ok(())
}

fn valid_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn truncate_slug(slug: String, limit: usize) -> String {
    if slug.chars().count() <= limit {
        return slug;
    }
    let cut = slug
        .char_indices()
        .take_while(|(index, _)| *index <= limit)
        .filter(|(_, ch)| *ch == '-')
        .map(|(index, _)| index)
        .last();
    let byte_end = cut
        .filter(|index| slug[..*index].chars().count() >= limit / 2)
        .unwrap_or_else(|| {
            slug.char_indices()
                .nth(limit)
                .map_or(slug.len(), |(index, _)| index)
        });
    slug[..byte_end].to_owned()
}

/// Git still registers this linked worktree, but its checkout is gone.
pub async fn checkout_missing(row: &WorktreeRecord) -> bool {
    !row.is_main
        && row.kind == wt_vcs::RepositoryKind::LinkedWorktree
        && row.prunable
        && matches!(fs::try_exists(&row.target.path).await, Ok(false))
}

async fn canonicalize(path: &Path, operation: &'static str) -> Result<PathBuf, LifecycleError> {
    fs::canonicalize(path)
        .await
        .map_err(|source| LifecycleError::Io {
            operation,
            path: path.to_path_buf(),
            source,
        })
}

const MAX_UNTRACKED_FILES: usize = 4096;

fn same_checkout_revision(current: &RemovalRevision, expected: &RemovalRevision) -> bool {
    current.key == expected.key
        && current.path == expected.path
        && current.branch == expected.branch
        && current.head == expected.head
        && current.digest == expected.digest
}

fn args<const N: usize>(values: [&str; N]) -> Vec<OsString> {
    values.into_iter().map(Into::into).collect()
}

/// Join the hazards a capture found to the ones collected beside it.
fn with_capture_hazards(mut hazards: Vec<String>, capture: &RemovalRevision) -> Vec<String> {
    hazards.extend(capture.hazards.iter().cloned());
    hazards
}

/// A read-only Git command of a revision capture. Status and diff refresh
/// the index in memory either way; without optional locks they do not also
/// take `index.lock` to write that refresh back, so captures neither queue
/// behind each other nor make a concurrent `git` in the checkout fail on
/// the lock. The output is the same.
fn git_snapshot_spec(path: &Path, args: Vec<OsString>) -> CommandSpec {
    let mut command = CommandSpec::new("git");
    command.args = args;
    command.cwd = Some(path.to_path_buf());
    command.env = vec![("GIT_OPTIONAL_LOCKS".into(), Some("0".into()))];
    command.timeout = Duration::from_secs(30);
    command
}

/// The untracked paths in a `git status --porcelain=v2 -z` stream, kept as
/// `git ls-files --others -z` prints them: each name followed by a NUL.
#[derive(Default)]
struct StatusUntracked {
    /// The record being read, which a chunk boundary may split.
    record: Vec<u8>,
    /// The next record is the second path of a rename or copy entry. It has
    /// no prefix of its own, so it must not be read as one.
    original_path_next: bool,
    paths: Vec<u8>,
    /// More names than a capture retains; the caller refuses the capture.
    overflowed: bool,
}

impl StatusUntracked {
    fn feed(&mut self, mut bytes: &[u8]) {
        while let Some(end) = bytes.iter().position(|byte| *byte == 0) {
            self.record.extend_from_slice(&bytes[..end]);
            bytes = &bytes[end + 1..];
            if self.original_path_next {
                self.original_path_next = false;
            } else if self.record.starts_with(b"2 ") {
                self.original_path_next = true;
            } else if let Some(path) = self.record.strip_prefix(b"? ") {
                if self.paths.len() + path.len() + 1 > PROCESS_OUTPUT_LIMIT {
                    self.overflowed = true;
                } else {
                    self.paths.extend_from_slice(path);
                    self.paths.push(0);
                }
            }
            self.record.clear();
        }
        self.record.extend_from_slice(bytes);
    }
}

fn hashes_untracked(revision: &RemovalRevision) -> bool {
    !revision.digest.starts_with(STAT_ONLY_DIGEST_PREFIX)
}

const UNTRACKED_HASH_BUDGET: Duration = Duration::from_secs(30);

#[derive(Debug)]
enum UntrackedSnapshotError {
    /// A file vanished or changed size mid-read.
    Changed(String),
    Unsafe(String),
}

impl From<String> for UntrackedSnapshotError {
    fn from(message: String) -> Self {
        Self::Unsafe(message)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct UntrackedSnapshot {
    metadata: Vec<u8>,
    /// Some entry is pinned by name and stat data only.
    unhashed: bool,
    /// No file contents were read at all.
    stat_only: bool,
}

/// Fingerprint the untracked set: every entry by name, size, mtime and mode,
/// plus file contents and symlink targets. Contents are read only within
/// `hash_budget` and `MAX_UNTRACKED_FILES`; past either, and with no budget,
/// the whole set is pinned by stat data alone, so the result never depends
/// on where the clock ran out. An entry that is neither a file nor a symlink
/// (a nested repository, a socket, a FIFO) is always pinned that way.
fn untracked_metadata(
    checkout: &Path,
    paths: &[u8],
    hash_budget: Option<Duration>,
    cancellation: &CancellationToken,
) -> Result<UntrackedSnapshot, UntrackedSnapshotError> {
    let mut entries = paths
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect::<Vec<_>>();
    entries.sort();
    let deadline = hash_budget
        .filter(|_| entries.len() <= MAX_UNTRACKED_FILES)
        .map(|budget| std::time::Instant::now() + budget);
    if deadline.is_some()
        && let Some(snapshot) = untracked_entries(checkout, &entries, deadline, cancellation)?
    {
        return Ok(snapshot);
    }
    untracked_entries(checkout, &entries, None, cancellation)?
        .ok_or_else(|| UntrackedSnapshotError::Unsafe("untracked snapshot timed out".into()))
}

/// One pass over the sorted entries, reading contents until `deadline` or
/// not at all without one. `None` means the deadline passed.
fn untracked_entries(
    checkout: &Path,
    entries: &[Vec<u8>],
    deadline: Option<std::time::Instant>,
    cancellation: &CancellationToken,
) -> Result<Option<UntrackedSnapshot>, UntrackedSnapshotError> {
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let cancelled = || {
        if cancellation.is_cancelled() {
            Err("untracked snapshot cancelled".to_owned())
        } else {
            Ok(())
        }
    };
    let out_of_time = || deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline);
    let mut result = Vec::new();
    let mut unhashed = deadline.is_none();
    for relative in entries {
        cancelled()?;
        if out_of_time() {
            return Ok(None);
        }
        let relative_path = git_path_from_bytes(relative)?;
        if relative_path.is_absolute()
            || relative_path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return Err(UntrackedSnapshotError::Unsafe(
                "Git reported an untracked path outside the checkout".into(),
            ));
        }
        let full_path = checkout.join(relative_path);
        let metadata = std::fs::symlink_metadata(&full_path).map_err(|error| {
            let message = format!("stat {}: {error}", full_path.display());
            if error.kind() == std::io::ErrorKind::NotFound {
                UntrackedSnapshotError::Changed(message)
            } else {
                UntrackedSnapshotError::Unsafe(message)
            }
        })?;
        let modified = metadata
            .modified()
            .map_err(|error| format!("read mtime for {}: {error}", full_path.display()))?;
        let modified_ns = modified
            .duration_since(UNIX_EPOCH)
            .map_err(|_| format!("mtime predates Unix epoch: {}", full_path.display()))?
            .as_nanos();
        result.extend_from_slice(&(relative.len() as u64).to_be_bytes());
        result.extend_from_slice(relative);
        result.extend_from_slice(&metadata.len().to_be_bytes());
        result.extend_from_slice(&modified_ns.to_be_bytes());
        #[cfg(unix)]
        result.extend_from_slice(&metadata.mode().to_be_bytes());
        if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(&full_path)
                .map_err(|error| format!("read symlink {}: {error}", full_path.display()))?;
            let target = os_path_bytes(target.as_os_str());
            result.extend_from_slice(&(target.len() as u64).to_be_bytes());
            result.extend_from_slice(target);
        } else if !metadata.is_file() {
            unhashed = true;
        } else if deadline.is_some() {
            let mut file = std::fs::File::open(&full_path)
                .map_err(|error| format!("read {}: {error}", full_path.display()))?;
            let mut digest = Sha256::new();
            let mut buffer = [0; 64 * 1024];
            let mut total = 0u64;
            loop {
                cancelled()?;
                if out_of_time() {
                    return Ok(None);
                }
                let read = file
                    .read(&mut buffer)
                    .map_err(|error| format!("read {}: {error}", full_path.display()))?;
                if read == 0 {
                    break;
                }
                total += read as u64;
                digest.update(&buffer[..read]);
            }
            if total != metadata.len() {
                return Err(UntrackedSnapshotError::Changed(format!(
                    "{} changed while its removal snapshot was captured",
                    full_path.display()
                )));
            }
            let hash = digest.finalize();
            result.extend_from_slice(&hash);
        }
    }
    Ok(Some(UntrackedSnapshot {
        metadata: result,
        unhashed,
        stat_only: deadline.is_none(),
    }))
}

#[cfg(unix)]
fn git_path_from_bytes(path: &[u8]) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
}

#[cfg(not(unix))]
fn git_path_from_bytes(path: &[u8]) -> Result<PathBuf, String> {
    String::from_utf8(path.to_vec())
        .map(PathBuf::from)
        .map_err(|_| "untracked path is not UTF-8".into())
}

#[cfg(unix)]
fn os_path_bytes(path: &std::ffi::OsStr) -> &[u8] {
    use std::os::unix::ffi::OsStrExt;
    path.as_bytes()
}

#[cfg(not(unix))]
fn os_path_bytes(path: &std::ffi::OsStr) -> &[u8] {
    path.to_str().unwrap_or_default().as_bytes()
}

fn validate_relative_path(path: &str) -> Result<PathBuf, LifecycleError> {
    let relative = Path::new(path);
    if relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(LifecycleError::Invalid(format!(
            "copy path must remain inside the repository: {path:?}"
        )));
    }
    Ok(relative.to_path_buf())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn now_iso() -> String {
    let millis = now_ms();
    let seconds = millis.div_euclid(1000);
    let day_seconds = seconds.rem_euclid(86_400);
    let days = seconds.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        day_seconds / 3600,
        day_seconds / 60 % 60,
        day_seconds % 60,
        millis.rem_euclid(1000)
    )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month, day)
}

/// The branch name a base ref denotes, as recorded in `baseBranch` and
/// `gh-merge-base`. `baseBranch == trunk` means "no parent", so every spelling
/// of the trunk must normalize to the same name.
fn restore_slug_record(
    store: &mut Store,
    slug: &str,
    base: Option<(String, Option<String>)>,
    work: Option<wt_store::WorkStatusRecord>,
    removed: Option<RemovedWorktree>,
) -> Result<(), StoreError> {
    if let Some((branch, sha)) = &base {
        store.set_slug_base(slug, Some((branch, sha.as_deref())))?;
    }
    if let Some(work) = &work {
        store.set_slug_work_status(slug, Some(work))?;
    }
    if let Some(removed) = &removed {
        store.restore_removed_worktree_if_absent(slug, removed)?;
    }
    Ok(())
}

fn normalize_head_ref(reference: &str) -> String {
    if reference.starts_with("refs/heads/") {
        reference.to_owned()
    } else {
        format!("refs/heads/{reference}")
    }
}

fn is_stale_rift_registry_error(stderr: &[u8], stdout: &[u8]) -> bool {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(stderr),
        String::from_utf8_lossy(stdout)
    );
    let lower = text.to_ascii_lowercase();
    lower.contains("unique constraint")
        || lower.contains("already registered")
        || lower.contains("already exists")
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

fn prioritized_rift_gc(rift_binary: &OsString) -> CommandSpec {
    prioritized_cleanup(rift_binary, vec![OsString::from("gc")])
}

fn prioritized_cleanup(binary: &OsString, args: Vec<OsString>) -> CommandSpec {
    cleanup_with_policy(binary, args, &["-b"])
}

/// Deletion of a checkout already moved aside. It runs below interactive
/// work for both CPU and disk: `nice`, and utility QoS, which lowers its I/O
/// tier. Not the background clamp: its disk throttling stretched one large
/// deletion to many minutes, and each deletion holds one of the few
/// [`crate::slots::QUARANTINE_DELETES`] while removed checkouts keep their
/// disk space until their turn comes.
fn quarantine_cleanup(binary: &OsString, args: Vec<OsString>) -> CommandSpec {
    cleanup_with_policy(binary, args, &["-c", "utility"])
}

/// `nice -n 10`, plus the given macOS `taskpolicy` arguments when available.
fn cleanup_with_policy(
    binary: &OsString,
    mut args: Vec<OsString>,
    taskpolicy_args: &[&str],
) -> CommandSpec {
    let mut program = PathBuf::from(binary);
    if let Some(nice) = find_executable("nice") {
        args.splice(
            0..0,
            [OsString::from("-n"), OsString::from("10"), binary.clone()],
        );
        program = nice;
    }
    let mut spec = if cfg!(target_os = "macos") {
        find_executable("taskpolicy").map(|taskpolicy| {
            let mut spec = CommandSpec::new(taskpolicy);
            spec.args = taskpolicy_args
                .iter()
                .map(OsString::from)
                .chain([program.clone().into_os_string()])
                .chain(args.clone())
                .collect();
            spec
        })
    } else {
        None
    }
    .unwrap_or_else(|| {
        let mut spec = CommandSpec::new(program);
        spec.args = args;
        spec
    });
    spec.timeout = Duration::from_secs(20 * 60);
    spec
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectoryIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
fn directory_identity(metadata: &std::fs::Metadata) -> DirectoryIdentity {
    use std::os::unix::fs::MetadataExt;
    DirectoryIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

#[cfg(not(unix))]
fn directory_identity(_metadata: &std::fs::Metadata) -> DirectoryIdentity {
    DirectoryIdentity {
        device: 0,
        inode: 0,
    }
}

/// What one sweep of abandoned quarantines did. `deleted` holds only the
/// directories this sweep claimed and deleted itself, by canonical path.
#[derive(Debug, Default)]
pub struct QuarantineSweep {
    pub deleted: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

const SWEEP_CLAIM_ATTEMPTS: u32 = 10;
const SWEEP_CLAIM_RETRY: Duration = Duration::from_millis(50);

/// Take the exclusive advisory lock on a directory itself. `Ok(None)` means
/// a live process holds it. Symlinks and non-directories are errors.
#[cfg(unix)]
fn claim_directory(path: &Path) -> io::Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    // SAFETY: the descriptor is open for the duration of the call.
    if unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(directory));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(error)
    }
}

#[cfg(not(unix))]
fn claim_directory(_path: &Path) -> io::Result<Option<std::fs::File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "directory locks are unavailable",
    ))
}

/// Git's administration directory for a linked worktree, read from its
/// `.git` file. `None` for anything that is not plainly one.
async fn linked_admin_dir(path: &Path) -> Option<PathBuf> {
    let pointer = path.join(".git");
    if !fs::symlink_metadata(&pointer).await.ok()?.is_file() {
        return None;
    }
    let contents = fs::read_to_string(&pointer).await.ok()?;
    let admin = path.join(
        contents
            .strip_prefix("gitdir: ")?
            .trim_end_matches(['\r', '\n']),
    );
    fs::metadata(&admin)
        .await
        .ok()
        .filter(std::fs::Metadata::is_dir)
        .map(|_| admin)
}

/// Move a verified checkout to a fresh `.wt-removing-*` sibling in the same
/// directory, so the rename is atomic and stays on one filesystem. Nothing is
/// deleted here. If the moved directory is not the one that was verified, it
/// is moved back and the removal is refused.
async fn quarantine_checkout(
    path: &Path,
    expected: DirectoryIdentity,
    require_claim: bool,
) -> Result<QuarantinedCheckout, LifecycleError> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(LifecycleError::Invalid(format!(
            "checkout has no parent directory: {}",
            path.display()
        )));
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut quarantine_name = OsString::from(GitRepository::REMOVAL_QUARANTINE_PREFIX);
    quarantine_name.push(name);
    quarantine_name.push(format!("-{}-{nanos}", std::process::id()));
    let quarantine = parent.join(quarantine_name);
    match fs::symlink_metadata(&quarantine).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(LifecycleError::Refused(format!(
                "removal quarantine already exists: {}",
                quarantine.display()
            )));
        }
        Err(source) => {
            return Err(LifecycleError::Io {
                operation: "inspect removal quarantine",
                path: quarantine,
                source,
            });
        }
    }
    let current = fs::symlink_metadata(path)
        .await
        .map_err(|source| LifecycleError::Io {
            operation: "revalidate checkout before quarantine",
            path: path.to_owned(),
            source,
        })?;
    if current.file_type().is_symlink()
        || !current.is_dir()
        || directory_identity(&current) != expected
    {
        return Err(LifecycleError::Refused(format!(
            "checkout identity changed before removal: {}",
            path.display()
        )));
    }
    // Claimed before the rename, so a directory under the quarantine name is
    // never seen unowned while this process lives.
    let owner = match claim_directory(path) {
        Ok(Some(owner)) => {
            let claimed = owner.metadata().map_err(|source| LifecycleError::Io {
                operation: "revalidate claimed checkout before quarantine",
                path: path.to_owned(),
                source,
            })?;
            if directory_identity(&claimed) != expected {
                return Err(LifecycleError::Refused(format!(
                    "checkout identity changed before removal: {}",
                    path.display()
                )));
            }
            Some(owner)
        }
        // A retired clone has no in-place removal to fall back to, so it
        // moves unowned rather than fail on a filesystem without these locks.
        Ok(None) | Err(_) if !require_claim => None,
        Ok(None) => {
            return Err(LifecycleError::Io {
                operation: "claim checkout for removal (nothing was deleted)",
                path: path.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another process holds a lock on the directory",
                ),
            });
        }
        // No advisory locks here: the directory moves unowned and no sweep
        // can claim it either.
        Err(error) if error.kind() == io::ErrorKind::Unsupported => None,
        Err(source) => {
            return Err(LifecycleError::Io {
                operation: "claim checkout for removal (nothing was deleted)",
                path: path.to_owned(),
                source,
            });
        }
    };
    fs::rename(path, &quarantine)
        .await
        .map_err(|source| LifecycleError::Io {
            operation: "move checkout aside for removal (nothing was deleted)",
            path: path.to_owned(),
            source,
        })?;
    let moved = fs::symlink_metadata(&quarantine).await;
    if moved
        .as_ref()
        .is_ok_and(|metadata| directory_identity(metadata) == expected && metadata.is_dir())
    {
        return Ok(QuarantinedCheckout {
            original: path.to_owned(),
            quarantine,
            _owner: owner,
        });
    }
    // Something replaced the checkout between the check and the rename.
    // Put it back untouched and refuse; nothing was deleted.
    if let Err(error) = fs::rename(&quarantine, path).await {
        tracing::error!(target: "wt::removal", %error, quarantine = %quarantine.display(),
            "could not restore an unexpected directory moved aside for removal");
        // It was never verified, so it must not keep a name the sweep
        // deletes.
        let unexpected = quarantine.with_file_name(format!(
            ".wt-unexpected-{}",
            quarantine
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .trim_start_matches('.')
        ));
        let left_at = match fs::rename(&quarantine, &unexpected).await {
            Ok(()) => unexpected,
            Err(_) => quarantine,
        };
        return Err(LifecycleError::Refused(format!(
            "checkout identity changed during removal; the unexpected directory is at {}",
            left_at.display()
        )));
    }
    Err(LifecycleError::Refused(format!(
        "checkout identity changed during removal: {}",
        path.display()
    )))
}

/// Removal hazard for a dirty worktree.
pub const UNCOMMITTED_HAZARD: &str = "uncommitted changes";
pub const IN_PROGRESS_HAZARD: &str = "a rebase, merge or cherry-pick is in progress";
/// Removal hazard for a registration whose checkout is already gone: its
/// branch could not be checked for unpushed commits.
pub const MISSING_CHECKOUT_HAZARD: &str =
    "the checkout is already gone, so its branch was not checked for unpushed commits";
/// Removal hazard for untracked content the removal witness pins only by
/// name and stat data: a nested repository, a socket or FIFO, or a set too
/// large or too slow to hash.
const UNHASHED_UNTRACKED_HAZARD: &str = "untracked files that could not be fully checked";
/// Marks a revision digest whose untracked set was pinned without reading
/// any file contents. Rechecks of such a witness skip hashing too, so they
/// compare like with like and do not spend the hashing budget again.
const STAT_ONLY_DIGEST_PREFIX: &str = "stat:";
/// Revision digest that witnesses a plan made against a missing checkout.
const MISSING_CHECKOUT_DIGEST: &str = "missing-checkout";

/// Removal hazard for commits that exist only locally.
pub fn unpushed_hazard(count: u32) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} unpushed commit{plural}")
}

/// Removal hazard for a checkout whose HEAD reflog could not be read, so the
/// branches it has been on are unknown.
const UNREADABLE_BRANCH_HISTORY_HAZARD: &str =
    "could not read which other branches this worktree has been on";

/// Removal hazard for an independent clone whose other branches and stashes
/// could not be compared with origin and the main clone.
const UNVERIFIED_CLONE_REFS_HAZARD: &str =
    "could not verify the clone's other branches and stashes";

/// Removal hazard for commits only another local branch of an independent
/// clone holds. The tip is part of the wording so a confirmation witnesses
/// the branch's content, not just its commit count.
fn unpushed_branch_hazard(count: u32, branch: &str, tip: &str) -> String {
    let tip = tip.get(..10).unwrap_or(tip);
    format!("{} on branch {branch} ({tip})", unpushed_hazard(count))
}

/// Removal hazard for stashes only an independent clone holds.
fn stash_hazard(count: usize, latest: &str) -> String {
    let noun = if count == 1 { "stash" } else { "stashes" };
    let latest = latest.get(..10).unwrap_or(latest);
    format!("{count} {noun} (latest {latest})")
}

/// Whether a removal hazard means work that removal destroys, as opposed to
/// an obligation or an unknown that the confirm states on its own line.
pub fn is_lost_work_hazard(hazard: &str) -> bool {
    hazard == UNCOMMITTED_HAZARD
        || hazard == UNHASHED_UNTRACKED_HAZARD
        || hazard == IN_PROGRESS_HAZARD
        || hazard == MISSING_CHECKOUT_HAZARD
        || hazard.split_once(' ').is_some_and(|(count, rest)| {
            count.parse::<u64>().is_ok()
                && (rest == "unpushed commit"
                    || rest == "unpushed commits"
                    || rest.starts_with("unpushed commit on branch ")
                    || rest.starts_with("unpushed commits on branch ")
                    || rest.starts_with("stash (latest ")
                    || rest.starts_with("stashes (latest "))
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_trunk_spelling_records_the_same_base_branch() {
        use super::logical_base_branch;
        for base in [
            "main",
            "origin/main",
            "refs/heads/main",
            "refs/remotes/origin/main",
        ] {
            assert_eq!(logical_base_branch(base), "main", "{base}");
        }
        assert_eq!(logical_base_branch("team/parent"), "team/parent");
    }

    #[test]
    fn lost_work_hazards_are_recognized_by_their_own_wording() {
        use super::{UNCOMMITTED_HAZARD, is_lost_work_hazard, unpushed_hazard};
        assert_eq!(unpushed_hazard(1), "1 unpushed commit");
        assert_eq!(unpushed_hazard(3), "3 unpushed commits");
        assert!(is_lost_work_hazard(UNCOMMITTED_HAZARD));
        assert!(is_lost_work_hazard(super::IN_PROGRESS_HAZARD));
        assert!(is_lost_work_hazard(&unpushed_hazard(1)));
        assert!(is_lost_work_hazard(&unpushed_hazard(12)));
        assert!(!is_lost_work_hazard(
            "still owes: check: open the page (in staging)"
        ));
        assert!(!is_lost_work_hazard("could not verify pushed state"));
        let branch = super::unpushed_branch_hazard(2, "team/side", "0123456789abcdef");
        assert_eq!(
            branch,
            "2 unpushed commits on branch team/side (0123456789)"
        );
        assert!(is_lost_work_hazard(&branch));
        assert_eq!(
            super::stash_hazard(1, "0123456789abcdef"),
            "1 stash (latest 0123456789)"
        );
        assert!(is_lost_work_hazard(&super::stash_hazard(
            3,
            "0123456789abcdef"
        )));
        assert!(!is_lost_work_hazard(super::UNVERIFIED_CLONE_REFS_HAZARD));
    }

    use super::*;
    use std::time::Duration;
    use tempfile::TempDir;
    use wt_vcs::RepositoryConfig;

    async fn run(runner: &ProcessRunner, cwd: &Path, args: &[&str]) -> Vec<u8> {
        let mut spec = CommandSpec::new("git");
        spec.args = args.iter().map(OsString::from).collect();
        spec.cwd = Some(cwd.to_path_buf());
        spec.timeout = Duration::from_secs(15);
        spec.env = vec![
            ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
            ("GIT_CONFIG_GLOBAL".into(), Some("/dev/null".into())),
            ("GIT_TERMINAL_PROMPT".into(), Some("0".into())),
            ("GIT_AUTHOR_NAME".into(), Some("wt test".into())),
            (
                "GIT_AUTHOR_EMAIL".into(),
                Some("wt-test@example.invalid".into()),
            ),
            ("GIT_COMMITTER_NAME".into(), Some("wt test".into())),
            (
                "GIT_COMMITTER_EMAIL".into(),
                Some("wt-test@example.invalid".into()),
            ),
        ];
        runner
            .run(spec, &CancellationToken::new())
            .await
            .unwrap()
            .checked("git fixture")
            .unwrap()
            .stdout
    }

    async fn setup() -> (TempDir, LifecycleService, ProcessRunner, PathBuf, PathBuf) {
        let scratch = tempfile::tempdir().unwrap();
        let main = scratch.path().join("main clone");
        let root = scratch.path().join("worktree root");
        let state = scratch.path().join("wt-state.db");
        let lock_dir = scratch.path().join("locks");
        fs::create_dir_all(&main).await.unwrap();
        fs::create_dir_all(&root).await.unwrap();
        let runner = ProcessRunner::default();
        run(&runner, &main, &["init", "-b", "main"]).await;
        run(&runner, &main, &["config", "user.name", "wt test"]).await;
        run(
            &runner,
            &main,
            &["config", "user.email", "wt-test@example.invalid"],
        )
        .await;
        fs::write(main.join("tracked.txt"), "base\n").await.unwrap();
        run(&runner, &main, &["add", "tracked.txt"]).await;
        run(&runner, &main, &["commit", "-m", "initial"]).await;
        let repository = GitRepository::new(
            RepositoryConfig {
                main_clone: main.clone(),
                worktree_root: root.clone(),
                trunk_branch: "main".into(),
            },
            runner.clone(),
        );
        let config = ServiceConfig {
            main_clone: main.clone(),
            worktree_root: root.clone(),
            lock_dir,
            state: StoreLocation {
                path: state,
                identity: RepositoryIdentity::new("fixture", scratch.path().to_string_lossy()),
            },
            branch_prefix: "michael".into(),
            base_branch: "main".into(),
            keep_fresh: Vec::new(),
            production_branch: Some("production".into()),
            branch_id_pattern: r"([A-Z]+-\d+)".into(),
            slug_max_len: 50,
            backend: BackendKind::GitWorktree,
            copy_files: vec![],
            copy_globs: vec![],
            install_command: None,
            destroy_command: None,
            reserved_slugs: ["manager".into()].into(),
            rift_binary: "rift".into(),
            shell: "/bin/sh".into(),
        };
        (
            scratch,
            LifecycleService::new(config, repository, runner.clone()),
            runner,
            main,
            root,
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_git_removal_reports_possible_partial_loss_without_forcing_a_retry() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (_scratch, service, runner, main, root) = setup().await;
        let path = root.join("partial");
        run(
            &runner,
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "michael/partial",
                path.to_str().unwrap(),
            ],
        )
        .await;
        let protected = path.join("protected");
        fs::create_dir(&protected).await.unwrap();
        fs::write(protected.join("keep.txt"), "fixture only")
            .await
            .unwrap();
        fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o555))
            .await
            .unwrap();
        let result = service
            .remove_git_worktree(&path, &main, true, &CancellationToken::new())
            .await;
        // Restore fixture permissions even when an assertion below fails.
        fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();
        let error = result.unwrap_err();
        assert!(matches!(error, LifecycleError::IncompleteRemoval { .. }));
        let message = error.to_string();
        assert!(message.contains("files may already be missing"));
        assert!(message.contains("inspect the remaining checkout before retrying"));
        assert!(protected.join("keep.txt").exists());
        assert!(path.exists());
    }

    #[tokio::test]
    async fn configured_copy_prunes_unrelated_trees_and_preserves_existing_files() {
        let (_scratch, mut service, _runner, main, root) = setup().await;
        service.config.copy_globs = vec![".env*".into(), "config/*.json".into()];
        for (relative, contents) in [
            (".env.local", "source"),
            ("config/deep/nested.json", "nested"),
            ("config/skip.txt", "skip"),
            ("node_modules/pkg/config.json", "unrelated"),
            ("config/.git/secret.json", "git metadata"),
        ] {
            let path = main.join(relative);
            fs::create_dir_all(path.parent().unwrap()).await.unwrap();
            fs::write(path, contents).await.unwrap();
        }
        fs::write(root.join(".env.local"), "destination")
            .await
            .unwrap();
        // An unreadable, provably unrelated subtree must not be visited at all.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                main.join("node_modules"),
                std::fs::Permissions::from_mode(0o0),
            )
            .await
            .unwrap();
            std::os::unix::fs::symlink(main.join("config"), main.join("config/link")).unwrap();
        }
        let result = service
            .copy_files(&main, &root, &CancellationToken::new())
            .await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                main.join("node_modules"),
                std::fs::Permissions::from_mode(0o700),
            )
            .await
            .unwrap();
        }
        result.unwrap();
        assert_eq!(
            fs::read_to_string(root.join(".env.local")).await.unwrap(),
            "destination"
        );
        assert_eq!(
            fs::read_to_string(root.join("config/deep/nested.json"))
                .await
                .unwrap(),
            "nested"
        );
        for absent in [
            "node_modules",
            "config/skip.txt",
            "config/.git",
            "config/link",
        ] {
            assert!(!root.join(absent).exists(), "{absent}");
        }
    }

    #[tokio::test]
    async fn create_and_remove_linked_worktree_preserves_fork_anchor() {
        let (_scratch, service, runner, main, root) = setup().await;
        let cleanup_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = cleanup_ran.clone();
        let service = service.with_before_remove(move |target, _cancellation| {
            let observed = observed.clone();
            async move {
                assert!(Path::new(&target.path).exists());
                observed.store(true, std::sync::atomic::Ordering::SeqCst);
                vec!["host resource cleaned".into()]
            }
        });
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-42-feature",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert_eq!(created.target.slug(), "ENG-42-feature");
        assert!(Path::new(&created.target.path).join(".git").exists());
        let number_of = |slug: &'static str| {
            let path = service.config.state.path.clone();
            let identity = service.config.state.identity.clone();
            move || {
                wt_store::stored_worktree_id(
                    &Store::open_read_only(path, identity)
                        .unwrap()
                        .read_wt_state()
                        .unwrap(),
                    slug,
                )
            }
        };
        // A creation numbers its worktree.
        let first = tokio::task::spawn_blocking(number_of("ENG-42-feature"))
            .await
            .unwrap()
            .unwrap();
        let slug_state = tokio::task::spawn_blocking({
            let path = service.config.state.path.clone();
            let identity = service.config.state.identity.clone();
            move || {
                Store::open_read_only(path, identity)
                    .unwrap()
                    .read_slug_state("ENG-42-feature")
                    .unwrap()
            }
        })
        .await
        .unwrap();
        assert!(
            slug_state
                .as_ref()
                .and_then(|v| v.get("baseSha"))
                .and_then(Value::as_str)
                .is_some()
        );

        service
            .mutate_store(&cancellation, |store| {
                store.set_slug_title(
                    "ENG-42-feature",
                    "Latest manual title",
                    wt_store::TitleSource::User,
                    None,
                )?;
                store.set_slug_issue_id("ENG-42-feature", Some("COZ-42"))?;
                store.set_slug_github_issue("ENG-42-feature", Some(42))?;
                store.set_slug_dev_port("ENG-42-feature", Some(8142))?;
                store.set_slug_work_status(
                    "ENG-42-feature",
                    Some(&wt_store::WorkStatusRecord {
                        state: "ready".into(),
                        at: "2026-10-09T00:00:00Z".into(),
                        note: Some("latest note".into()),
                        risk: Some("low".into()),
                        sha: None,
                        by: None,
                        blocked_on: None,
                        verify_after_merge: Some("verify prod".into()),
                        verify_in: None,
                        extra: serde_json::Map::new(),
                    }),
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let snapshot = RemovedWorktree {
            slug: "ENG-42-feature".into(),
            branch: "michael/ENG-42-feature".into(),
            removed_at: String::new(),
            work: None,
            automations_paused: None,
            extra: serde_json::Map::from_iter([
                ("title".into(), serde_json::json!("stale title")),
                ("issueId".into(), serde_json::json!("OLD-1")),
                ("githubIssue".into(), serde_json::json!(1)),
                ("prNumber".into(), serde_json::json!(84)),
                (
                    "prUrl".into(),
                    serde_json::json!("https://example.invalid/pr/84"),
                ),
            ]),
        };

        let removed = service
            .remove(
                &created.target,
                RemoveOptions {
                    force: true,
                    delete_branch: true,
                    removed_snapshot: Some(snapshot),
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert!(removed.removed && removed.deleted_branch);
        assert!(cleanup_ran.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            removed
                .warnings
                .iter()
                .any(|warning| warning == "host resource cleaned")
        );
        assert!(!Path::new(&created.target.path).exists());
        assert!(!root.join("ENG-42-feature").exists());
        assert!(
            run(
                &runner,
                &main,
                &["branch", "--list", "michael/ENG-42-feature"]
            )
            .await
            .is_empty()
        );
        let history = service
            .mutate_store(&cancellation, |store| store.read_removed_worktrees())
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        // Removal takes the number back.
        assert_eq!(
            tokio::task::spawn_blocking(number_of("ENG-42-feature"))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            service
                .mutate_store(&cancellation, |store| store
                    .read_slug_dev_port("ENG-42-feature"))
                .await
                .unwrap(),
            None,
            "removal releases the dev-port reservation"
        );
        assert_eq!(history[0].extra["title"], "Latest manual title");
        assert_eq!(history[0].extra["issueId"], "COZ-42");
        assert_eq!(history[0].extra["githubIssue"], 42);
        assert_eq!(history[0].extra["prNumber"], 84);
        assert_eq!(
            history[0].work.as_ref().unwrap().note.as_deref(),
            Some("latest note")
        );

        let restored = service
            .create_from_removed(
                "ENG-42-feature",
                "michael/ENG-42-feature",
                &history[0].removed_at,
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert!(Path::new(&restored.target.path).exists());
        // The same slug again is a new worktree: the old number is held.
        let second = tokio::task::spawn_blocking(number_of("ENG-42-feature"))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(second, first);
        assert!(
            service
                .mutate_store(&cancellation, |store| store.read_removed_worktrees())
                .await
                .unwrap()
                .is_empty()
        );
        service
            .remove(
                &restored.target,
                RemoveOptions {
                    force: true,
                    delete_branch: true,
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await
            .unwrap();
    }

    fn owed_verification() -> wt_store::WorkStatusRecord {
        wt_store::WorkStatusRecord {
            state: "ready".into(),
            at: "2026-10-09T00:00:00Z".into(),
            note: Some("latest note".into()),
            risk: Some("low".into()),
            sha: None,
            by: None,
            blocked_on: None,
            verify_after_merge: Some("verify prod".into()),
            verify_in: None,
            extra: serde_json::Map::new(),
        }
    }

    #[tokio::test]
    async fn restoring_an_existing_branch_keeps_its_fork_base_and_owed_verification() {
        let (_scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let options = || CreateOptions {
            base: Some("refs/heads/michael/parent".into()),
            fetch_origin: false,
            run_install: false,
        };
        run(&runner, &main, &["branch", "michael/parent", "main"]).await;
        let created = service
            .create("michael/child", options(), &cancellation)
            .await
            .unwrap();
        let before = service
            .read_slug_state("child", &cancellation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before["baseBranch"], "michael/parent");
        assert!(before["baseSha"].as_str().is_some());
        service
            .mutate_store(&cancellation, |store| {
                store
                    .set_slug_work_status("child", Some(&owed_verification()))
                    .map(|_| ())
            })
            .await
            .unwrap();
        // The branch survives removal, as it does on origin after a pushed
        // worktree is removed, so the restore checks out an existing branch.
        service
            .remove(
                &created.target,
                RemoveOptions {
                    force: true,
                    delete_branch: false,
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await
            .unwrap();
        let history = service
            .mutate_store(&cancellation, |store| store.read_removed_worktrees())
            .await
            .unwrap();
        service
            .create_from_removed(
                "child",
                "michael/child",
                &history[0].removed_at,
                options(),
                &cancellation,
            )
            .await
            .unwrap();
        let after = service
            .read_slug_state("child", &cancellation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after["baseBranch"], before["baseBranch"]);
        assert_eq!(after["baseSha"], before["baseSha"]);
        assert_eq!(after["work"]["verifyAfterMerge"], "verify prod");
    }

    #[tokio::test]
    async fn restoring_brings_back_what_the_removed_row_still_owes_and_nothing_it_closed() {
        use wt_core::VerifyStage::{Production, Staging};
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let options = || CreateOptions {
            base: Some("refs/heads/main".into()),
            fetch_origin: false,
            run_install: false,
        };
        let created = service
            .create("michael/owing", options(), &cancellation)
            .await
            .unwrap();
        let step = service
            .mutate_store(&cancellation, |store| {
                let owed = owed_verification().with_check(Production, "watch prod");
                store.set_slug_work_status("owing", Some(&owed))?;
                let clock = wt_core::watch::LocalClock {
                    now_ms: 0,
                    utc_offset_minutes: 0,
                };
                let new = wt_store::NewWatch {
                    slug: "owing".into(),
                    by: "owing".into(),
                    utc_offset_minutes: 0,
                    when: vec![wt_core::watch::parse("staging", clock).unwrap()],
                    then: wt_core::watch::WatchActions {
                        wake: Some("Open the follow-up PR.".into()),
                        ..Default::default()
                    },
                    before_release: false,
                };
                let id = store.add_watch(new, now_ms())?.unwrap().id;
                store.complete_wake(&id, wt_core::OwnerLanding::Landed, false, now_ms())?;
                Ok(id)
            })
            .await
            .unwrap();
        // Everything it owes holds the worktree, landed or not.
        let hazards = service
            .removal_hazards(&created.target, true, &cancellation)
            .await
            .unwrap();
        let owed: Vec<&str> = hazards
            .iter()
            .filter(|hazard| hazard.starts_with(wt_core::OWED_HAZARD))
            .map(String::as_str)
            .collect();
        // One line, in the order the list has them: what is due first.
        assert_eq!(owed.len(), 1, "{hazards:?}");
        assert!(owed[0].starts_with("still owes: Open the follow-up PR. (due since "));
        assert!(
            owed[0]
                .ends_with("); check: verify prod (in staging); check: watch prod (in production)"),
            "{hazards:?}"
        );
        let kept = service
            .remove(&created.target, RemoveOptions::default(), &cancellation)
            .await;
        assert!(
            matches!(&kept, Err(LifecycleError::Refused(message)) if message.contains("still owes")),
            "{kept:?}"
        );
        service
            .remove(
                &created.target,
                RemoveOptions {
                    force: true,
                    delete_branch: false,
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await
            .unwrap();
        // The removal record holds the checks and the due step, and the
        // staging check is closed there.
        let history = service
            .mutate_store(&cancellation, |store| {
                assert!(store.list_owed(None)?.is_empty());
                let verified = wt_store::WorkStatusRecord {
                    state: "verified".into(),
                    ..owed_verification()
                };
                let closed = store.close_removed_checks(
                    "owing",
                    &wt_store::CheckTargets::Stages(vec![Staging]),
                    &verified,
                    Some("saw it"),
                )?;
                assert!(matches!(
                    closed,
                    wt_store::RemovedChecksClosed::Closed { .. }
                ));
                store.read_removed_worktrees()
            })
            .await
            .unwrap();
        assert_eq!(history[0].owed().len(), 1);
        service
            .create_from_removed(
                "owing",
                "michael/owing",
                &history[0].removed_at,
                options(),
                &cancellation,
            )
            .await
            .unwrap();
        let after = service
            .read_slug_state("owing", &cancellation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after["work"]["checks"],
            serde_json::json!({"production": {"steps": "watch prod"}})
        );
        assert_eq!(after["work"]["verifyAfterMerge"], "watch prod");
        let (steps, removed) = service
            .mutate_store(&cancellation, |store| {
                Ok((
                    store.list_owed(Some("owing"))?,
                    store.read_removed_worktrees()?,
                ))
            })
            .await
            .unwrap();
        assert!(removed.is_empty());
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].id, step);

        // Remove it again and restore with a slow install: while the
        // restore is under way the step is still on the removal record, so
        // a wt that died here would not have lost it.
        let again = service
            .remove(
                &created.target,
                RemoveOptions {
                    force: true,
                    delete_branch: false,
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert!(again.removed);
        let history = service
            .mutate_store(&cancellation, |store| store.read_removed_worktrees())
            .await
            .unwrap();
        assert_eq!(history[0].owed().len(), 1);
        let mut slow = service.clone();
        slow.config.install_command = Some("sleep 0.6".into());
        let restore = slow.create_from_removed(
            "owing",
            "michael/owing",
            &history[0].removed_at,
            CreateOptions {
                run_install: true,
                ..options()
            },
            &cancellation,
        );
        let midway = async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            service
                .mutate_store(&cancellation, |store| {
                    Ok((store.list_owed(None)?, store.read_removed_worktrees()?))
                })
                .await
                .unwrap()
        };
        let (restored, (live_steps, kept)) = tokio::join!(restore, midway);
        restored.unwrap();
        assert!(
            live_steps.is_empty(),
            "not attached before the creation stamp"
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].owed().len(), 1);
        let (steps, removed) = service
            .mutate_store(&cancellation, |store| {
                Ok((
                    store.list_owed(Some("owing"))?,
                    store.read_removed_worktrees()?,
                ))
            })
            .await
            .unwrap();
        assert!(removed.is_empty());
        assert_eq!(steps.len(), 1);
        // The step is the restored worktree's own.
        let after = service
            .read_slug_state("owing", &cancellation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(steps[0].incarnation.as_deref(), after["createdAt"].as_str());
        assert!(steps[0].incarnation.is_some());
    }

    #[tokio::test]
    async fn existing_branch_does_not_inherit_another_branchs_slug_record() {
        let (_scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let options = || CreateOptions {
            base: Some("refs/heads/main".into()),
            fetch_origin: false,
            run_install: false,
        };
        let created = service
            .create("michael/shared", options(), &cancellation)
            .await
            .unwrap();
        service
            .remove(
                &created.target,
                RemoveOptions {
                    force: true,
                    delete_branch: true,
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await
            .unwrap();
        // The adopted branch forks from a later trunk commit than the
        // removed one did: its anchor is its own merge base, not the record.
        fs::write(main.join("tracked.txt"), "trunk moved\n")
            .await
            .unwrap();
        run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
        let fork = rev(&runner, &main, "refs/heads/main").await;
        run(&runner, &main, &["checkout", "-q", "-b", "shared"]).await;
        fs::write(main.join("tracked.txt"), "shared work\n")
            .await
            .unwrap();
        run(&runner, &main, &["commit", "-am", "shared work"]).await;
        run(&runner, &main, &["checkout", "-q", "main"]).await;
        let other = service
            .create("shared", options(), &cancellation)
            .await
            .unwrap();
        assert_eq!(other.target.slug(), "shared");
        let state = service
            .read_slug_state("shared", &cancellation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state["baseBranch"], "main", "{state}");
        assert_eq!(state["baseSha"], fork.as_str(), "{state}");
    }

    #[test]
    fn a_slug_that_names_another_worktrees_session_is_a_collision() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("fix")).unwrap();
        std::fs::create_dir(root.path().join("other-dev")).unwrap();
        let collision = |slug| session_name_collision(root.path(), slug);
        assert_eq!(collision("fix-codex"), Some("fix".into()));
        assert_eq!(collision("other"), Some("other-dev".into()));
        assert_eq!(collision("fix-codex-notes"), None);
        assert_eq!(collision("-dev"), None);
    }

    #[tokio::test]
    async fn history_dates_a_creation_from_its_start_so_install_time_events_follow_it() {
        let (_scratch, mut service, _runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        service.config.install_command = Some("sleep 0.4".into());
        let before = now_ms();
        service
            .create(
                "michael/slow-install",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: true,
                },
                &cancellation,
            )
            .await
            .unwrap();
        // Something recorded while the install ran, such as a status the
        // new agent asserted.
        let during = u64::try_from(now_ms() - 200).unwrap();
        let (events, created_at) = service
            .mutate_store(&cancellation, move |store| {
                store.append_worktree_event(
                    "slow-install",
                    during,
                    &wt_core::WorktreeEventKind::Conflict { resolved: false },
                )?;
                Ok((
                    store.read_worktree_events("slow-install", 80)?,
                    store.read_wt_state()?["slugs"]["slow-install"]["createdAt"]
                        .as_str()
                        .map(str::to_owned),
                ))
            })
            .await
            .unwrap();
        assert!(created_at.is_some(), "creation finished");
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(
            events[0].event,
            wt_core::WorktreeEventKind::Created {
                base: Some("main".into())
            }
        );
        let created = i64::try_from(events[0].at_ms).unwrap();
        assert!(
            created >= before && created <= now_ms() - 400,
            "dated when creation began, before the install: {created} vs {before}"
        );
        assert_eq!(
            events[1].event,
            wt_core::WorktreeEventKind::Conflict { resolved: false }
        );
    }

    #[tokio::test]
    async fn failed_create_keeps_the_removed_row_and_its_slug_record() {
        let (_scratch, mut service, _runner, _main, root) = setup().await;
        let cancellation = CancellationToken::new();
        let options = |run_install| CreateOptions {
            base: Some("refs/heads/main".into()),
            fetch_origin: false,
            run_install,
        };
        let created = service
            .create("michael/flaky", options(false), &cancellation)
            .await
            .unwrap();
        service
            .mutate_store(&cancellation, |store| {
                store.set_slug_issue_id("flaky", Some("COZ-1"))?;
                store
                    .set_slug_work_status("flaky", Some(&owed_verification()))
                    .map(|_| ())
            })
            .await
            .unwrap();
        service
            .remove(
                &created.target,
                RemoveOptions {
                    force: true,
                    delete_branch: true,
                    ..RemoveOptions::default()
                },
                &cancellation,
            )
            .await
            .unwrap();
        let before = service
            .read_slug_state("flaky", &cancellation)
            .await
            .unwrap()
            .unwrap();
        let history = service
            .mutate_store(&cancellation, |store| store.read_removed_worktrees())
            .await
            .unwrap();
        assert_eq!(history.len(), 1);

        service.config.install_command = Some("exit 7".into());
        let failed = service
            .create("michael/flaky", options(true), &cancellation)
            .await;
        assert!(failed.is_err(), "the install command must fail the create");
        assert!(!root.join("flaky").exists());
        assert_eq!(
            service
                .mutate_store(&cancellation, |store| store.read_removed_worktrees())
                .await
                .unwrap(),
            history,
            "a create that produced nothing must keep the removed row"
        );
        let after = service
            .read_slug_state("flaky", &cancellation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after, before);
    }

    /// A `git worktree add` that timed out is terminated and then killed.
    /// It can leave its directory with no registration (Git was killed
    /// during its own cleanup) or a registration still locked as
    /// initializing. Rollback clears either, so the same create works at
    /// once. A path that was there before the add is left alone.
    #[tokio::test]
    async fn rollback_clears_what_an_interrupted_worktree_add_left() {
        let (_scratch, service, runner, main, root) = setup().await;
        let cancellation = CancellationToken::new();
        let main = fs::canonicalize(&main).await.unwrap();
        let root = fs::canonicalize(&root).await.unwrap();
        let options = || CreateOptions {
            base: Some("refs/heads/main".into()),
            fetch_origin: false,
            run_install: false,
        };
        let interrupted = |path_was_absent| CreateProgress {
            checkout_attempted: true,
            path_was_absent,
            branch_created: true,
            ..CreateProgress::default()
        };

        let unregistered = root.join("slow");
        run(&runner, &main, &["branch", "michael/slow", "main"]).await;
        fs::create_dir_all(unregistered.join("src")).await.unwrap();
        fs::write(unregistered.join("src/half.txt"), "partial")
            .await
            .unwrap();
        service
            .rollback_create(
                &unregistered,
                &main,
                "michael/slow",
                interrupted(true),
                &cancellation,
            )
            .await
            .unwrap();
        assert!(!unregistered.exists());
        let retried = service
            .create("michael/slow", options(), &cancellation)
            .await
            .unwrap();
        assert_eq!(Path::new(&retried.target.path), unregistered);

        let locked = root.join("locked");
        let locked_path = locked.to_str().unwrap();
        run(
            &runner,
            &main,
            &["worktree", "add", "-b", "michael/locked", locked_path],
        )
        .await;
        run(
            &runner,
            &main,
            &["worktree", "lock", "--reason", "initializing", locked_path],
        )
        .await;
        service
            .rollback_create(
                &locked,
                &main,
                "michael/locked",
                interrupted(true),
                &cancellation,
            )
            .await
            .unwrap();
        assert!(!locked.exists());
        service
            .create("michael/locked", options(), &cancellation)
            .await
            .unwrap();

        // A lock a person set is never cleared, so their worktree stays.
        let kept = root.join("kept");
        let kept_path = kept.to_str().unwrap();
        run(
            &runner,
            &main,
            &["worktree", "add", "-b", "michael/kept", kept_path],
        )
        .await;
        run(
            &runner,
            &main,
            &["worktree", "lock", "--reason", "mine", kept_path],
        )
        .await;
        assert_eq!(
            service
                .git_lock_reason(&kept, &main, &cancellation)
                .await
                .as_deref(),
            Some("mine")
        );
        let _ = service
            .rollback_create(
                &kept,
                &main,
                "michael/kept",
                interrupted(true),
                &cancellation,
            )
            .await;
        assert!(kept.join(".git").exists());
        assert_eq!(
            service
                .git_lock_reason(&kept, &main, &cancellation)
                .await
                .as_deref(),
            Some("mine")
        );
        assert_eq!(
            porcelain_lock_reason(
                b"worktree /a\0locked\0\0worktree /b\0HEAD x\0\0",
                Path::new("/a")
            ),
            Some(String::new())
        );
        assert_eq!(
            porcelain_lock_reason(
                b"worktree /a\0locked\0\0worktree /b\0HEAD x\0\0",
                Path::new("/b")
            ),
            None
        );

        let theirs = root.join("theirs");
        fs::create_dir_all(&theirs).await.unwrap();
        fs::write(theirs.join("keep.txt"), "not ours")
            .await
            .unwrap();
        service
            .rollback_create(
                &theirs,
                &main,
                "michael/theirs",
                interrupted(false),
                &cancellation,
            )
            .await
            .unwrap();
        assert!(theirs.join("keep.txt").exists());
    }

    #[tokio::test]
    async fn create_review_worktree_fetches_and_pins_verified_pr_head_anchor() {
        let (_scratch, service, runner, main, root) = setup().await;
        let cancellation = CancellationToken::new();
        let remote = root.parent().unwrap().join("review-origin.git");
        fs::create_dir_all(&remote).await.unwrap();
        run(&runner, &remote, &["init", "--bare"]).await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        run(&runner, &main, &["checkout", "-b", "contributor/review-42"]).await;
        fs::write(main.join("review.txt"), "reviewed head\n")
            .await
            .unwrap();
        run(&runner, &main, &["add", "review.txt"]).await;
        run(&runner, &main, &["commit", "-m", "review head"]).await;
        run(
            &runner,
            &main,
            &["push", "origin", "HEAD:refs/pull/42/head"],
        )
        .await;
        let expected_head = String::from_utf8(run(&runner, &main, &["rev-parse", "HEAD"]).await)
            .unwrap()
            .trim()
            .to_owned();
        run(&runner, &main, &["checkout", "main"]).await;
        run(&runner, &main, &["branch", "-D", "contributor/review-42"]).await;

        let created = service
            .create_from_pull_request(
                "contributor/review-42",
                42,
                &expected_head,
                CreateOptions {
                    fetch_origin: false,
                    run_install: false,
                    ..CreateOptions::default()
                },
                &cancellation,
            )
            .await
            .unwrap();
        let checked_out = String::from_utf8(
            run(
                &runner,
                Path::new(&created.target.path),
                &["rev-parse", "HEAD"],
            )
            .await,
        )
        .unwrap();
        assert_eq!(checked_out.trim(), expected_head);

        let anchor = String::from_utf8(
            run(
                &runner,
                Path::new(&created.target.path),
                &["merge-base", "origin/main", "HEAD"],
            )
            .await,
        )
        .unwrap();
        let main_head =
            String::from_utf8(run(&runner, &main, &["rev-parse", "main"]).await).unwrap();
        assert_eq!(anchor.trim(), main_head.trim());
        let repository_state: serde_json::Value = {
            let store = Store::open(
                &service.config.state.path,
                service.config.state.identity.clone(),
            )
            .unwrap();
            serde_json::from_str(&store.read_repository_state_json().unwrap().unwrap()).unwrap()
        };
        assert_eq!(
            repository_state["slugs"][created.target.slug()]["baseBranch"],
            "main",
            "state = {repository_state}"
        );
        assert_eq!(
            repository_state["slugs"][created.target.slug()]["baseSha"],
            anchor.trim()
        );
    }

    #[tokio::test]
    async fn create_review_worktree_refuses_branch_collision_and_moved_head() {
        let (_scratch, service, runner, main, root) = setup().await;
        let remote = root.parent().unwrap().join("review-origin.git");
        fs::create_dir_all(&remote).await.unwrap();
        run(&runner, &remote, &["init", "--bare"]).await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        run(&runner, &main, &["checkout", "-b", "pr/source"]).await;
        fs::write(main.join("review.txt"), "actual reviewed head\n")
            .await
            .unwrap();
        run(&runner, &main, &["add", "review.txt"]).await;
        run(&runner, &main, &["commit", "-m", "actual review head"]).await;
        let actual_head = String::from_utf8(run(&runner, &main, &["rev-parse", "HEAD"]).await)
            .unwrap()
            .trim()
            .to_owned();
        run(
            &runner,
            &main,
            &["push", "origin", "HEAD:refs/pull/43/head"],
        )
        .await;
        run(&runner, &main, &["checkout", "main"]).await;
        run(&runner, &main, &["branch", "-D", "pr/source"]).await;

        let stale = String::from_utf8(run(&runner, &main, &["rev-parse", "HEAD"]).await)
            .unwrap()
            .trim()
            .to_owned();
        let moved = service
            .create_from_pull_request(
                "pr/source",
                43,
                &stale,
                CreateOptions {
                    fetch_origin: false,
                    run_install: false,
                    ..CreateOptions::default()
                },
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            moved.to_string().contains("changed during checkout"),
            "unexpected error: {moved}"
        );
        assert!(!root.join("pr-source").exists());

        run(&runner, &main, &["branch", "pr/source", "main"]).await;
        let collision = service
            .create_from_pull_request(
                "pr/source",
                43,
                &actual_head,
                CreateOptions {
                    fetch_origin: false,
                    run_install: false,
                    ..CreateOptions::default()
                },
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(collision.to_string().contains("already exists on local"));
        assert!(!root.join("pr-source").exists());
    }

    #[tokio::test]
    async fn restore_requires_exact_removed_snapshot_and_consumes_it_only_on_success() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let slug = "ENG-42-restore";
        let branch = "michael/ENG-42-restore";
        let removed_at = now_iso();
        let saved = RemovedWorktree {
            slug: slug.into(),
            branch: branch.into(),
            removed_at: removed_at.clone(),
            work: None,
            automations_paused: Some(true),
            extra: serde_json::Map::from_iter([("title".into(), serde_json::json!("saved title"))]),
        };
        service
            .mutate_store(&cancellation, {
                let saved = saved.clone();
                move |store| store.record_removed_worktrees(&[saved], now_ms())
            })
            .await
            .unwrap();

        let stale = service
            .create_from_removed(
                slug,
                branch,
                "2026-10-08T00:00:00Z",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await;
        assert!(matches!(stale, Err(LifecycleError::Refused(_))));
        let after_stale = service
            .mutate_store(&cancellation, |store| store.read_removed_worktrees())
            .await
            .unwrap();
        assert_eq!(after_stale, vec![saved.clone()]);

        let restored = service
            .create_from_removed(
                slug,
                branch,
                &removed_at,
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert_eq!(restored.target.slug(), slug);
        let after_restore = service
            .mutate_store(&cancellation, |store| store.read_removed_worktrees())
            .await
            .unwrap();
        assert!(after_restore.is_empty());
    }

    #[tokio::test]
    async fn default_origin_and_short_stacked_refs_resolve_as_commits() {
        let (_scratch, service, runner, main, _root) = setup().await;
        run(
            &runner,
            &main,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        )
        .await;
        let cancellation = CancellationToken::new();
        let trunk = service
            .create(
                "michael/ENG-21-trunk-child",
                CreateOptions {
                    fetch_origin: false,
                    run_install: false,
                    ..CreateOptions::default()
                },
                &cancellation,
            )
            .await
            .unwrap();
        let parent = service
            .create(
                "michael/ENG-22-parent",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let child = service
            .create(
                "michael/ENG-23-child",
                CreateOptions {
                    base: Some("michael/ENG-22-parent".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        for (slug, expected_base) in [
            ("ENG-21-trunk-child", "main"),
            ("ENG-23-child", "michael/ENG-22-parent"),
        ] {
            let slug = slug.to_owned();
            let state = tokio::task::spawn_blocking({
                let path = service.config.state.path.clone();
                let identity = service.config.state.identity.clone();
                move || {
                    Store::open_read_only(path, identity)
                        .unwrap()
                        .read_slug_state(&slug)
                        .unwrap()
                        .unwrap()
                }
            })
            .await
            .unwrap();
            assert_eq!(state["baseBranch"], expected_base);
            assert!(state["baseSha"].as_str().is_some());
        }
        // Avoid leaving fixture checkouts around so worktree metadata is checked
        // by the same removal implementation this test exercises elsewhere.
        for target in [child.target, parent.target, trunk.target] {
            service
                .remove(
                    &target,
                    RemoveOptions {
                        force: true,
                        delete_branch: true,
                        landed: true,
                        removed_snapshot: None,
                        require_idle_agents: false,
                    },
                    &cancellation,
                )
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn dirty_checkout_refuses_removal_without_explicit_force() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let cleanup_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = cleanup_ran.clone();
        let service = service.with_before_remove(move |_target, _cancellation| {
            let observed = observed.clone();
            async move {
                observed.store(true, std::sync::atomic::Ordering::SeqCst);
                Vec::new()
            }
        });
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-9-dirty",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        fs::write(
            Path::new(&created.target.path).join("tracked.txt"),
            "dirty\n",
        )
        .await
        .unwrap();
        assert!(matches!(
            service.remove(&created.target, RemoveOptions::default(), &cancellation).await,
            Err(LifecycleError::Refused(message)) if message.contains("uncommitted")
        ));
        assert!(!cleanup_ran.load(std::sync::atomic::Ordering::SeqCst));
        assert!(Path::new(&created.target.path).exists());
    }

    #[tokio::test]
    async fn cleanup_is_refused_while_its_agent_is_busy_and_an_explicit_removal_is_not() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let stopped = Arc::new(AtomicBool::new(false));
        let checked = Arc::new(AtomicUsize::new(0));
        let service = service
            .with_before_remove({
                let stopped = stopped.clone();
                move |_target, _cancellation| {
                    let stopped = stopped.clone();
                    async move {
                        stopped.store(true, SeqCst);
                        Vec::new()
                    }
                }
            })
            .with_idle_agent_check({
                let checked = checked.clone();
                move |target: WorktreeTarget, _cancellation| {
                    let checked = checked.clone();
                    async move {
                        checked.fetch_add(1, SeqCst);
                        Err(format!("{}: an agent is working", target.slug()))
                    }
                }
            });
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-9-busy",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let cleanup = RemoveOptions {
            require_idle_agents: true,
            ..RemoveOptions::default()
        };
        assert!(matches!(
            service.remove(&created.target, cleanup, &cancellation).await,
            Err(LifecycleError::AgentNotIdle(message))
                if message.contains("an agent is working") && message.contains("nothing was removed")
        ));
        assert_eq!(checked.load(SeqCst), 1);
        assert!(
            !stopped.load(SeqCst),
            "sessions were stopped for a refused cleanup"
        );
        assert!(Path::new(&created.target.path).exists());

        // `wt rm` and `d` are a person's decision: no agent check.
        service
            .remove(&created.target, RemoveOptions::default(), &cancellation)
            .await
            .unwrap();
        assert_eq!(checked.load(SeqCst), 1);
        assert!(stopped.load(SeqCst));
        assert!(!Path::new(&created.target.path).exists());
    }

    /// Commits a stopped rebase already replayed live only on its detached
    /// HEAD; a clean, pushed branch mid-rebase must not be removable.
    #[tokio::test]
    async fn a_stopped_rebase_refuses_removal_without_explicit_force() {
        let (_scratch, service, runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-10-rebasing",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let path = Path::new(&created.target.path);
        let git_dir = runner
            .run(
                CommandSpec::new("git")
                    .args(["rev-parse", "--absolute-git-dir"])
                    .cwd(path),
                &cancellation,
            )
            .await
            .unwrap()
            .stdout_text();
        let clean = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert!(!clean.hazards.iter().any(|h| h == IN_PROGRESS_HAZARD));
        fs::create_dir(Path::new(git_dir.trim()).join("rebase-merge"))
            .await
            .unwrap();
        let rebasing = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert!(rebasing.hazards.iter().any(|h| h == IN_PROGRESS_HAZARD));
        assert!(matches!(
            service.remove(&created.target, RemoveOptions::default(), &cancellation).await,
            Err(LifecycleError::Refused(message)) if message.contains("rebase")
        ));
        assert!(path.exists());
    }

    /// A checkout deleted while Git kept its registration stays on the board
    /// as live. `rm` must finish it without the checkout, keeping the branch
    /// unless forced, since its commits can no longer be checked.
    #[tokio::test]
    async fn a_registration_whose_checkout_is_gone_can_still_be_removed() {
        let (_scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-11-orphaned",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        fs::remove_dir_all(&created.target.path).await.unwrap();
        let registered = |service: &LifecycleService| {
            let cancellation = cancellation.clone();
            let slug = created.target.slug().to_owned();
            let service = service.clone();
            async move {
                service
                    .repository
                    .inventory(&cancellation)
                    .await
                    .unwrap()
                    .iter()
                    .any(|row| row.target.slug() == slug)
            }
        };
        assert!(registered(&service).await);

        let revision = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(revision.hazards, [MISSING_CHECKOUT_HAZARD]);
        assert!(is_lost_work_hazard(MISSING_CHECKOUT_HAZARD));
        let delete_branch = RemoveOptions {
            delete_branch: true,
            ..RemoveOptions::default()
        };
        assert!(matches!(
            service
                .remove_with_revision(&created.target, delete_branch, &revision, &cancellation)
                .await,
            Err(LifecycleError::Refused(message)) if message.contains("already gone")
        ));
        assert!(registered(&service).await);

        let result = service
            .remove_with_revision(
                &created.target,
                RemoveOptions::default(),
                &revision,
                &cancellation,
            )
            .await
            .unwrap();
        assert!(result.removed && !result.deleted_branch);
        assert!(!registered(&service).await);
        let branch = runner
            .run(
                CommandSpec::new("git")
                    .args([
                        "show-ref",
                        "--verify",
                        "--quiet",
                        "refs/heads/michael/ENG-11-orphaned",
                    ])
                    .cwd(&main),
                &cancellation,
            )
            .await
            .unwrap();
        assert!(branch.status.success());
    }

    #[tokio::test]
    async fn removal_revision_hashes_large_patches_and_rejects_changes_after_confirmation() {
        let (_scratch, service, runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-78-large-revision",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let path = Path::new(&created.target.path);
        let mut content = vec![b'a'; PROCESS_OUTPUT_LIMIT + 1024];
        content.push(b'\n');
        fs::write(path.join("tracked.txt"), &content).await.unwrap();
        let unstaged = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(unstaged.hazards, [UNCOMMITTED_HAZARD]);
        runner
            .run(
                CommandSpec::new("git")
                    .args(["add", "tracked.txt"])
                    .cwd(path),
                &cancellation,
            )
            .await
            .unwrap()
            .checked("git")
            .unwrap();
        let staged = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert_ne!(unstaged.digest, staged.digest);
        // A change beyond the old capture boundary must remain part of the
        // proof, including when forced removal was confirmed while dirty.
        content[PROCESS_OUTPUT_LIMIT + 1] = b'b';
        fs::write(path.join("tracked.txt"), &content).await.unwrap();
        let changed = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert_ne!(staged.digest, changed.digest);
        let result = service
            .remove_with_revision(
                &created.target,
                RemoveOptions {
                    force: true,
                    ..RemoveOptions::default()
                },
                &staged,
                &cancellation,
            )
            .await;
        assert!(
            matches!(result, Err(LifecycleError::Refused(message)) if message.contains("changed"))
        );
        assert!(path.exists());
    }

    #[test]
    fn untracked_snapshot_hashes_large_files_and_honors_cancellation() {
        let scratch = tempfile::tempdir().unwrap();
        let mut content = vec![b'a'; PROCESS_OUTPUT_LIMIT + 1024];
        let path = scratch.path().join("large");
        std::fs::write(&path, &content).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let cancellation = CancellationToken::new();
        let first = untracked_metadata(
            scratch.path(),
            b"large\0",
            Some(UNTRACKED_HASH_BUDGET),
            &cancellation,
        )
        .unwrap();
        content[PROCESS_OUTPUT_LIMIT + 1] = b'b';
        std::fs::write(&path, &content).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let second = untracked_metadata(
            scratch.path(),
            b"large\0",
            Some(UNTRACKED_HASH_BUDGET),
            &cancellation,
        )
        .unwrap();
        assert_ne!(first, second);
        cancellation.cancel();
        assert!(matches!(
            untracked_metadata(scratch.path(), b"large\0", Some(UNTRACKED_HASH_BUDGET), &cancellation),
            Err(UntrackedSnapshotError::Unsafe(message)) if message.contains("cancelled")
        ));
        assert!(matches!(
            untracked_metadata(
                scratch.path(),
                b"vanished\0",
                Some(UNTRACKED_HASH_BUDGET),
                &CancellationToken::new()
            ),
            Err(UntrackedSnapshotError::Changed(_))
        ));
    }

    #[tokio::test]
    async fn force_removal_revision_rejects_changed_diff_even_when_hazard_label_is_same() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let cleanup_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = cleanup_ran.clone();
        let service = service.with_before_remove(move |_target, _cancellation| {
            let observed = observed.clone();
            async move {
                observed.store(true, std::sync::atomic::Ordering::SeqCst);
                Vec::new()
            }
        });
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-77-revision",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let path = Path::new(&created.target.path);
        fs::write(path.join("tracked.txt"), "first dirty content\n")
            .await
            .unwrap();
        let first = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(first.hazards, ["uncommitted changes"]);
        fs::write(path.join("tracked.txt"), "second dirty content\n")
            .await
            .unwrap();
        let second = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(second.hazards, first.hazards);
        assert_ne!(second.digest, first.digest);
        fs::write(path.join("untracked same-size.txt"), "alpha\n")
            .await
            .unwrap();
        let third = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        fs::write(path.join("untracked same-size.txt"), "bravo\n")
            .await
            .unwrap();
        let fourth = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(third.hazards, fourth.hazards);
        assert_ne!(third.digest, fourth.digest);
        let result = service
            .remove_with_revision(
                &created.target,
                RemoveOptions {
                    force: true,
                    delete_branch: true,
                    landed: false,
                    removed_snapshot: None,
                    require_idle_agents: false,
                },
                &first,
                &cancellation,
            )
            .await;
        assert!(matches!(result, Err(LifecycleError::Refused(_))));
        assert!(!cleanup_ran.load(std::sync::atomic::Ordering::SeqCst));
        assert!(path.exists());
    }

    async fn write_executable(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, contents).await.unwrap();
        let mut permissions = fs::metadata(path).await.unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).await.unwrap();
    }

    #[tokio::test]
    async fn committed_but_unpushed_work_refuses_removal() {
        let (_scratch, service, runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-10-unpushed",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let path = PathBuf::from(&created.target.path);
        fs::write(path.join("tracked.txt"), "new work\n")
            .await
            .unwrap();
        run(&runner, &path, &["add", "tracked.txt"]).await;
        run(&runner, &path, &["commit", "-m", "unpublished work"]).await;
        assert!(matches!(
            service
                .remove(&created.target, RemoveOptions::default(), &cancellation)
                .await,
            Err(LifecycleError::Refused(message)) if message.contains("unpushed commit")
        ));
        assert!(path.exists());
    }

    /// Landing evidence covers the pushed head. A commit made after the push
    /// exists only locally, so even a confirmed-landed cleanup refuses it.
    #[tokio::test]
    async fn landed_cleanup_still_refuses_commits_beyond_the_origin_branch() {
        let (scratch, service, runner, main, _root) = setup().await;
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let service = service.with_idle_agent_check({
            let busy = busy.clone();
            move |_, _| {
                let busy = busy.load(std::sync::atomic::Ordering::SeqCst);
                async move {
                    if busy {
                        Err("an agent is working".to_owned())
                    } else {
                        Ok(Box::new(()) as Box<dyn Send>)
                    }
                }
            }
        });
        let cancellation = CancellationToken::new();
        let remote = scratch.path().join("origin.git");
        run(
            &runner,
            scratch.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        )
        .await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let created = service
            .create(
                "michael/ENG-11-landed",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let path = PathBuf::from(&created.target.path);
        fs::write(path.join("tracked.txt"), "merged work\n")
            .await
            .unwrap();
        run(&runner, &path, &["commit", "-am", "merged work"]).await;
        run(&runner, &path, &["push", "origin", "michael/ENG-11-landed"]).await;
        fs::write(path.join("tracked.txt"), "after the merge\n")
            .await
            .unwrap();
        run(&runner, &path, &["commit", "-am", "local only"]).await;
        let candidate = CleanupCandidate {
            target: created.target.clone(),
            landed: true,
        };
        let refused = service
            .cleanup(std::slice::from_ref(&candidate), &cancellation)
            .await;
        assert!(
            matches!(&refused[..], [Err(LifecycleError::Refused(message))] if message.contains("1 unpushed commit")),
            "{refused:?}"
        );
        assert!(path.exists());

        run(&runner, &path, &["push", "origin", "michael/ENG-11-landed"]).await;
        // Cleanup is never a person's decision: a busy agent keeps the row.
        busy.store(true, std::sync::atomic::Ordering::SeqCst);
        let refused = service
            .cleanup(std::slice::from_ref(&candidate), &cancellation)
            .await;
        assert!(
            matches!(&refused[..], [Err(LifecycleError::AgentNotIdle(message))] if message.contains("an agent is working")),
            "{refused:?}"
        );
        assert!(path.exists());
        busy.store(false, std::sync::atomic::Ordering::SeqCst);
        let removed = service.cleanup(&[candidate], &cancellation).await;
        assert!(
            matches!(&removed[..], [Ok(result)] if result.removed),
            "{removed:?}"
        );
        assert!(!path.exists());
    }

    /// A pull request merged from the pushed head and the branch was rebased
    /// onto the newer base afterwards. Its local commits are the base's own
    /// and a copy of the pushed work: the refs origin gave show that nothing
    /// here exists nowhere else, with or without an advertised base tip.
    #[tokio::test]
    async fn landed_cleanup_does_not_count_commits_the_published_base_holds_by_patch() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let remote = scratch.path().join("origin.git");
        run(
            &runner,
            scratch.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        )
        .await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let branch = "michael/ENG-12-rebased";
        let target = linked(&service, branch).await;
        let path = PathBuf::from(&target.path);
        fs::write(path.join("work.txt"), "merged work\n")
            .await
            .unwrap();
        run(&runner, &path, &["add", "work.txt"]).await;
        run(&runner, &path, &["commit", "-m", "merged work"]).await;
        run(&runner, &path, &["push", "origin", branch]).await;
        fs::write(main.join("tracked.txt"), "trunk moved\n")
            .await
            .unwrap();
        run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
        let moved = rev(&runner, &main, "refs/heads/main").await;
        run(&runner, &main, &["merge", "--no-ff", "-m", "merge", branch]).await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let tip = rev(&runner, &main, "refs/heads/main").await;
        run(&runner, &path, &["rebase", &moved]).await;

        let hazards = |base_tip: Option<String>| {
            let (service, target, cancellation) = (&service, &target, &cancellation);
            async move {
                service
                    .removal_hazards_on(target, true, base_tip.as_deref(), cancellation)
                    .await
                    .unwrap()
            }
        };
        assert!(hazards(None).await.is_empty());
        assert!(hazards(Some(tip.clone())).await.is_empty());
        assert!(hazards(Some("0".repeat(40))).await.is_empty());
        // Without the pushed branch to compare with, only a readable base
        // tip can prove it: a base that cannot be read leaves the count of
        // the branch's own commit (the trunk commit it sits on is origin's).
        let pushed_ref = format!("refs/remotes/origin/{branch}");
        let pushed = rev(&runner, &path, &pushed_ref).await;
        let behind = format!("{pushed}~1");
        run(&runner, &path, &["update-ref", &pushed_ref, &behind]).await;
        assert!(hazards(Some(tip.clone())).await.is_empty());
        assert_eq!(hazards(Some("0".repeat(40))).await, [unpushed_hazard(1)]);
        assert_eq!(hazards(None).await, [unpushed_hazard(1)]);
        run(&runner, &path, &["update-ref", &pushed_ref, &pushed]).await;

        fs::write(path.join("work.txt"), "after the merge\n")
            .await
            .unwrap();
        run(&runner, &path, &["commit", "-am", "local only"]).await;
        assert_eq!(hazards(Some(tip.clone())).await, [unpushed_hazard(1)]);
        run(&runner, &path, &["reset", "-q", "--hard", "HEAD~1"]).await;

        // Removal reads the same hazards under its lock from the witness.
        let mut revision = service
            .removal_revision_on(&target, true, Some(&tip), &cancellation)
            .await
            .unwrap();
        assert!(revision.hazards.is_empty(), "{:?}", revision.hazards);
        revision.published_base = Some(Box::new(("refs/heads/main".into(), tip)));
        let removed = service
            .remove_with_revision(
                &target,
                RemoveOptions {
                    landed: true,
                    ..RemoveOptions::default()
                },
                &revision,
                &cancellation,
            )
            .await
            .unwrap();
        assert!(removed.removed);
        assert!(!path.exists());
    }

    /// Matching patches are not the whole proof. A merge commit carries a
    /// resolution `git cherry` never looks at: work that exists only here.
    /// A copy of the pushed commit is not, whatever the base did with it.
    #[tokio::test]
    async fn landed_cleanup_counts_an_unpushed_merge_and_a_reapplied_revert() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let remote = scratch.path().join("origin.git");
        run(
            &runner,
            scratch.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        )
        .await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let branch = "michael/ENG-13-merge";
        let target = linked(&service, branch).await;
        let path = PathBuf::from(&target.path);
        fs::write(path.join("work.txt"), "merged work\n")
            .await
            .unwrap();
        run(&runner, &path, &["add", "work.txt"]).await;
        run(&runner, &path, &["commit", "-m", "merged work"]).await;
        let pushed = rev(&runner, &path, "HEAD").await;
        run(&runner, &path, &["push", "origin", branch]).await;
        fs::write(main.join("tracked.txt"), "trunk moved\n")
            .await
            .unwrap();
        run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
        let moved = rev(&runner, &main, "refs/heads/main").await;
        run(&runner, &main, &["merge", "--no-ff", "-m", "merge", branch]).await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let merged = rev(&runner, &main, "refs/heads/main").await;
        let hazards = |base_tip: String| {
            let (service, target, cancellation) = (&service, &target, &cancellation);
            async move {
                service
                    .removal_hazards_on(target, true, Some(&base_tip), cancellation)
                    .await
                    .unwrap()
            }
        };

        // A merge of the base whose resolution adds content of its own.
        run(&runner, &path, &["merge", "--no-ff", "--no-commit", &moved]).await;
        fs::write(path.join("work.txt"), "resolved by hand\n")
            .await
            .unwrap();
        run(&runner, &path, &["commit", "-am", "merge trunk"]).await;
        assert_eq!(hazards(merged.clone()).await, [unpushed_hazard(1)]);
        run(&runner, &path, &["reset", "-q", "--hard", &pushed]).await;

        // The base reverts the work; the rebased branch still applies it.
        run(&runner, &main, &["revert", "--no-edit", &pushed]).await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let reverted = rev(&runner, &main, "refs/heads/main").await;
        run(&runner, &path, &["rebase", &moved]).await;
        assert!(hazards(merged).await.is_empty());
        // The base reverted the work, but origin's branch still holds the
        // commit this one copies, so removing the checkout loses nothing.
        assert!(hazards(reverted.clone()).await.is_empty());
        // With the pushed branch behind, the base is all there is to compare
        // with, and a base that reverted the patch does not hold it.
        let pushed_ref = format!("refs/remotes/origin/{branch}");
        let behind = format!("{pushed}~1");
        run(&runner, &path, &["update-ref", &pushed_ref, &behind]).await;
        assert_eq!(hazards(reverted).await, [unpushed_hazard(1)]);
    }

    /// Removal deletes the branch the checkout is on only when wt has a claim
    /// to it. A checkout `gh pr close --delete-branch` switched to the trunk,
    /// to the production branch or to origin's default branch keeps that
    /// branch, forced or not; one on another branch than wt made it for keeps
    /// it unless forced; an ordinary row's branch goes.
    #[tokio::test]
    async fn removal_never_deletes_a_branch_wt_has_no_claim_to() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let remote = scratch.path().join("origin.git");
        run(
            &runner,
            scratch.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        )
        .await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["branch", "production"]).await;
        run(&runner, &main, &["branch", "release"]).await;
        run(&runner, &main, &["push", "origin", "main", "release"]).await;
        run(
            &runner,
            &main,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/release",
            ],
        )
        .await;
        let remove = |branch: &'static str, onto: Option<&'static str>, force: bool| {
            let (service, runner, cancellation, main) = (&service, &runner, &cancellation, &main);
            async move {
                let mut target = linked(service, branch).await;
                let path = PathBuf::from(&target.path);
                if let Some(onto) = onto {
                    run(
                        runner,
                        &path,
                        &["checkout", "-q", "--ignore-other-worktrees", onto],
                    )
                    .await;
                    target.branch = onto.into();
                }
                let result = service
                    .remove(
                        &target,
                        RemoveOptions {
                            delete_branch: true,
                            force,
                            ..RemoveOptions::default()
                        },
                        cancellation,
                    )
                    .await
                    .unwrap();
                assert!(result.removed);
                let exists = |name: &str| {
                    let name = format!("refs/heads/{name}");
                    let main = main.to_path_buf();
                    async move {
                        let mut spec = CommandSpec::new("git").args([
                            "rev-parse",
                            "--verify",
                            "--quiet",
                            name.as_str(),
                        ]);
                        spec.cwd = Some(main);
                        runner
                            .run(spec, &CancellationToken::new())
                            .await
                            .unwrap()
                            .status
                            .success()
                    }
                };
                (result, exists(onto.unwrap_or(branch)).await)
            }
        };
        let (result, kept) = remove("michael/ENG-41-trunk", Some("main"), false).await;
        assert!(kept && !result.deleted_branch);
        assert_eq!(
            result.kept_branch.as_deref(),
            Some("kept branch main: it is the configured trunk ([branch] base)")
        );
        let (result, kept) = remove("michael/ENG-42-production", Some("production"), true).await;
        assert!(kept, "force never deletes a protected branch");
        assert_eq!(
            result.kept_branch.as_deref(),
            Some(
                "kept branch production: it is the configured production branch ([branch] production)"
            )
        );
        let (result, kept) = remove("michael/ENG-43-default", Some("release"), true).await;
        assert!(kept);
        assert_eq!(
            result.kept_branch.as_deref(),
            Some("kept branch release: it is the repository's default branch (origin/HEAD)")
        );
        let (result, kept) = remove("michael/ENG-44-plain", None, false).await;
        assert!(!kept && result.deleted_branch && result.kept_branch.is_none());
        fixture_off_branch(&service, &runner, &cancellation).await;
    }

    /// A checkout on another branch than the one wt recorded for the row
    /// keeps that branch unless the removal is forced.
    async fn fixture_off_branch(
        service: &LifecycleService,
        runner: &ProcessRunner,
        cancellation: &CancellationToken,
    ) {
        for force in [false, true] {
            let recorded = if force {
                "michael/ENG-46-forced"
            } else {
                "michael/ENG-45-recorded"
            };
            let side = if force { "side-forced" } else { "side" };
            let mut target = linked(service, recorded).await;
            let path = PathBuf::from(&target.path);
            let slug = target.slug().to_owned();
            service
                .mutate_store(cancellation, move |store| {
                    store.set_slug_branch(&slug, recorded)
                })
                .await
                .unwrap();
            run(runner, &path, &["checkout", "-q", "-b", side]).await;
            target.branch = side.into();
            let result = service
                .remove(
                    &target,
                    RemoveOptions {
                        delete_branch: true,
                        force,
                        ..RemoveOptions::default()
                    },
                    cancellation,
                )
                .await
                .unwrap();
            if force {
                assert!(result.deleted_branch, "{result:?}");
            } else {
                assert_eq!(
                    result.kept_branch.as_deref(),
                    Some(format!(
                        "kept branch side: the checkout is on side, not {recorded}, the branch wt made it for; force to delete it"
                    ).as_str())
                );
            }
        }
    }

    /// A branch pushed with one commit of its own and rebased onto a trunk
    /// that moved three commits is one commit from what origin has. The
    /// other three are origin's trunk: removal loses only the one.
    #[tokio::test]
    async fn unpushed_count_leaves_out_the_commits_a_rebase_brought_from_the_base() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let remote = scratch.path().join("origin.git");
        run(
            &runner,
            scratch.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        )
        .await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let branch = "michael/ENG-14-rebased";
        let target = linked(&service, branch).await;
        let path = PathBuf::from(&target.path);
        fs::write(path.join("work.txt"), "own work\n")
            .await
            .unwrap();
        run(&runner, &path, &["add", "work.txt"]).await;
        run(&runner, &path, &["commit", "-m", "own work"]).await;
        run(&runner, &path, &["push", "origin", branch]).await;
        for n in 0..3 {
            fs::write(main.join("tracked.txt"), format!("trunk {n}\n"))
                .await
                .unwrap();
            run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
        }
        run(&runner, &main, &["push", "origin", "main"]).await;
        run(&runner, &path, &["rebase", "refs/remotes/origin/main"]).await;
        let hazards = || async {
            service
                .removal_hazards_on(&target, false, None, &cancellation)
                .await
                .unwrap()
        };
        assert_eq!(hazards().await, [unpushed_hazard(1)]);
        // Trunk commits origin does not have yet still count: only origin's
        // refs vouch for a commit.
        fs::write(main.join("tracked.txt"), "local trunk\n")
            .await
            .unwrap();
        run(&runner, &main, &["commit", "-am", "local trunk"]).await;
        run(&runner, &path, &["rebase", "refs/heads/main"]).await;
        assert_eq!(hazards().await, [unpushed_hazard(2)]);
        // Once that is all pushed there is nothing to lose.
        run(&runner, &main, &["push", "origin", "main"]).await;
        run(&runner, &path, &["push", "--force", "origin", branch]).await;
        assert!(hazards().await.is_empty());
    }

    /// Nothing pushed: a parent with two commits only this machine has and
    /// a child stacked on it with one of its own. Removing the child loses
    /// what origin has nowhere, all three; a branch straight on the trunk
    /// loses its own one.
    #[tokio::test]
    async fn a_never_pushed_branch_counts_what_no_origin_ref_reaches() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let remote = scratch.path().join("origin.git");
        run(
            &runner,
            scratch.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        )
        .await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let commit = |path: PathBuf, text: &'static str| {
            let runner = &runner;
            async move {
                fs::write(path.join("work.txt"), text).await.unwrap();
                run(runner, &path, &["add", "work.txt"]).await;
                run(runner, &path, &["commit", "-m", text]).await;
            }
        };
        let hazards = |target: WorktreeTarget| {
            let (service, cancellation) = (&service, &cancellation);
            async move {
                service
                    .removal_hazards_on(&target, false, None, cancellation)
                    .await
                    .unwrap()
            }
        };
        let parent_branch = "michael/ENG-15-parent";
        let parent = linked(&service, parent_branch).await;
        commit(PathBuf::from(&parent.path), "parent one\n").await;
        commit(PathBuf::from(&parent.path), "parent two\n").await;
        let child = service
            .create(
                "michael/ENG-16-child",
                CreateOptions {
                    base: Some(format!("refs/heads/{parent_branch}")),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap()
            .target;
        commit(PathBuf::from(&child.path), "child\n").await;
        assert_eq!(hazards(child.clone()).await, [unpushed_hazard(3)]);
        assert_eq!(hazards(parent.clone()).await, [unpushed_hazard(2)]);
        // Once the parent is on origin, only the child's own commit is.
        run(
            &runner,
            Path::new(&parent.path),
            &["push", "origin", parent_branch],
        )
        .await;
        assert_eq!(hazards(child).await, [unpushed_hazard(1)]);

        let trunk = linked(&service, "michael/ENG-17-trunk").await;
        commit(PathBuf::from(&trunk.path), "own\n").await;
        assert_eq!(hazards(trunk).await, [unpushed_hazard(1)]);
    }

    #[tokio::test]
    async fn retired_rift_clones_remove_without_rift_and_keep_normal_safety_guards() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let cancellation = CancellationToken::new();
        let mut targets = Vec::new();
        for name in [
            "legacy-clean",
            "legacy-dirty",
            "legacy-unpushed",
            "legacy-verify",
        ] {
            let path = root.join(name);
            run(
                &runner,
                &main,
                &[
                    "clone",
                    "--no-hardlinks",
                    main.to_str().unwrap(),
                    path.to_str().unwrap(),
                ],
            )
            .await;
            run(&runner, &path, &["switch", "-c", name]).await;
            fs::write(path.join(".rift"), "fixture marker")
                .await
                .unwrap();
            fs::write(path.join(".git/info/exclude"), ".rift\n")
                .await
                .unwrap();
            targets.push(local_worktree_target(name, name, path.to_string_lossy()));
        }
        let dirty = Path::new(&targets[1].path);
        fs::write(dirty.join("tracked.txt"), "uncommitted work")
            .await
            .unwrap();
        let unpushed = Path::new(&targets[2].path);
        fs::write(unpushed.join("tracked.txt"), "unpublished work")
            .await
            .unwrap();
        run(&runner, unpushed, &["add", "tracked.txt"]).await;
        run(
            &runner,
            unpushed,
            &[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "private commit",
            ],
        )
        .await;
        // Publish the verify fixture's branch so its only hazard is the gate.
        run(
            &runner,
            Path::new(&targets[3].path),
            &["update-ref", "refs/remotes/origin/legacy-verify", "HEAD"],
        )
        .await;
        run(
            &runner,
            Path::new(&targets[3].path),
            &["branch", "--set-upstream-to", "origin/legacy-verify"],
        )
        .await;
        service
            .mutate_store(&cancellation, |store| {
                store.set_slug_work_status(
                    "legacy-verify",
                    Some(&wt_store::WorkStatusRecord {
                        state: "ready".into(),
                        at: "fixture".into(),
                        note: None,
                        risk: Some("low".into()),
                        sha: None,
                        by: None,
                        blocked_on: None,
                        verify_after_merge: Some("check the deployment".into()),
                        verify_in: None,
                        extra: Default::default(),
                    }),
                )
            })
            .await
            .unwrap();
        for (target, hazard) in [
            (&targets[1], "uncommitted changes"),
            (&targets[2], "unpushed commit"),
            (
                &targets[3],
                "still owes: check: check the deployment (in staging)",
            ),
        ] {
            let result = service
                .remove(target, RemoveOptions::default(), &cancellation)
                .await;
            assert!(
                matches!(result, Err(LifecycleError::Refused(ref message)) if message.contains(hazard)),
                "{result:?}"
            );
            assert!(Path::new(&target.path).exists());
        }
        service
            .remove(&targets[0], RemoveOptions::default(), &cancellation)
            .await
            .unwrap();
        assert!(!Path::new(&targets[0].path).exists());
        assert_eq!(
            fs::read_to_string(dirty.join("tracked.txt")).await.unwrap(),
            "uncommitted work"
        );
        assert_eq!(
            fs::read_to_string(unpushed.join("tracked.txt"))
                .await
                .unwrap(),
            "unpublished work"
        );
        assert!(main.join(".git").is_dir());
    }

    #[tokio::test]
    async fn retired_clone_removal_refuses_linked_git_metadata_and_cancellation() {
        let (_scratch, service, _runner, _main, root) = setup().await;
        let path = root.join("not-an-independent-clone");
        fs::create_dir(&path).await.unwrap();
        let path = fs::canonicalize(path).await.unwrap();
        fs::write(path.join(".rift"), "marker").await.unwrap();
        fs::write(path.join(".git"), "gitdir: elsewhere")
            .await
            .unwrap();
        assert!(matches!(
            service
                .remove_retired_clone(&path, &CancellationToken::new())
                .await,
            Err(LifecycleError::Refused(_))
        ));
        assert!(path.exists());
        fs::remove_file(path.join(".git")).await.unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(_main.join(".git"), path.join(".git")).unwrap();
            assert!(matches!(
                service
                    .remove_retired_clone(&path, &CancellationToken::new())
                    .await,
                Err(LifecycleError::Refused(_))
            ));
            assert!(_main.join(".git/HEAD").exists());
            fs::remove_file(path.join(".git")).await.unwrap();
        }
        fs::create_dir(path.join(".git")).await.unwrap();
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        assert!(matches!(
            service.remove_retired_clone(&path, &cancellation).await,
            Err(LifecycleError::Cancelled)
        ));
        assert!(path.exists());
    }

    async fn retired_clone_fixture(
        runner: &ProcessRunner,
        main: &Path,
        root: &Path,
        name: &str,
    ) -> WorktreeTarget {
        let path = root.join(name);
        run(
            runner,
            main,
            &[
                "clone",
                "--no-hardlinks",
                main.to_str().unwrap(),
                path.to_str().unwrap(),
            ],
        )
        .await;
        run(runner, &path, &["switch", "-c", name]).await;
        fs::write(path.join(".rift"), "fixture marker")
            .await
            .unwrap();
        fs::write(path.join(".git/info/exclude"), ".rift\n")
            .await
            .unwrap();
        local_worktree_target(name, name, path.to_string_lossy())
    }

    fn quarantines(root: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| GitRepository::is_removal_quarantine(&entry.file_name()))
            .map(|entry| entry.path())
            .collect()
    }

    #[tokio::test]
    async fn retired_clone_removal_survives_a_writer_recreating_git_entries() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let target = retired_clone_fixture(&runner, &main, &root, "busy-clone").await;
        let path = PathBuf::from(&target.path);
        let cookies = path.join(".git/fsmonitor--daemon/cookies");
        std::fs::create_dir_all(&cookies).unwrap();
        for index in 0..2000 {
            std::fs::write(cookies.join(format!("seed-{index}")), "").unwrap();
        }
        // Model a daemon that keeps writing cookies into the directory it
        // already holds, wherever it has been renamed to. It never recreates
        // parents, so it cannot resurrect the original checkout path.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writer = std::thread::spawn({
            let stop = Arc::clone(&stop);
            let writes = Arc::clone(&writes);
            let root = root.clone();
            move || {
                let mut first_quarantine_write = None::<std::time::Instant>;
                let mut index = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if first_quarantine_write
                        .is_some_and(|at| at.elapsed() > Duration::from_millis(300))
                    {
                        break;
                    }
                    for directory in quarantines(&root) {
                        let cookies = directory.join(".git/fsmonitor--daemon/cookies");
                        index += 1;
                        if std::fs::write(cookies.join(format!("live-{index}")), "").is_ok() {
                            first_quarantine_write.get_or_insert_with(std::time::Instant::now);
                            writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    std::thread::yield_now();
                }
            }
        });
        let result = service
            .remove(&target, RemoveOptions::default(), &CancellationToken::new())
            .await;
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
        assert!(!path.exists(), "original checkout path must be gone");
        // The writer stops 300ms after its first quarantine write, before the
        // third bounded attempt, so deletion must finish. Without the retry,
        // this fixture fails with `Directory not empty`.
        let removed = result.unwrap();
        assert!(removed.removed);
        assert!(quarantines(&root).is_empty(), "{:?}", quarantines(&root));
        let removed = service
            .mutate_store(&CancellationToken::new(), |store| {
                store.read_removed_worktrees()
            })
            .await
            .unwrap();
        assert!(removed.iter().any(|entry| entry.slug == "busy-clone"));
        assert!(
            writes.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "the writer never raced the deletion"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn undeletable_quarantine_is_a_warning_after_a_successful_removal() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let target = retired_clone_fixture(&runner, &main, &root, "stuck-clone").await;
        let locked = Path::new(&target.path).join(".git/locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("file"), "").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = service
            .remove(&target, RemoveOptions::default(), &CancellationToken::new())
            .await;
        let left = quarantines(&root);
        for directory in &left {
            let _ = std::fs::set_permissions(
                directory.join(".git/locked"),
                std::fs::Permissions::from_mode(0o700),
            );
        }
        let result = result.expect("the removal is past its commit point");
        assert!(result.removed);
        assert_eq!(left.len(), 1);
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains(&*left[0].to_string_lossy())
                    && warning.contains("manually")),
            "{:?}",
            result.warnings
        );
        assert!(!Path::new(&target.path).exists());
        let removed = service
            .mutate_store(&CancellationToken::new(), |store| {
                store.read_removed_worktrees()
            })
            .await
            .unwrap();
        assert!(removed.iter().any(|entry| entry.slug == "stuck-clone"));
    }

    #[tokio::test]
    async fn quarantine_rename_refuses_a_replaced_checkout_and_inventory_ignores_quarantines() {
        let (_scratch, service, runner, main, root) = setup().await;
        let path = root.join("swapped");
        fs::create_dir(&path).await.unwrap();
        let verified = directory_identity(&std::fs::symlink_metadata(&path).unwrap());
        // Keep the original inode alive elsewhere so it cannot be reused.
        fs::rename(&path, root.join("held-original")).await.unwrap();
        fs::create_dir(&path).await.unwrap();
        fs::write(path.join("replacement.txt"), "keep me")
            .await
            .unwrap();
        assert!(matches!(
            quarantine_checkout(&path, verified, false).await,
            Err(LifecycleError::Refused(ref message)) if message.contains("identity changed")
        ));
        assert_eq!(
            fs::read_to_string(path.join("replacement.txt"))
                .await
                .unwrap(),
            "keep me"
        );
        assert!(quarantines(&root).is_empty());

        // A matching identity is moved aside, not deleted, and the moved
        // clone is invisible to inventory and therefore to maintenance.
        let target = retired_clone_fixture(&runner, &main, &root, "aside").await;
        let clone = PathBuf::from(&target.path);
        let identity = directory_identity(&std::fs::symlink_metadata(&clone).unwrap());
        let inventory = service
            .repository
            .inventory(&CancellationToken::new())
            .await
            .unwrap();
        assert!(inventory.iter().any(|row| row.target.slug() == "aside"));
        let quarantine = quarantine_checkout(&clone, identity, false).await.unwrap();
        assert!(!clone.exists());
        assert!(quarantine.path().join(".git/HEAD").exists());
        let inventory = service
            .repository
            .inventory(&CancellationToken::new())
            .await
            .unwrap();
        assert!(
            inventory
                .iter()
                .all(|row| !GitRepository::is_removal_quarantine(
                    Path::new(&row.target.path).file_name().unwrap()
                )),
            "{inventory:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn removal_stops_the_checkout_fsmonitor_daemon_before_deleting() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let target = retired_clone_fixture(&runner, &main, &root, "watched").await;
        let path = PathBuf::from(&target.path);
        run(&runner, &path, &["-c", "core.fsmonitor=true", "status"]).await;
        let ipc = path.join(".git/fsmonitor--daemon.ipc");
        if !ipc.exists() {
            // This Git build has no builtin fsmonitor; nothing to stop.
            return;
        }
        let row = service
            .find_live_target(&target, &CancellationToken::new())
            .await
            .unwrap();
        service
            .stop_fsmonitor(&row, &path, &CancellationToken::new())
            .await;
        assert!(!ipc.exists(), "daemon IPC must be gone after stop");
        run(&runner, &path, &["-c", "core.fsmonitor=true", "status"]).await;
        assert!(ipc.exists());
        service
            .remove(&target, RemoveOptions::default(), &CancellationToken::new())
            .await
            .unwrap();
        assert!(!path.exists());
        assert!(quarantines(&root).is_empty());
    }

    #[tokio::test]
    async fn retired_clone_removal_waits_for_in_flight_clone_maintenance() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let target = retired_clone_fixture(&runner, &main, &root, "maintained").await;
        let held = service
            .repository
            .lock_clone_maintenance("maintained", &CancellationToken::new())
            .await
            .unwrap();
        let removal = tokio::spawn({
            let service = service.clone();
            let target = target.clone();
            async move {
                service
                    .remove(&target, RemoveOptions::default(), &CancellationToken::new())
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            Path::new(&target.path).join(".git/HEAD").exists(),
            "removal must not delete while clone maintenance is running"
        );
        assert!(!removal.is_finished());
        drop(held);
        removal.await.unwrap().unwrap();
        assert!(!Path::new(&target.path).exists());
    }

    /// Commit `content` to `tracked.txt` on a new branch `branch`, then
    /// return to `back`, leaving HEAD with nothing unpushed.
    async fn commit_on_side_branch(
        runner: &ProcessRunner,
        path: &Path,
        branch: &str,
        content: &str,
        back: &str,
    ) {
        run(runner, path, &["switch", "-c", branch]).await;
        fs::write(path.join("tracked.txt"), content).await.unwrap();
        run(runner, path, &["commit", "-am", "side work"]).await;
        run(runner, path, &["switch", back]).await;
    }

    #[tokio::test]
    async fn clone_removal_refuses_commits_held_only_by_another_local_branch() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let cancellation = CancellationToken::new();
        let target = retired_clone_fixture(&runner, &main, &root, "side-work").await;
        let path = PathBuf::from(&target.path);
        commit_on_side_branch(&runner, &path, "experiment", "only here\n", "side-work").await;
        let tip = String::from_utf8(run(&runner, &path, &["rev-parse", "experiment"]).await)
            .unwrap()
            .trim()
            .to_owned();

        let hazards = service
            .removal_hazards(&target, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(
            hazards,
            [format!(
                "1 unpushed commit on branch experiment ({})",
                &tip[..10]
            )]
        );
        assert!(is_lost_work_hazard(&hazards[0]));
        // Landing proof covers the row's own branch, never its siblings.
        for landed in [false, true] {
            let result = service
                .remove(
                    &target,
                    RemoveOptions {
                        landed,
                        ..RemoveOptions::default()
                    },
                    &cancellation,
                )
                .await;
            assert!(
                matches!(result, Err(LifecycleError::Refused(ref message))
                    if message.contains("unpushed commit on branch experiment")),
                "{result:?}"
            );
        }
        assert_eq!(
            String::from_utf8(run(&runner, &path, &["rev-parse", "experiment"]).await)
                .unwrap()
                .trim(),
            tip
        );

        // Once origin carries the commits the clone holds nothing alone.
        run(
            &runner,
            &path,
            &["update-ref", "refs/remotes/origin/experiment", "experiment"],
        )
        .await;
        // A branch origin has may carry a pull request: one more thing to
        // know before the clone can go.
        let pending = service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await;
        assert!(
            matches!(pending, Err(LifecycleError::Refused(ref message))
                if message.contains(&wt_core::unknown_pr_hazard("experiment"))),
            "{pending:?}"
        );
        let location = service.config.state.clone();
        Store::open(location.path, location.identity)
            .unwrap()
            .record_other_branches(
                target.slug(),
                None,
                &[wt_core::OtherBranch {
                    branch: "experiment".into(),
                    state: wt_core::OtherPrState::None,
                    checked_at_ms: Some(now_ms()),
                    ..wt_core::OtherBranch::default()
                }],
            )
            .unwrap();
        service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await
            .unwrap();
        assert!(!path.exists());
    }

    async fn rev(runner: &ProcessRunner, path: &Path, revision: &str) -> String {
        String::from_utf8(run(runner, path, &["rev-parse", revision]).await)
            .unwrap()
            .trim()
            .to_owned()
    }

    #[tokio::test]
    async fn clone_removal_ignores_only_its_own_branch_restack_backups() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let cancellation = CancellationToken::new();
        let target = retired_clone_fixture(&runner, &main, &root, "restacked").await;
        let path = PathBuf::from(&target.path);
        for backup in [
            "backup/restack-1700000000000-restacked",
            "backup/stack-sync-2026-10-01T120000000Z-restacked",
        ] {
            commit_on_side_branch(&runner, &path, backup, "before the restack\n", "restacked")
                .await;
        }
        assert_eq!(
            service
                .removal_hazards(&target, false, &cancellation)
                .await
                .unwrap(),
            Vec::<String>::new()
        );

        for foreign in ["backup/restack-1700000000000-sibling", "backup/restacked"] {
            commit_on_side_branch(&runner, &path, foreign, "someone else's\n", "restacked").await;
            let result = service
                .remove(&target, RemoveOptions::default(), &cancellation)
                .await;
            let expected = format!("1 unpushed commit on branch {foreign} ");
            assert!(
                matches!(result, Err(LifecycleError::Refused(ref message)) if message.contains(&expected)),
                "{result:?}"
            );
            assert!(path.exists());
            run(&runner, &path, &["branch", "-D", foreign]).await;
        }

        service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await
            .unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn clone_removal_refuses_a_stash_held_only_by_the_clone() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let cancellation = CancellationToken::new();
        let target = retired_clone_fixture(&runner, &main, &root, "stashed").await;
        let path = PathBuf::from(&target.path);
        fs::write(path.join("tracked.txt"), "shelved\n")
            .await
            .unwrap();
        run(&runner, &path, &["stash"]).await;
        let stash = rev(&runner, &path, "refs/stash").await;

        let result = service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await;
        let expected = format!("1 stash (latest {})", &stash[..10]);
        assert!(
            matches!(result, Err(LifecycleError::Refused(ref message)) if message.contains(&expected)),
            "{result:?}"
        );
        assert_eq!(rev(&runner, &path, "refs/stash").await, stash);
    }

    /// A Rift clone starts as a copy of the main clone's refs. What the main
    /// clone still holds is not lost with the copy; what it dropped is.
    #[tokio::test]
    async fn clone_removal_allows_refs_the_main_clone_still_holds() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let cancellation = CancellationToken::new();
        commit_on_side_branch(&runner, &main, "shared", "main-local work\n", "main").await;
        fs::write(main.join("tracked.txt"), "main stash\n")
            .await
            .unwrap();
        run(&runner, &main, &["stash"]).await;
        let target = retired_clone_fixture(&runner, &main, &root, "copied").await;
        let path = PathBuf::from(&target.path);
        // `git clone` turns the source's branches into remote-tracking refs;
        // a Rift copy keeps them as local branches with no such ref.
        run(&runner, &path, &["branch", "shared", "origin/shared"]).await;
        run(
            &runner,
            &path,
            &["update-ref", "-d", "refs/remotes/origin/shared"],
        )
        .await;
        run(&runner, &path, &["fetch", "origin", "refs/stash"]).await;
        run(&runner, &path, &["stash", "store", "FETCH_HEAD"]).await;
        assert_eq!(
            service
                .removal_hazards(&target, false, &cancellation)
                .await
                .unwrap(),
            Vec::<String>::new()
        );

        // The main clone moving on keeps the copies: its branch still
        // contains the copied tip, and its stash list still has the entry.
        run(&runner, &main, &["switch", "shared"]).await;
        fs::write(main.join("tracked.txt"), "later\n")
            .await
            .unwrap();
        run(&runner, &main, &["commit", "-am", "later main-local work"]).await;
        fs::write(main.join("tracked.txt"), "newer main stash\n")
            .await
            .unwrap();
        run(&runner, &main, &["stash"]).await;
        run(&runner, &main, &["switch", "main"]).await;
        assert_eq!(
            service
                .removal_hazards(&target, false, &cancellation)
                .await
                .unwrap(),
            Vec::<String>::new()
        );

        // Dropped from the main clone, the copies are the only ones left.
        run(&runner, &main, &["branch", "-D", "shared"]).await;
        run(&runner, &main, &["stash", "clear"]).await;
        let hazards = service
            .removal_hazards(&target, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(
            hazards,
            [
                format!(
                    "1 unpushed commit on branch shared ({})",
                    &rev(&runner, &path, "shared").await[..10]
                ),
                format!(
                    "1 stash (latest {})",
                    &rev(&runner, &path, "refs/stash").await[..10]
                ),
            ]
        );
        assert!(matches!(
            service
                .remove(&target, RemoveOptions::default(), &cancellation)
                .await,
            Err(LifecycleError::Refused(_))
        ));
        assert!(path.exists());
    }

    #[tokio::test]
    async fn clone_removal_refuses_when_other_branches_cannot_be_read() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let cancellation = CancellationToken::new();
        let target = retired_clone_fixture(&runner, &main, &root, "unreadable").await;
        let path = PathBuf::from(&target.path);
        fs::write(
            path.join(".git/refs/heads/broken"),
            "1111111111111111111111111111111111111111\n",
        )
        .await
        .unwrap();
        let result = service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await;
        assert!(
            matches!(result, Err(LifecycleError::Refused(ref message))
                if message.contains(UNVERIFIED_CLONE_REFS_HAZARD)),
            "{result:?}"
        );
        assert!(path.exists());
    }

    /// A branch a linked worktree was switched to survives its removal in
    /// the main clone, but nothing would show its commits again: they hold
    /// the worktree until they are pushed or the branch is gone. A branch
    /// the worktree was never on is no concern of its.
    #[tokio::test]
    async fn linked_worktree_removal_holds_for_unpushed_branches_it_was_on() {
        let (_scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-11-linked",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let path = PathBuf::from(&created.target.path);
        commit_on_side_branch(
            &runner,
            &path,
            "elsewhere",
            "kept by the main clone\n",
            "michael/ENG-11-linked",
        )
        .await;
        run(&runner, &main, &["branch", "never-here", "elsewhere"]).await;
        let tip = rev(&runner, &main, "elsewhere").await;
        let refused = service
            .remove(&created.target, RemoveOptions::default(), &cancellation)
            .await;
        assert!(
            matches!(&refused, Err(LifecycleError::Refused(message))
                if message.contains("1 unpushed commit on branch elsewhere")
                    && !message.contains("never-here")),
            "{refused:?}"
        );
        assert!(path.exists());
        run(&runner, &main, &["branch", "-D", "elsewhere"]).await;
        service
            .remove(&created.target, RemoveOptions::default(), &cancellation)
            .await
            .unwrap();
        assert!(!path.exists());
        assert_eq!(rev(&runner, &main, "never-here").await, tip);
    }

    /// Another branch the worktree was on, pushed to origin: an open pull
    /// request on it, or no recent answer either way, keeps the worktree.
    #[tokio::test]
    async fn removal_holds_while_another_branch_of_the_worktree_may_have_an_open_pr() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let remote = scratch.path().join("origin.git");
        run(
            &runner,
            scratch.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        )
        .await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let target = linked(&service, "michael/ENG-13-stop").await;
        let path = PathBuf::from(&target.path);
        run(
            &runner,
            &path,
            &["push", "-q", "origin", "michael/ENG-13-stop"],
        )
        .await;
        commit_on_side_branch(
            &runner,
            &path,
            "michael/ENG-13-retire",
            "the follow-up\n",
            "michael/ENG-13-stop",
        )
        .await;
        run(
            &runner,
            &path,
            &["push", "-q", "origin", "michael/ENG-13-retire"],
        )
        .await;
        let state = service
            .read_slug_state("ENG-13-stop", &cancellation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state["branch"], "michael/ENG-13-stop");
        let hazards = || async {
            service
                .removal_hazards(&target, false, &cancellation)
                .await
                .unwrap()
        };
        let answer = |state: wt_core::OtherPrState, number: Option<u64>, age_ms: i64| {
            let other = wt_core::OtherBranch {
                branch: "michael/ENG-13-retire".into(),
                number,
                state,
                draft: true,
                checked_at_ms: Some(now_ms() - age_ms),
            };
            let location = service.config.state.clone();
            let mut store = Store::open(location.path, location.identity).unwrap();
            store
                .record_other_branches("ENG-13-stop", None, &[other])
                .unwrap();
        };

        // Nothing has asked GitHub yet: unknown is not safety.
        assert_eq!(
            hazards().await,
            [wt_core::unknown_pr_hazard("michael/ENG-13-retire")]
        );
        // "No open pull request" is an answer only while it is recent.
        answer(
            wt_core::OtherPrState::Closed,
            Some(77),
            wt_core::PR_VERDICT_FRESH_MS + 5 * 60 * 1000,
        );
        assert_eq!(
            hazards().await,
            [wt_core::unknown_pr_hazard("michael/ENG-13-retire")]
        );
        answer(wt_core::OtherPrState::Open, Some(77), 0);
        let open = hazards().await;
        assert_eq!(
            open,
            [
                "holds open PR #77 on michael/ENG-13-retire: give it its own worktree with wt new michael/ENG-13-retire"
            ]
        );
        let refused = service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await;
        assert!(
            matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("holds open PR #77")),
            "{refused:?}"
        );
        // Checked out here, the branch cannot move until the worktree lets go.
        run(&runner, &path, &["switch", "-q", "michael/ENG-13-retire"]).await;
        assert!(
            hazards().await[0].contains("run git switch michael/ENG-13-stop here, then"),
            "{:?}",
            hazards().await
        );
        run(&runner, &path, &["switch", "-q", "michael/ENG-13-stop"]).await;
        // An older observation never replaces the newer answer.
        answer(wt_core::OtherPrState::None, None, 60 * 1000);
        assert_eq!(hazards().await, open);

        // A branch deleted here has nothing for wt new to adopt.
        run(
            &runner,
            &path,
            &["branch", "-q", "-D", "michael/ENG-13-retire"],
        )
        .await;
        run(
            &runner,
            &path,
            &["push", "-q", "origin", "--delete", "michael/ENG-13-retire"],
        )
        .await;
        assert_eq!(
            hazards().await,
            [
                "holds open PR #77 on michael/ENG-13-retire, a branch that is gone here: merge or close the PR, or retry once GitHub answers"
            ]
        );
        answer(wt_core::OtherPrState::Closed, Some(77), 0);
        assert!(hazards().await.is_empty());
        answer(wt_core::OtherPrState::Merged, Some(77), 0);
        service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await
            .unwrap();
        assert!(!path.exists());
    }

    /// The reflog names commits and tags as it names branches, and a branch
    /// can be named like either. Only an existing ref tells them apart.
    #[tokio::test]
    async fn a_reflog_name_is_a_branch_only_while_a_ref_has_it() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let remote = scratch.path().join("origin.git");
        run(
            &runner,
            scratch.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        )
        .await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        let target = linked(&service, "michael/ENG-14-names").await;
        let path = PathBuf::from(&target.path);
        run(
            &runner,
            &path,
            &["push", "-q", "origin", "michael/ENG-14-names"],
        )
        .await;
        let head = rev(&runner, &path, "HEAD").await;
        run(&runner, &path, &["tag", "v9.9.9"]).await;
        for detached in ["v9.9.9", head.as_str()] {
            run(&runner, &path, &["checkout", "-q", detached]).await;
            run(&runner, &path, &["switch", "-q", "michael/ENG-14-names"]).await;
        }
        let hazards = || async {
            service
                .removal_hazards(&target, false, &cancellation)
                .await
                .unwrap()
        };
        assert!(hazards().await.is_empty(), "{:?}", hazards().await);

        for branch in ["deadbeef", "release@2"] {
            run(&runner, &path, &["switch", "-q", "-c", branch]).await;
            run(&runner, &path, &["push", "-q", "origin", branch]).await;
            run(&runner, &path, &["switch", "-q", "michael/ENG-14-names"]).await;
        }
        assert_eq!(
            hazards().await,
            [
                wt_core::unknown_pr_hazard("deadbeef"),
                wt_core::unknown_pr_hazard("release@2")
            ]
        );
    }

    #[tokio::test]
    async fn real_rift_create_and_remove_use_isolated_registry() {
        let binary = Path::new("/opt/homebrew/bin/rift");
        if !binary.is_file() {
            eprintln!("skipping real Rift integration: /opt/homebrew/bin/rift is unavailable");
            return;
        }
        use std::os::unix::fs::PermissionsExt;

        let (scratch, mut service, runner, main, root) = setup().await;
        let home = scratch.path().join("isolated rift home");
        let data = home.join("xdg-data");
        let config = home.join("xdg-config");
        fs::create_dir_all(&data).await.unwrap();
        fs::create_dir_all(&config).await.unwrap();
        let wrapper = scratch.path().join("rift-isolated");
        let script = format!(
            "#!/bin/sh\nexport HOME='{}'\nexport XDG_DATA_HOME='{}'\nexport XDG_CONFIG_HOME='{}'\nexec '{}' \"$@\"\n",
            home.display(),
            data.display(),
            config.display(),
            binary.display()
        );
        fs::write(&wrapper, script).await.unwrap();
        let mut permissions = fs::metadata(&wrapper).await.unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&wrapper, permissions).await.unwrap();
        service.config.backend = BackendKind::Rift;
        service.config.rift_binary = wrapper.into_os_string();

        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/ENG-88-rift-integration",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert!(Path::new(&created.target.path).join(".rift").is_file());
        assert!(
            Path::new(&created.target.path)
                .join("tracked.txt")
                .is_file()
        );
        let copied_ref = run(
            &runner,
            Path::new(&created.target.path),
            &["rev-parse", "refs/heads/main"],
        )
        .await;
        assert!(
            !copied_ref.is_empty(),
            "Rift clone should retain main-clone refs"
        );
        assert!(root.join("ENG-88-rift-integration").is_dir());
        let rows = service.repository.inventory(&cancellation).await.unwrap();
        assert!(
            rows.iter()
                .any(|row| row.target.slug() == "ENG-88-rift-integration")
        );

        service
            .remove(
                &created.target,
                RemoveOptions {
                    force: false,
                    delete_branch: true,
                    landed: false,
                    removed_snapshot: None,
                    require_idle_agents: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert!(!Path::new(&created.target.path).exists());
        assert!(!root.join("ENG-88-rift-integration").exists());

        let stale_slug = "ENG-89-stale";
        let mut stale_create = CommandSpec::new(service.config.rift_binary.clone());
        stale_create.args = ["create", "--name", stale_slug, "--into"]
            .into_iter()
            .map(OsString::from)
            .chain([
                root.as_os_str().to_os_string(),
                OsString::from("--copy-all"),
            ])
            .collect();
        stale_create.cwd = Some(main.clone());
        let stale = runner.run(stale_create, &cancellation).await.unwrap();
        stale.checked("rift create stale fixture").unwrap();
        fs::remove_dir_all(root.join(stale_slug)).await.unwrap();
        let retried = service
            .create(
                "michael/ENG-89-stale",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert!(Path::new(&retried.target.path).join(".rift").is_file());
        service
            .remove(
                &retried.target,
                RemoveOptions {
                    force: false,
                    delete_branch: true,
                    landed: false,
                    removed_snapshot: None,
                    require_idle_agents: false,
                },
                &cancellation,
            )
            .await
            .unwrap();

        let parent = service
            .create(
                "michael/ENG-90-parent",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let parent_path = Path::new(&parent.target.path);
        fs::write(parent_path.join("parent-only.txt"), "stack base\n")
            .await
            .unwrap();
        run(&runner, parent_path, &["add", "parent-only.txt"]).await;
        run(
            &runner,
            parent_path,
            &["commit", "-m", "parent-only commit"],
        )
        .await;
        let parent_head = run(&runner, parent_path, &["rev-parse", "HEAD"]).await;
        let child = service
            .create(
                "michael/ENG-91-child",
                CreateOptions {
                    base: Some("michael/ENG-90-parent".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let child_path = Path::new(&child.target.path);
        assert_eq!(
            run(&runner, child_path, &["rev-parse", "HEAD"]).await,
            parent_head
        );
        assert!(child_path.join("parent-only.txt").is_file());
        service
            .remove(
                &child.target,
                RemoveOptions {
                    force: true,
                    delete_branch: true,
                    landed: false,
                    removed_snapshot: None,
                    require_idle_agents: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        service
            .remove(
                &parent.target,
                RemoveOptions {
                    force: true,
                    delete_branch: true,
                    landed: false,
                    removed_snapshot: None,
                    require_idle_agents: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn removing_an_unmerged_parent_keeps_its_children_stacked_on_it() {
        let (_scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let options = |base: &str| CreateOptions {
            base: Some(base.into()),
            fetch_origin: false,
            run_install: false,
        };
        let remove = |landed| RemoveOptions {
            force: true,
            delete_branch: true,
            landed,
            ..RemoveOptions::default()
        };
        let base_of = |slug: &'static str| {
            let service = service.clone();
            let cancellation = cancellation.clone();
            async move {
                service
                    .read_slug_state(slug, &cancellation)
                    .await
                    .unwrap()
                    .unwrap()["baseBranch"]
                    .clone()
            }
        };
        for (parent, child) in [("michael/pushed", "michael/onpushed")] {
            let parent_target = service
                .create(parent, options("refs/heads/main"), &cancellation)
                .await
                .unwrap();
            service
                .create(
                    child,
                    options(&format!("refs/heads/{parent}")),
                    &cancellation,
                )
                .await
                .unwrap();
            // The parent is pushed and unmerged: origin still carries it.
            run(
                &runner,
                &main,
                &[
                    "update-ref",
                    &format!("refs/remotes/origin/{parent}"),
                    &format!("refs/heads/{parent}"),
                ],
            )
            .await;
            let result = service
                .remove(&parent_target.target, remove(false), &cancellation)
                .await
                .unwrap();
            assert!(result.deleted_branch);
        }
        assert_eq!(base_of("onpushed").await, "michael/pushed");

        // A landed parent, and one gone from origin too, still release their
        // children to the parent's own base.
        let landed = service
            .create("michael/landed", options("refs/heads/main"), &cancellation)
            .await
            .unwrap();
        service
            .create(
                "michael/onlanded",
                options("refs/heads/michael/landed"),
                &cancellation,
            )
            .await
            .unwrap();
        run(
            &runner,
            &main,
            &[
                "update-ref",
                "refs/remotes/origin/michael/landed",
                "refs/heads/michael/landed",
            ],
        )
        .await;
        service
            .remove(&landed.target, remove(true), &cancellation)
            .await
            .unwrap();
        assert_eq!(base_of("onlanded").await, "main");

        let local = service
            .create("michael/local", options("refs/heads/main"), &cancellation)
            .await
            .unwrap();
        service
            .create(
                "michael/onlocal",
                options("refs/heads/michael/local"),
                &cancellation,
            )
            .await
            .unwrap();
        service
            .remove(&local.target, remove(false), &cancellation)
            .await
            .unwrap();
        assert_eq!(base_of("onlocal").await, "main");
    }

    #[tokio::test]
    async fn a_pending_wake_keeps_its_worktree_until_removal_is_forced() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let mut targets = Vec::new();
        for branch in ["michael/later", "michael/lost"] {
            let created = service
                .create(
                    branch,
                    CreateOptions {
                        base: Some("refs/heads/main".into()),
                        fetch_origin: false,
                        run_install: false,
                    },
                    &cancellation,
                )
                .await
                .unwrap();
            targets.push(created.target);
        }
        let watch = |slug: &'static str, then: wt_core::watch::WatchActions| {
            service.mutate_store(&cancellation, move |store| {
                let clock = wt_core::watch::LocalClock {
                    now_ms: 0,
                    utc_offset_minutes: 0,
                };
                let new = wt_store::NewWatch {
                    slug: slug.into(),
                    by: slug.into(),
                    utc_offset_minutes: 0,
                    when: vec![wt_core::watch::parse("production", clock).unwrap()],
                    then,
                    before_release: false,
                };
                store.add_watch(new, now_ms()).map(|added| added.unwrap())
            })
        };
        let wakes = |hazards: &[String]| -> Vec<String> {
            hazards
                .iter()
                .filter(|hazard| hazard.starts_with(wt_core::OWED_HAZARD))
                .cloned()
                .collect()
        };
        let later = &targets[0];
        // Telling the person outlives the worktree, so it holds nothing back.
        watch(
            "later",
            wt_core::watch::WatchActions {
                notify: Some(String::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for landed in [false, true] {
            let hazards = service
                .removal_hazards(later, landed, &cancellation)
                .await
                .unwrap();
            assert_eq!(wakes(&hazards), [] as [String; 0]);
        }
        watch(
            "later",
            wt_core::watch::WatchActions {
                wake: Some("Run the smoke test.\nThen report.".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let hazard = "still owes: Run the smoke test. (when in production)";
        for landed in [false, true] {
            let hazards = service
                .removal_hazards(later, landed, &cancellation)
                .await
                .unwrap();
            assert_eq!(wakes(&hazards), [hazard]);
            let kept = service
                .remove(
                    later,
                    RemoveOptions {
                        landed,
                        ..RemoveOptions::default()
                    },
                    &cancellation,
                )
                .await;
            assert!(
                matches!(&kept, Err(LifecycleError::Refused(message)) if message.contains(hazard)),
                "{kept:?}"
            );
        }
        let forced = RemoveOptions {
            force: true,
            ..RemoveOptions::default()
        };
        let removed = service.remove(later, forced, &cancellation).await.unwrap();
        assert!(removed.removed);

        // A checkout that is already gone still owes its session the wake.
        let lost = &targets[1];
        watch(
            "lost",
            wt_core::watch::WatchActions {
                wake: Some("Report.".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        fs::remove_dir_all(&lost.path).await.unwrap();
        let revision = service
            .removal_revision(lost, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(
            revision.hazards,
            [
                MISSING_CHECKOUT_HAZARD,
                "still owes: Report. (when in production)"
            ]
        );
        let unforced = service
            .remove_with_revision(lost, RemoveOptions::default(), &revision, &cancellation)
            .await;
        assert!(
            matches!(&unforced, Err(LifecycleError::Refused(message)) if message.contains("still owes: Report.")),
            "{unforced:?}"
        );
    }

    #[tokio::test]
    async fn missing_checkout_removal_keeps_owed_verification_as_a_hazard() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/owed",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        service
            .mutate_store(&cancellation, |store| {
                store
                    .set_slug_work_status("owed", Some(&owed_verification()))
                    .map(|_| ())
            })
            .await
            .unwrap();
        fs::remove_dir_all(&created.target.path).await.unwrap();

        let revision = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        const OWED: &str = "still owes: check: verify prod (in staging)";
        assert_eq!(revision.hazards, [MISSING_CHECKOUT_HAZARD, OWED]);
        let unforced = service
            .remove_with_revision(
                &created.target,
                RemoveOptions::default(),
                &revision,
                &cancellation,
            )
            .await;
        assert!(
            matches!(&unforced, Err(LifecycleError::Refused(message)) if message.contains(OWED)),
            "{unforced:?}"
        );

        // A warning made before the obligation existed does not cover it.
        let mut stale = revision.clone();
        stale.hazards = vec![MISSING_CHECKOUT_HAZARD.into()];
        let forced = RemoveOptions {
            force: true,
            ..RemoveOptions::default()
        };
        assert!(matches!(
            service
                .remove_with_revision(&created.target, forced.clone(), &stale, &cancellation)
                .await,
            Err(LifecycleError::Refused(message)) if message.contains("changed")
        ));
        let result = service
            .remove_with_revision(&created.target, forced, &revision, &cancellation)
            .await
            .unwrap();
        assert!(result.removed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unhashable_untracked_content_is_a_confirmed_hazard_not_a_dead_end() {
        let (_scratch, service, runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let created = service
            .create(
                "michael/nested",
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        let path = PathBuf::from(&created.target.path);
        run(&runner, &path, &["init", "-b", "main", "reference"]).await;
        fs::write(path.join("reference/notes.txt"), "kept\n")
            .await
            .unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(path.join("dev.sock")).unwrap();

        let revision = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(
            revision.hazards,
            [UNCOMMITTED_HAZARD, UNHASHED_UNTRACKED_HAZARD]
        );
        assert!(is_lost_work_hazard(UNHASHED_UNTRACKED_HAZARD));
        let force = |force| RemoveOptions {
            force,
            delete_branch: true,
            ..RemoveOptions::default()
        };
        assert!(matches!(
            service
                .remove_with_revision(&created.target, force(false), &revision, &cancellation)
                .await,
            Err(LifecycleError::Refused(message)) if message.contains("explicit force is required")
        ));
        assert!(path.exists());

        // What can be hashed still pins the witness.
        fs::write(path.join("scratch.txt"), "one\n").await.unwrap();
        let with_file = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        assert_ne!(with_file.digest, revision.digest);
        fs::write(path.join("scratch.txt"), "two\n").await.unwrap();
        assert!(matches!(
            service
                .remove_with_revision(&created.target, force(true), &with_file, &cancellation)
                .await,
            Err(LifecycleError::Refused(message)) if message.contains("changed")
        ));
        assert!(path.exists());

        let current = service
            .removal_revision(&created.target, false, &cancellation)
            .await
            .unwrap();
        let result = service
            .remove_with_revision(&created.target, force(true), &current, &cancellation)
            .await
            .unwrap();
        assert!(result.removed);
        assert!(!path.exists());
    }

    #[test]
    fn untracked_snapshot_over_its_limits_pins_names_and_stat_data() {
        let scratch = tempfile::tempdir().unwrap();
        let mut listing = Vec::new();
        for index in 0..=MAX_UNTRACKED_FILES {
            let name = format!("file-{index:05}");
            std::fs::write(scratch.path().join(&name), "x").unwrap();
            listing.extend_from_slice(name.as_bytes());
            listing.push(0);
        }
        let cancellation = CancellationToken::new();
        let snapshot = |listing: &[u8], deadline| {
            untracked_metadata(scratch.path(), listing, deadline, &cancellation).unwrap()
        };
        let hashing = Some(Duration::from_secs(30));
        let first = snapshot(&listing, hashing);
        assert!(first.unhashed);
        assert_eq!(first, snapshot(&listing, hashing));
        std::fs::write(scratch.path().join("file-00007"), "longer").unwrap();
        assert_ne!(first, snapshot(&listing, hashing));

        // Under the count limit a spent time budget degrades the same way,
        // and a witness made that way is rechecked without hashing again.
        let few = b"file-00001\0file-00002\0";
        let hashed = snapshot(few, hashing);
        assert!(!hashed.unhashed);
        let timed_out = snapshot(few, Some(Duration::ZERO));
        assert!(timed_out.unhashed);
        assert_eq!(timed_out, snapshot(few, None));
        assert_ne!(timed_out.metadata, hashed.metadata);
    }

    async fn linked(service: &LifecycleService, branch: &str) -> WorktreeTarget {
        service
            .create(
                branch,
                CreateOptions {
                    base: Some("refs/heads/main".into()),
                    fetch_origin: false,
                    run_install: false,
                },
                &CancellationToken::new(),
            )
            .await
            .unwrap()
            .target
    }

    async fn registered(service: &LifecycleService, slug: &str) -> bool {
        service
            .repository
            .inventory(&CancellationToken::new())
            .await
            .unwrap()
            .iter()
            .any(|row| row.target.slug() == slug)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn witnessed_removal_frees_the_slug_before_its_files_are_deleted() {
        let (_scratch, service, _runner, main, root) = setup().await;
        let cancellation = CancellationToken::new();
        fs::write(main.join(".git/info/exclude"), "node_modules\n")
            .await
            .unwrap();
        let target = linked(&service, "michael/ENG-31-fast").await;
        let path = PathBuf::from(&target.path);
        fs::create_dir_all(path.join("node_modules/pkg"))
            .await
            .unwrap();
        fs::write(path.join("node_modules/pkg/index.js"), "x")
            .await
            .unwrap();
        // Another registration whose checkout is missing is not this
        // removal's to prune.
        let missing = linked(&service, "michael/ENG-32-missing").await;
        std::fs::remove_dir_all(&missing.path).unwrap();
        let revision = service
            .removal_revision(&target, false, &cancellation)
            .await
            .unwrap();
        let (result, quarantined) = service
            .remove_with_revision_deferred(
                &target,
                RemoveOptions::default(),
                &revision,
                &cancellation,
            )
            .await
            .unwrap();
        assert!(result.removed);
        assert_eq!(result.warnings, Vec::<String>::new());
        let quarantined = quarantined.expect("the checkout is moved aside, not deleted yet");
        assert!(!path.exists());
        assert!(
            quarantined
                .path()
                .join("node_modules/pkg/index.js")
                .exists()
        );
        assert!(!registered(&service, target.slug()).await);
        assert!(registered(&service, missing.slug()).await);
        assert!(
            FileLock::try_acquire(&service.config.lock_dir, target.slug(), "probe")
                .await
                .unwrap()
                .is_some()
        );
        let removed = service
            .mutate_store(&cancellation, |store| store.read_removed_worktrees())
            .await
            .unwrap();
        assert!(removed.iter().any(|entry| entry.slug == target.slug()));
        // The slug is usable again while the old files still exist.
        let again = linked(&service, "michael/ENG-31-fast").await;
        assert_eq!(again.path, target.path);
        assert_eq!(
            service.delete_quarantined(quarantined, &cancellation).await,
            None
        );
        assert!(quarantines(&root).is_empty(), "{:?}", quarantines(&root));
        assert!(path.join("tracked.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_checkout_dirtied_after_planning_is_refused_before_it_is_moved_aside() {
        let (_scratch, service, _runner, _main, root) = setup().await;
        let cancellation = CancellationToken::new();
        let target = linked(&service, "michael/ENG-33-dirty-late").await;
        let path = PathBuf::from(&target.path);
        let revision = service
            .removal_revision(&target, false, &cancellation)
            .await
            .unwrap();
        fs::write(path.join("tracked.txt"), "edited after the plan\n")
            .await
            .unwrap();
        let result = service
            .remove_with_revision_deferred(
                &target,
                RemoveOptions::default(),
                &revision,
                &cancellation,
            )
            .await;
        assert!(
            matches!(&result, Err(LifecycleError::Refused(message)) if message.contains("changed")),
            "{result:?}"
        );
        assert_eq!(
            fs::read_to_string(path.join("tracked.txt")).await.unwrap(),
            "edited after the plan\n"
        );
        assert!(quarantines(&root).is_empty());
        assert!(registered(&service, target.slug()).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_git_locked_worktree_is_refused_not_moved_aside() {
        let (_scratch, service, runner, main, root) = setup().await;
        let cancellation = CancellationToken::new();
        let target = linked(&service, "michael/ENG-34-locked").await;
        let revision = service
            .removal_revision(&target, false, &cancellation)
            .await
            .unwrap();
        run(&runner, &main, &["worktree", "lock", &target.path]).await;
        for force in [false, true] {
            let result = service
                .remove_with_revision_deferred(
                    &target,
                    RemoveOptions {
                        force,
                        ..RemoveOptions::default()
                    },
                    &revision,
                    &cancellation,
                )
                .await;
            assert!(
                matches!(&result, Err(LifecycleError::Refused(message)) if message.contains("locked in Git")),
                "{result:?}"
            );
            assert!(Path::new(&target.path).join("tracked.txt").exists());
            assert!(quarantines(&root).is_empty());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_checkout_that_cannot_be_moved_aside_is_removed_in_place_by_git() {
        let (_scratch, service, _runner, _main, root) = setup().await;
        let cancellation = CancellationToken::new();
        let target = linked(&service, "michael/ENG-35-unmovable").await;
        let path = PathBuf::from(&target.path);
        let revision = service
            .removal_revision(&target, false, &cancellation)
            .await
            .unwrap();
        // Quarantine fails at its claim, before anything is renamed.
        let _held = claim_directory(&path).unwrap().unwrap();
        let (result, quarantined) = service
            .remove_with_revision_deferred(
                &target,
                RemoveOptions::default(),
                &revision,
                &cancellation,
            )
            .await
            .unwrap();
        assert!(result.removed);
        assert!(quarantined.is_none());
        assert!(!path.exists());
        assert!(quarantines(&root).is_empty());
        assert!(!registered(&service, target.slug()).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_quarantine_left_by_a_dead_worker_is_swept_and_its_removal_converges() {
        let (_scratch, service, _runner, _main, root) = setup().await;
        let cancellation = CancellationToken::new();
        let dead = linked(&service, "michael/ENG-36-dead").await;
        let live = linked(&service, "michael/ENG-37-live").await;
        let identity = |path: &str| directory_identity(&std::fs::symlink_metadata(path).unwrap());
        // A worker that died right after the rename: nothing owns the
        // directory and Git still registers the checkout.
        drop(
            quarantine_checkout(Path::new(&dead.path), identity(&dead.path), true)
                .await
                .unwrap(),
        );
        let owned = quarantine_checkout(Path::new(&live.path), identity(&live.path), true)
            .await
            .unwrap();
        let stray = root.join(format!(
            "{}not-a-directory",
            GitRepository::REMOVAL_QUARANTINE_PREFIX
        ));
        fs::write(&stray, "").await.unwrap();
        assert_eq!(quarantines(&root).len(), 3);

        assert_eq!(
            service.sweep_abandoned_quarantines(&cancellation).await,
            Vec::<String>::new()
        );
        let names = |paths: Vec<PathBuf>| {
            let mut names = paths
                .iter()
                .map(|path| path.file_name().unwrap().to_owned())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(
            names(quarantines(&root)),
            names(vec![owned.path().to_path_buf(), stray.clone()])
        );
        assert!(owned.path().join("tracked.txt").exists());

        let revision = service
            .removal_revision(&dead, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(revision.digest, MISSING_CHECKOUT_DIGEST);
        let result = service
            .remove_with_revision(&dead, RemoveOptions::default(), &revision, &cancellation)
            .await
            .unwrap();
        assert!(result.removed);
        assert!(!registered(&service, dead.slug()).await);

        drop(owned);
        service.sweep_abandoned_quarantines(&cancellation).await;
        assert_eq!(quarantines(&root), vec![stray]);
    }

    fn finished_phases(log: &Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["fields"]["message"] == "removal phase finished")
            .filter_map(|event| event["fields"]["phase"].as_str().map(str::to_owned))
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_witnessed_removal_moves_the_checkout_aside() {
        let (_scratch, service, _runner, _main, root) = setup().await;
        let cancellation = CancellationToken::new();
        let unwitnessed = linked(&service, "michael/ENG-38-unwitnessed").await;
        let witnessed = linked(&service, "michael/ENG-39-witnessed").await;
        let revision = service
            .removal_revision(&witnessed, false, &cancellation)
            .await
            .unwrap();
        let capture = || {
            let log = tempfile::NamedTempFile::new().unwrap();
            let file = log.reopen().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .json()
                .with_ansi(false)
                .with_writer(move || file.try_clone().unwrap())
                .finish();
            (tracing::subscriber::set_default(subscriber), log)
        };

        let (guard, log) = capture();
        let result = service
            .remove(&unwitnessed, RemoveOptions::default(), &cancellation)
            .await
            .unwrap();
        drop(guard);
        assert!(result.removed);
        let phases = finished_phases(log.path());
        assert!(phases.iter().any(|phase| phase == "git-worktree-remove"));
        assert!(
            !phases.iter().any(|phase| phase.starts_with("quarantine-")),
            "{phases:?}"
        );

        let (guard, log) = capture();
        let result = service
            .remove_with_revision(
                &witnessed,
                RemoveOptions::default(),
                &revision,
                &cancellation,
            )
            .await
            .unwrap();
        drop(guard);
        assert!(result.removed);
        let phases = finished_phases(log.path());
        let position = |name: &str| phases.iter().position(|phase| phase == name);
        assert!(
            position("quarantine-rename") < position("total")
                && position("total") < position("quarantine-delete")
                && position("quarantine-rename").is_some(),
            "{phases:?}"
        );
        assert!(!Path::new(&witnessed.path).exists());
        assert!(quarantines(&root).is_empty());
    }

    #[tokio::test]
    async fn a_moved_or_unreadable_published_base_says_what_happened_and_removes_nothing() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let origin = scratch.path().join("origin.git");
        run(
            &runner,
            scratch.path(),
            &[
                "clone",
                "--bare",
                main.to_str().unwrap(),
                origin.to_str().unwrap(),
            ],
        )
        .await;
        run(
            &runner,
            &main,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        )
        .await;
        let planned_tip = rev(&runner, &main, "refs/heads/main").await;
        let target = linked(&service, "michael/ENG-40-base").await;
        let mut revision = service
            .removal_revision(&target, true, &cancellation)
            .await
            .unwrap();
        let options = || RemoveOptions {
            landed: true,
            ..RemoveOptions::default()
        };
        let refusal = |result: Result<RemoveResult, LifecycleError>| match result {
            Err(LifecycleError::Refused(message)) => message,
            other => panic!("expected a refusal, got {other:?}"),
        };

        fs::write(main.join("tracked.txt"), "trunk moved\n")
            .await
            .unwrap();
        run(&runner, &main, &["commit", "-am", "advance trunk"]).await;
        run(&runner, &main, &["push", "origin", "main"]).await;
        revision.published_base = Some(Box::new(("refs/heads/main".into(), planned_tip.clone())));
        let moved = refusal(
            service
                .remove_with_revision(&target, options(), &revision, &cancellation)
                .await,
        );
        assert!(
            moved.starts_with("published base changed: origin's main moved")
                && moved.contains("nothing was removed")
                && moved.contains("retry"),
            "{moved}"
        );

        revision.published_base = Some(Box::new(("refs/heads/absent".into(), planned_tip.clone())));
        let gone = refusal(
            service
                .remove_with_revision(&target, options(), &revision, &cancellation)
                .await,
        );
        assert!(
            gone.contains("origin no longer has absent") && gone.contains("nothing was removed"),
            "{gone}"
        );

        run(
            &runner,
            &main,
            &[
                "remote",
                "set-url",
                "origin",
                scratch.path().join("unreachable.git").to_str().unwrap(),
            ],
        )
        .await;
        revision.published_base = Some(Box::new(("refs/heads/main".into(), planned_tip)));
        let unavailable = refusal(
            service
                .remove_with_revision(&target, options(), &revision, &cancellation)
                .await,
        );
        assert!(
            unavailable.starts_with("published base is unavailable")
                && unavailable.contains("nothing was removed"),
            "{unavailable}"
        );
        assert!(Path::new(&target.path).join("tracked.txt").exists());
    }
    #[test]
    fn status_stream_yields_the_untracked_names_whatever_the_chunking() {
        // A renamed entry's original path follows it as a bare record; here
        // it is spelled like an untracked one and must not be taken for one.
        let stream: &[u8] = b"1 .M N... 100644 100644 100644 aaaa bbbb tracked.txt\0\
            2 R. N... 100644 100644 100644 aaaa aaaa R100 moved to\0? not untracked\0\
            ? plain\0? dir/with space\0u UU N... 100644 100644 100644 100644 a b c both\0\
            ? ? nested question\0";
        let expected: &[u8] = b"plain\0dir/with space\0? nested question\0";
        let mut whole = StatusUntracked::default();
        whole.feed(stream);
        assert_eq!(whole.paths, expected);
        assert!(!whole.overflowed);
        for split in 0..=stream.len() {
            let mut parts = StatusUntracked::default();
            parts.feed(&stream[..split]);
            parts.feed(&stream[split..]);
            assert_eq!(parts.paths, expected, "split at {split}");
        }
        let mut bytes = StatusUntracked::default();
        for byte in stream {
            bytes.feed(std::slice::from_ref(byte));
        }
        assert_eq!(bytes.paths, expected);
    }

    /// The removal digest as it was computed before the reads ran side by
    /// side: each Git command on its own, with default index locking, and the
    /// untracked list from `git ls-files --others`. A plan made by an older
    /// wt must still verify, so the digest may not move.
    async fn separately_read_digest(
        runner: &ProcessRunner,
        checkout: &Path,
        hash_untracked: bool,
    ) -> String {
        let read = |base: &[&str]| {
            let mut spec = CommandSpec::new("git");
            spec.args = base.iter().map(OsString::from).collect();
            spec.args.push(".".into());
            spec.cwd = Some(checkout.to_path_buf());
            spec.output_limit = 64 * 1024 * 1024;
            async move {
                runner
                    .run(spec, &CancellationToken::new())
                    .await
                    .unwrap()
                    .checked("git")
                    .unwrap()
                    .stdout
            }
        };
        let status = read(&[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--",
        ])
        .await;
        let worktree_diff =
            read(&["diff", "--binary", "--no-ext-diff", "--no-textconv", "--"]).await;
        let index_diff = read(&[
            "diff",
            "--cached",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--",
        ])
        .await;
        let untracked = read(&["ls-files", "--others", "--exclude-standard", "-z", "--"]).await;
        let untracked = untracked_metadata(
            checkout,
            &untracked,
            hash_untracked.then_some(UNTRACKED_HASH_BUDGET),
            &CancellationToken::new(),
        )
        .unwrap();
        let mut digest = Sha256::new();
        for bytes in [
            Sha256::digest(&status).as_slice(),
            Sha256::digest(&worktree_diff).as_slice(),
            Sha256::digest(&index_diff).as_slice(),
            &untracked.metadata,
        ] {
            digest.update((bytes.len() as u64).to_be_bytes());
            digest.update(bytes);
        }
        let digest = digest.finalize();
        if untracked.stat_only {
            format!("{STAT_ONLY_DIGEST_PREFIX}{digest:x}")
        } else {
            format!("{digest:x}")
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_removal_digest_is_unchanged_by_reading_the_checkout_in_one_pass() {
        let (_scratch, service, runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let target = linked(&service, "michael/ENG-61-digest").await;
        let row = service
            .find_live_target(&target, &cancellation)
            .await
            .unwrap();
        let path = PathBuf::from(&target.path);
        let mut seen = BTreeSet::new();
        let mut check = async |state: &str| {
            for hash in [true, false] {
                let expected = separately_read_digest(&runner, &path, hash).await;
                let captured = service
                    .capture_revision_hashing(&row, hash, &cancellation)
                    .await
                    .unwrap();
                assert_eq!(captured.digest, expected, "{state}, hashing {hash}");
            }
            let digest = separately_read_digest(&runner, &path, true).await;
            assert!(seen.insert(digest), "{state} left the digest as it was");
        };

        check("clean").await;

        fs::write(path.join("tracked.txt"), "edited\n")
            .await
            .unwrap();
        check("a tracked file edited").await;

        fs::write(path.join("staged.txt"), "staged\n")
            .await
            .unwrap();
        run(&runner, &path, &["add", "staged.txt"]).await;
        fs::write(path.join("staged.txt"), "staged, then edited\n")
            .await
            .unwrap();
        check("a file staged and edited again").await;

        fs::create_dir_all(path.join("dir/deep")).await.unwrap();
        fs::create_dir_all(path.join("generated")).await.unwrap();
        fs::create_dir_all(path.join("empty")).await.unwrap();
        for name in [
            "notes.txt",
            "dir/deep/file",
            "name with space",
            "? spelled like a record",
            "2 R. also spelled like one",
            "\u{fc}n\u{ef}c\u{f8}de.txt",
            "generated/output.json",
        ] {
            fs::write(path.join(name), format!("{name}\n"))
                .await
                .unwrap();
        }
        std::os::unix::fs::symlink("notes.txt", path.join("link")).unwrap();
        check("untracked files, a symlink and an empty directory").await;

        fs::write(path.join(".gitignore"), "*.log\nignored/\n")
            .await
            .unwrap();
        fs::create_dir_all(path.join("ignored")).await.unwrap();
        fs::write(path.join("ignored/secret"), "ignored\n")
            .await
            .unwrap();
        fs::write(path.join("build.log"), "ignored\n")
            .await
            .unwrap();
        check("ignored files beside an untracked ignore file").await;

        run(&runner, &path, &["add", ".gitignore", "notes.txt"]).await;
        run(&runner, &path, &["commit", "-m", "notes"]).await;
        let row = service
            .find_live_target(&target, &cancellation)
            .await
            .unwrap();
        let check = async |state: &str| {
            for hash in [true, false] {
                let expected = separately_read_digest(&runner, &path, hash).await;
                let captured = service
                    .capture_revision_hashing(&row, hash, &cancellation)
                    .await
                    .unwrap();
                assert_eq!(captured.digest, expected, "{state}, hashing {hash}");
            }
        };
        // The original path of a rename is a bare record in the status
        // stream; this one is spelled like an untracked entry.
        run(&runner, &path, &["mv", "notes.txt", "? renamed notes"]).await;
        check("a staged rename").await;

        fs::remove_file(path.join("tracked.txt")).await.unwrap();
        check("a tracked file deleted").await;

        fs::create_dir_all(path.join("nested")).await.unwrap();
        run(&runner, &path.join("nested"), &["init", "-b", "main"]).await;
        fs::write(path.join("nested/inner.txt"), "inner\n")
            .await
            .unwrap();
        check("a nested repository").await;
    }

    async fn with_origin(runner: &ProcessRunner, scratch: &Path, main: &Path) -> PathBuf {
        let origin = scratch.join("origin.git");
        run(
            runner,
            scratch,
            &["init", "--bare", "-b", "main", origin.to_str().unwrap()],
        )
        .await;
        run(
            runner,
            main,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        )
        .await;
        run(runner, main, &["push", "-u", "origin", "main"]).await;
        let seed = scratch.join("seed");
        run(
            runner,
            scratch,
            &["clone", origin.to_str().unwrap(), seed.to_str().unwrap()],
        )
        .await;
        seed
    }

    async fn push_commit(runner: &ProcessRunner, seed: &Path, branch: &str, file: &str) -> String {
        run(runner, seed, &["checkout", "-B", branch]).await;
        fs::write(seed.join(file), format!("{file}\n"))
            .await
            .unwrap();
        run(runner, seed, &["add", file]).await;
        run(runner, seed, &["commit", "-m", file]).await;
        run(runner, seed, &["push", "origin", branch]).await;
        let head = rev(runner, seed, "HEAD").await;
        run(runner, seed, &["checkout", "main"]).await;
        head
    }

    fn finished_creation_phases(log: &Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["fields"]["message"] == "creation phase finished")
            .filter_map(|event| event["fields"]["phase"].as_str().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn a_creation_fetches_before_its_checkout_and_maintains_the_main_clone_after_it() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let seed = with_origin(&runner, scratch.path(), &main).await;
        let pushed = push_commit(&runner, &seed, "main", "second.txt").await;
        let behind = rev(&runner, &main, "HEAD").await;
        assert_ne!(behind, pushed);

        let log = tempfile::NamedTempFile::new().unwrap();
        let file = log.reopen().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_ansi(false)
            .with_writer(move || file.try_clone().unwrap())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let created = service
            .create(
                "michael/ENG-70-fetched",
                CreateOptions {
                    base: None,
                    fetch_origin: true,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        drop(guard);

        // Forked from the base as origin had it when the creation asked.
        assert_eq!(
            rev(&runner, Path::new(&created.target.path), "HEAD").await,
            pushed
        );
        // The main clone's own branch was brought up to date as well, only
        // not while the checkout waited on it.
        assert_eq!(rev(&runner, &main, "HEAD").await, pushed);
        let phases = finished_creation_phases(log.path());
        let position = |name: &str| phases.iter().position(|phase| phase == name);
        assert!(
            position("fetch-origin").is_some()
                && position("fetch-origin") < position("git-worktree-checkout")
                && position("git-worktree-checkout") < position("origin-maintenance"),
            "{phases:?}"
        );
        assert_eq!(position("fetch-origin-including-maintenance"), None);
    }

    #[tokio::test]
    async fn a_creation_reuses_a_recent_fetch_but_fetches_for_a_base_it_lacks() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let seed = with_origin(&runner, scratch.path(), &main).await;
        let fetched = rev(&runner, &main, "origin/main").await;
        let published = "michael/ENG-75-published";
        push_commit(&runner, &seed, published, "published.txt").await;
        assert_eq!(
            service
                .repository
                .fetch_origin_refs(Duration::ZERO, &cancellation)
                .await
                .unwrap(),
            wt_vcs::FetchedRefs::Fetched
        );
        let pushed = push_commit(&runner, &seed, "main", "second.txt").await;
        let topic = push_commit(&runner, &seed, "topic", "topic.txt").await;
        let options = |base: Option<&str>| CreateOptions {
            base: base.map(str::to_owned),
            fetch_origin: true,
            run_install: false,
        };

        let reused = service
            .create("michael/ENG-71-reused", options(None), &cancellation)
            .await
            .unwrap();
        assert_eq!(
            rev(&runner, Path::new(&reused.target.path), "HEAD").await,
            fetched,
            "the fetch made a moment ago stands in for another"
        );
        assert_eq!(rev(&runner, &main, "origin/main").await, fetched);

        // The reused fetch predates this base, so origin is asked after all.
        let stacked = service
            .create(
                "michael/ENG-72-stacked",
                options(Some("origin/topic")),
                &cancellation,
            )
            .await
            .unwrap();
        assert_eq!(
            rev(&runner, Path::new(&stacked.target.path), "HEAD").await,
            topic
        );
        assert_eq!(rev(&runner, &main, "origin/main").await, pushed);

        let refused = service
            .create(
                "michael/ENG-73-missing",
                options(Some("origin/never-pushed")),
                &cancellation,
            )
            .await;
        assert!(
            matches!(refused, Err(LifecycleError::Refused(message)) if message.contains("does not resolve"))
        );

        // A branch origin already has is checked out at the tip it has now,
        // not the one the reused fetch saw.
        run(&runner, &seed, &["checkout", published]).await;
        fs::write(seed.join("published.txt"), "pushed again\n")
            .await
            .unwrap();
        run(&runner, &seed, &["commit", "-am", "pushed again"]).await;
        run(&runner, &seed, &["push", "origin", published]).await;
        let newest = rev(&runner, &seed, "HEAD").await;
        let attached = service
            .create(published, options(None), &cancellation)
            .await
            .unwrap();
        assert_eq!(
            rev(&runner, Path::new(&attached.target.path), "HEAD").await,
            newest
        );
    }

    #[tokio::test]
    async fn a_creation_from_the_local_trunk_still_maintains_it_first() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let seed = with_origin(&runner, scratch.path(), &main).await;
        let pushed = push_commit(&runner, &seed, "main", "second.txt").await;
        let created = service
            .create(
                "michael/ENG-74-local-trunk",
                CreateOptions {
                    base: Some("main".into()),
                    fetch_origin: true,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert_eq!(
            rev(&runner, Path::new(&created.target.path), "HEAD").await,
            pushed,
            "the local branch it forks from was advanced before the checkout"
        );
    }

    #[tokio::test]
    async fn an_install_queues_for_a_slot_and_says_it_is_waiting() {
        let (scratch, mut service, _runner, _main, _root) = setup().await;
        service.config.install_command = Some("touch installed".into());
        let checkout = scratch.path().join("queued");
        fs::create_dir_all(&checkout).await.unwrap();
        let pool = crate::slots::DEPENDENCY_INSTALLS;
        let lock_dir = service.config.lock_dir.clone();
        let mut held = Vec::new();
        for _ in 0..pool.slots() {
            held.push(pool.try_acquire(&lock_dir).await.unwrap().unwrap());
        }
        let (waited, told) = tokio::sync::oneshot::channel();
        let install = tokio::spawn({
            let (service, checkout) = (service.clone(), checkout.clone());
            async move {
                service
                    .prepare_install(&checkout, &CancellationToken::new(), || {
                        let _ = waited.send(());
                    })
                    .await
                    .map(|install| install.is_some())
            }
        });
        tokio::time::timeout(Duration::from_secs(10), told)
            .await
            .expect("the install reports that it queued")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !pool.is_waiting(&lock_dir, "queued").await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the queued install is visible by its slug");
        assert!(!checkout.join("installed").exists());
        assert!(!install.is_finished());

        held.pop();
        assert!(
            tokio::time::timeout(Duration::from_secs(20), install)
                .await
                .expect("a freed slot goes to the queued install")
                .unwrap()
                .unwrap()
        );
        service
            .install(&checkout, &CancellationToken::new())
            .await
            .unwrap();
        assert!(checkout.join("installed").exists());
        assert!(!pool.is_waiting(&lock_dir, "queued").await);
    }

    #[tokio::test]
    async fn removed_checkouts_are_deleted_a_bounded_number_at_a_time() {
        let (_scratch, service, _runner, _main, root) = setup().await;
        let quarantine = root.join(".wt-removing-fixture");
        fs::create_dir_all(quarantine.join("nested")).await.unwrap();
        fs::write(quarantine.join("nested/file"), "data")
            .await
            .unwrap();
        let pool = crate::slots::QUARANTINE_DELETES;
        let mut held = Vec::new();
        for _ in 0..pool.slots() {
            held.push(
                pool.try_acquire(&service.config.lock_dir)
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        let delete = tokio::spawn({
            let (service, quarantine) = (service.clone(), quarantine.clone());
            async move {
                service
                    .delete_quarantined(
                        QuarantinedCheckout {
                            original: quarantine.with_file_name("fixture"),
                            quarantine,
                            _owner: None,
                        },
                        &CancellationToken::new(),
                    )
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            quarantine.join("nested/file").exists() && !delete.is_finished(),
            "the deletion started while every slot was taken"
        );
        held.pop();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(20), delete)
                .await
                .expect("a freed slot starts the deletion")
                .unwrap(),
            None
        );
        assert!(!quarantine.exists());
    }

    /// The reused fetch skipped origin, so a branch pushed there a moment
    /// ago is unknown locally. Recreated from the base it would diverge from
    /// origin's branch of the same name.
    #[tokio::test]
    async fn a_creation_over_a_reused_fetch_still_finds_a_branch_just_pushed_to_origin() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let seed = with_origin(&runner, scratch.path(), &main).await;
        assert_eq!(
            service
                .repository
                .fetch_origin_refs(Duration::ZERO, &cancellation)
                .await
                .unwrap(),
            wt_vcs::FetchedRefs::Fetched
        );
        let branch = "michael/ENG-76-pushed-elsewhere";
        let pushed = push_commit(&runner, &seed, branch, "elsewhere.txt").await;
        let options = || CreateOptions {
            base: None,
            fetch_origin: true,
            run_install: false,
        };
        let created = service
            .create(branch, options(), &cancellation)
            .await
            .unwrap();
        assert_eq!(
            rev(&runner, Path::new(&created.target.path), "HEAD").await,
            pushed,
            "the worktree is on origin's branch, not a new one of its name"
        );

        // A name origin does not have is still created from the base, and
        // an origin that cannot be asked is not taken for "no such branch".
        let fresh = service
            .create("michael/ENG-77-new", options(), &cancellation)
            .await
            .unwrap();
        assert_eq!(
            rev(&runner, Path::new(&fresh.target.path), "HEAD").await,
            rev(&runner, &main, "origin/main").await
        );
        run(
            &runner,
            &main,
            &[
                "remote",
                "set-url",
                "origin",
                scratch.path().join("gone.git").to_str().unwrap(),
            ],
        )
        .await;
        let unreachable = service
            .create("michael/ENG-78-unreachable", options(), &cancellation)
            .await;
        assert!(unreachable.is_err());
        assert!(
            !scratch
                .path()
                .join("worktree root/ENG-78-unreachable")
                .exists()
        );
    }

    #[tokio::test]
    async fn a_creation_hands_its_maintenance_to_deferred_work_instead_of_waiting_on_it() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let seed = with_origin(&runner, scratch.path(), &main).await;
        let pushed = push_commit(&runner, &seed, "main", "second.txt").await;
        let behind = rev(&runner, &main, "HEAD").await;
        let handed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let deferring = service.clone().with_deferred_maintenance({
            let handed = handed.clone();
            move || {
                handed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let created = deferring
            .create(
                "michael/ENG-79-deferred",
                CreateOptions {
                    base: None,
                    fetch_origin: true,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert_eq!(
            rev(&runner, Path::new(&created.target.path), "HEAD").await,
            pushed
        );
        assert_eq!(handed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            rev(&runner, &main, "HEAD").await,
            behind,
            "the creation returned without touching the main clone"
        );
        // What the deferred work then runs.
        service.maintain_origin(&cancellation).await.unwrap();
        assert_eq!(rev(&runner, &main, "HEAD").await, pushed);

        // A creation that reused a fetch owes nothing and hands off nothing.
        deferring
            .create(
                "michael/ENG-80-reused",
                CreateOptions {
                    base: None,
                    fetch_origin: true,
                    run_install: false,
                },
                &cancellation,
            )
            .await
            .unwrap();
        assert_eq!(handed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The starter of a durable removal is told the worktree is locked only
    /// once it is, and a worktree another operation holds is refused whole.
    #[tokio::test]
    async fn a_removal_reports_its_lock_before_it_checks_or_removes_anything() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let target = linked(&service, "michael/ENG-81-handover").await;
        let revision = service
            .removal_revision(&target, false, &cancellation)
            .await
            .unwrap();
        let handover = |wait: Duration, locked: &Arc<std::sync::atomic::AtomicBool>| {
            let locked = locked.clone();
            let (lock_dir, slug) = (service.config.lock_dir.clone(), target.slug().to_owned());
            RemovalHandover {
                lock_wait: wait,
                locked: Box::new(move || {
                    Box::pin(async move {
                        // The removal itself holds the worktree's lock here.
                        assert!(
                            FileLock::try_acquire(&lock_dir, &slug, "probe")
                                .await
                                .unwrap()
                                .is_none()
                        );
                        locked.store(true, std::sync::atomic::Ordering::SeqCst);
                    })
                }),
            }
        };

        let busy = FileLock::try_acquire(&service.config.lock_dir, target.slug(), "restack")
            .await
            .unwrap()
            .unwrap();
        let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let refused = service
            .remove_with_revision_handover(
                &target,
                RemoveOptions::default(),
                &revision,
                handover(Duration::from_millis(300), &locked),
                &cancellation,
            )
            .await;
        assert!(
            matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("another operation")),
            "{refused:?}"
        );
        assert!(!locked.load(std::sync::atomic::Ordering::SeqCst));
        assert!(Path::new(&target.path).exists());

        drop(busy);
        let (removed, quarantined) = service
            .remove_with_revision_handover(
                &target,
                RemoveOptions::default(),
                &revision,
                handover(Duration::from_secs(30), &locked),
                &cancellation,
            )
            .await
            .unwrap();
        assert!(removed.removed && locked.load(std::sync::atomic::Ordering::SeqCst));
        drop(quarantined);
    }

    /// `--force` gets past the project's stop hook and nothing else: any
    /// other failure to stop the server leaves it possibly running in the
    /// checkout that would be deleted under it.
    #[test]
    fn only_the_stop_hooks_own_failure_is_forced_past() {
        let dev = LifecycleError::Dev;
        assert!(dev_stop_hook_failed(&dev(
            wt_dev::DevServerError::StopCommandFailed {
                slug: "one".into(),
                output: "volume is gone".into(),
            }
        )));
        assert!(dev_stop_hook_failed(&dev(wt_dev::DevServerError::Process(
            ProcessError::Timeout {
                program: "sh".into(),
                timeout: Duration::from_secs(300),
            }
        ))));
        for other in [
            dev(wt_dev::DevServerError::Io {
                path: "/dev-dir/one.port".into(),
                source: io::Error::other("unreadable"),
            }),
            dev(wt_dev::DevServerError::Process(ProcessError::Io {
                program: "sh".into(),
                operation: "spawn",
                source: io::Error::other("no shell"),
            })),
            dev(wt_dev::DevServerError::Cancelled),
            LifecycleError::Refused("something else".into()),
        ] {
            assert!(!dev_stop_hook_failed(&other), "{other}");
        }
    }

    /// A Rift clone takes the main clone's `node_modules` as it finds them,
    /// so the main clone's dependency install must not be running then.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_rift_clone_is_copied_with_the_main_clones_install_held_off() {
        let (scratch, mut service, _runner, main, root) = setup().await;
        let rift = scratch.path().join("fake-rift");
        let (copying, finish) = (
            scratch.path().join("copying"),
            scratch.path().join("finish"),
        );
        // Stands in for the copy: says it began, then waits to be let go.
        write_executable(
            &rift,
            &format!(
                "#!/bin/sh\n[ \"$1\" = create ] || exit 0\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\necho 'fixture copy refused' >&2\nexit 1\n",
                copying.display(),
                finish.display()
            ),
        )
        .await;
        fs::create_dir_all(main.join(".rift")).await.unwrap();
        service.config.backend = BackendKind::Rift;
        service.config.rift_binary = rift.into_os_string();
        let cancellation = CancellationToken::new();
        let creating = tokio::spawn({
            let (service, cancellation) = (service.clone(), cancellation.clone());
            async move {
                service
                    .create(
                        "michael/ENG-90-rift",
                        CreateOptions {
                            base: Some("refs/heads/main".into()),
                            fetch_origin: false,
                            run_install: false,
                        },
                        &cancellation,
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(20), async {
            while !copying.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the clone began copying");
        // What the main clone's install would wait on.
        assert!(
            tokio::time::timeout(
                Duration::from_millis(500),
                service.repository.lock_main_dependency_sync(&cancellation),
            )
            .await
            .is_err(),
            "the main clone's install could start while the clone copies its packages"
        );
        fs::write(&finish, "").await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(20), creating)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        // Released with the copy, whatever became of the creation.
        tokio::time::timeout(
            Duration::from_secs(5),
            service.repository.lock_main_dependency_sync(&cancellation),
        )
        .await
        .expect("the install lock is free once the copy has ended")
        .unwrap();
        assert!(!root.join("ENG-90-rift").exists());
    }

    async fn live_row(service: &LifecycleService, target: &WorktreeTarget) -> WorktreeRecord {
        service
            .find_live_target(target, &CancellationToken::new())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn only_a_path_strictly_inside_the_worktree_root_is_managed() {
        let (scratch, service, _runner, main, root) = setup().await;
        let root = fs::canonicalize(&root).await.unwrap();
        assert!(
            service
                .ensure_managed_path(&root.join("ENG-1-a"), &root)
                .is_ok()
        );
        for outside in [
            root.clone(),
            fs::canonicalize(&main).await.unwrap(),
            scratch.path().join("elsewhere"),
        ] {
            assert!(
                matches!(
                    service.ensure_managed_path(&outside, &root),
                    Err(LifecycleError::Refused(_))
                ),
                "{}",
                outside.display()
            );
        }
    }

    /// Moving a checkout aside bypasses Git's own refusals, so a worktree
    /// Git would refuse (locked, or unforced with submodules) is left to Git.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_worktree_git_would_remove_is_moved_aside() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let target = linked(&service, "michael/ENG-35-movable").await;
        let row = live_row(&service, &target).await;
        let path = fs::canonicalize(&target.path).await.unwrap();
        let identity = directory_identity(&std::fs::symlink_metadata(&path).unwrap());
        for force in [false, true] {
            assert_eq!(
                service
                    .movable_linked_worktree(&row, &path, Some(identity), force)
                    .await
                    .unwrap(),
                Some(identity)
            );
        }

        // Git reports the worktree locked although its lock file is gone.
        let locked = WorktreeRecord {
            locked: true,
            ..row.clone()
        };
        let refused = service
            .movable_linked_worktree(&locked, &path, Some(identity), true)
            .await;
        assert!(
            matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("locked in Git")),
            "{refused:?}"
        );

        fs::write(path.join(".gitmodules"), "").await.unwrap();
        assert_eq!(
            service
                .movable_linked_worktree(&row, &path, Some(identity), false)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            service
                .movable_linked_worktree(&row, &path, Some(identity), true)
                .await
                .unwrap(),
            Some(identity)
        );
    }

    /// The branch's own checkout is not another worktree holding it.
    #[tokio::test]
    async fn a_branch_is_kept_only_for_another_worktree_on_it_not_its_own() {
        let (_scratch, service, runner, main, root) = setup().await;
        let cancellation = CancellationToken::new();
        let target = linked(&service, "michael/ENG-36-shared").await;
        let row = live_row(&service, &target).await;
        assert_eq!(
            service
                .kept_branch(&row, false, &cancellation)
                .await
                .unwrap(),
            None
        );
        let second = root.join("second");
        run(
            &runner,
            &main,
            &[
                "worktree",
                "add",
                "-f",
                second.to_str().unwrap(),
                "michael/ENG-36-shared",
            ],
        )
        .await;
        let kept = service
            .kept_branch(&row, false, &cancellation)
            .await
            .unwrap();
        assert!(
            kept.as_deref()
                .is_some_and(|why| why.contains("has it checked out")),
            "{kept:?}"
        );
    }

    #[tokio::test]
    async fn a_cancelled_idle_agent_check_is_a_cancellation_not_a_busy_agent() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let service = service
            .with_idle_agent_check(|_, _| async { Err("the session did not answer".to_owned()) });
        let target = linked(&service, "michael/ENG-37-idle").await;
        let row = live_row(&service, &target).await;
        let options = RemoveOptions {
            require_idle_agents: true,
            ..RemoveOptions::default()
        };
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            service.hold_idle_agents(&row, &options, &cancelled).await,
            Err(LifecycleError::Cancelled)
        ));
        assert!(matches!(
            service.hold_idle_agents(&row, &options, &CancellationToken::new()).await,
            Err(LifecycleError::AgentNotIdle(why)) if why.contains("the session did not answer")
        ));
    }

    /// History written at removal must describe this worktree: a snapshot
    /// taken of another slug or another branch removes nothing.
    #[tokio::test]
    async fn a_removed_history_snapshot_of_another_slug_or_branch_removes_nothing() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let target = linked(&service, "michael/ENG-38-snapshot").await;
        let snapshot = |slug: &str, branch: &str| RemovedWorktree {
            slug: slug.into(),
            branch: branch.into(),
            removed_at: String::new(),
            work: None,
            automations_paused: None,
            extra: serde_json::Map::new(),
        };
        for stale in [
            snapshot("ENG-38-snapshot", "michael/ENG-38-other"),
            snapshot("ENG-38-other", "michael/ENG-38-snapshot"),
        ] {
            let refused = service
                .remove(
                    &target,
                    RemoveOptions {
                        removed_snapshot: Some(stale),
                        ..RemoveOptions::default()
                    },
                    &cancellation,
                )
                .await;
            assert!(
                matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("snapshot no longer matches")),
                "{refused:?}"
            );
            assert!(Path::new(&target.path).exists());
        }
    }

    async fn with_bare_origin(runner: &ProcessRunner, scratch: &Path, main: &Path) {
        let remote = scratch.join("origin.git");
        run(
            runner,
            scratch,
            &["init", "--bare", remote.to_str().unwrap()],
        )
        .await;
        run(
            runner,
            main,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .await;
        run(runner, main, &["push", "-q", "origin", "main"]).await;
    }

    /// The branch wt made the worktree for keeps it while it holds commits
    /// nothing else has, even with the checkout switched to another branch.
    #[tokio::test]
    async fn removal_holds_for_unpushed_work_on_the_recorded_branch_the_checkout_left() {
        let (_scratch, service, runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let own = "michael/ENG-44-recorded";
        let target = linked(&service, own).await;
        let path = PathBuf::from(&target.path);
        fs::write(path.join("tracked.txt"), "recorded work\n")
            .await
            .unwrap();
        run(&runner, &path, &["commit", "-qam", "recorded work"]).await;
        run(
            &runner,
            &path,
            &["switch", "-q", "-c", "michael/ENG-44-other", "main"],
        )
        .await;
        let mut moved = target.clone();
        moved.branch = "michael/ENG-44-other".into();
        let hazards = service
            .removal_hazards(&moved, false, &cancellation)
            .await
            .unwrap();
        assert!(
            hazards
                .iter()
                .any(|hazard| hazard.starts_with(&format!("1 unpushed commit on branch {own}"))),
            "{hazards:?}"
        );
    }

    /// An open pull request on a branch only this clone has: `wt new` can
    /// still adopt it, so the hazard says how rather than that it is gone.
    #[tokio::test]
    async fn an_open_pr_on_a_branch_only_this_clone_has_can_still_be_adopted() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        with_bare_origin(&runner, scratch.path(), &main).await;
        let own = "michael/ENG-46-adopt";
        let target = linked(&service, own).await;
        let path = PathBuf::from(&target.path);
        run(
            &runner,
            &path,
            &["switch", "-q", "-c", "michael/ENG-46-local"],
        )
        .await;
        run(&runner, &path, &["switch", "-q", own]).await;
        let open = wt_core::OtherBranch {
            branch: "michael/ENG-46-local".into(),
            number: Some(78),
            state: wt_core::OtherPrState::Open,
            draft: false,
            checked_at_ms: Some(now_ms()),
        };
        let slug = target.slug().to_owned();
        service
            .mutate_store(&cancellation, move |store| {
                store.record_other_branches(&slug, None, std::slice::from_ref(&open))
            })
            .await
            .unwrap();
        assert_eq!(
            service
                .removal_hazards(&target, false, &cancellation)
                .await
                .unwrap(),
            [wt_core::open_pr_hazard(
                "michael/ENG-46-local",
                Some(78),
                None,
                true
            )]
        );
    }

    /// A Rift clone's stash is kept by the main clone only when the main
    /// clone has that same stash, not merely some stash.
    #[tokio::test]
    async fn clone_removal_refuses_its_stash_although_the_main_clone_has_another() {
        let (_scratch, mut service, runner, main, root) = setup().await;
        service.config.rift_binary = "/nonexistent/rift-must-not-run".into();
        let cancellation = CancellationToken::new();
        fs::write(main.join("tracked.txt"), "main clone shelved\n")
            .await
            .unwrap();
        run(&runner, &main, &["stash"]).await;
        let target = retired_clone_fixture(&runner, &main, &root, "stashed-both").await;
        let path = PathBuf::from(&target.path);
        fs::write(path.join("tracked.txt"), "clone shelved\n")
            .await
            .unwrap();
        run(&runner, &path, &["stash"]).await;
        let stash = rev(&runner, &path, "refs/stash").await;
        assert_ne!(stash, rev(&runner, &main, "refs/stash").await);

        let result = service
            .remove(&target, RemoveOptions::default(), &cancellation)
            .await;
        let expected = format!("1 stash (latest {})", &stash[..10]);
        assert!(
            matches!(result, Err(LifecycleError::Refused(ref message)) if message.contains(&expected)),
            "{result:?}"
        );
        assert!(path.exists());
    }

    #[test]
    fn a_slug_that_could_leave_the_worktree_root_is_refused() {
        for unsafe_slug in ["", ".", "..", "a/b", "a\\b", "a\nb", "tab\there"] {
            assert!(
                matches!(validate_slug(unsafe_slug), Err(LifecycleError::Invalid(_))),
                "{unsafe_slug:?}"
            );
        }
        for slug in ["ENG-1-a", "..a", "a.b", "café"] {
            assert!(validate_slug(slug).is_ok(), "{slug:?}");
        }
    }

    #[test]
    fn an_object_id_is_a_full_sha1_or_sha256_in_hex() {
        assert!(valid_object_id(&"a1".repeat(20)));
        assert!(valid_object_id(&"F0".repeat(32)));
        for invalid in [
            "a".repeat(39),
            "a".repeat(41),
            "g".repeat(40),
            "z".repeat(64),
            String::new(),
        ] {
            assert!(!valid_object_id(&invalid), "{invalid}");
        }
    }

    /// Only a prunable linked worktree whose directory is gone is missing;
    /// a registration Git calls prunable while its directory exists is not.
    #[tokio::test]
    async fn a_checkout_is_missing_only_when_git_and_the_filesystem_agree() {
        let (scratch, service, _runner, _main, _root) = setup().await;
        let target = linked(&service, "michael/ENG-47-missing").await;
        let row = live_row(&service, &target).await;
        assert!(!checkout_missing(&row).await);
        let prunable = WorktreeRecord {
            prunable: true,
            ..row.clone()
        };
        assert!(!checkout_missing(&prunable).await);
        let mut gone = prunable.clone();
        gone.target.path = scratch.path().join("gone").to_string_lossy().into_owned();
        assert!(checkout_missing(&gone).await);
        let not_prunable = WorktreeRecord {
            prunable: false,
            ..gone.clone()
        };
        assert!(!checkout_missing(&not_prunable).await);
        let main = WorktreeRecord {
            is_main: true,
            ..gone
        };
        assert!(!checkout_missing(&main).await);
    }

    /// The untracked names a capture keeps fill the output limit exactly;
    /// one byte more marks the capture overflowed.
    #[test]
    fn untracked_names_fill_the_output_limit_and_no_more() {
        let record = |name_len: usize| {
            let mut bytes = b"? ".to_vec();
            bytes.extend(std::iter::repeat_n(b'a', name_len));
            bytes.push(0);
            bytes
        };
        let mut exact = StatusUntracked::default();
        exact.feed(&record(PROCESS_OUTPUT_LIMIT - 1));
        assert!(!exact.overflowed);
        assert_eq!(exact.paths.len(), PROCESS_OUTPUT_LIMIT);
        let mut over = StatusUntracked::default();
        over.feed(&record(PROCESS_OUTPUT_LIMIT));
        assert!(over.overflowed);
        assert!(over.paths.is_empty());
    }

    #[test]
    fn a_path_that_could_leave_the_checkout_is_refused() {
        for escaping in ["../secret", "config/../../secret", "/etc/passwd"] {
            assert!(
                matches!(
                    validate_relative_path(escaping),
                    Err(LifecycleError::Invalid(_))
                ),
                "{escaping}"
            );
        }
        assert_eq!(
            validate_relative_path("config/.env").unwrap(),
            Path::new("config/.env")
        );
        let scratch = tempfile::tempdir().unwrap();
        let checkout = scratch.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::write(scratch.path().join("outside"), "x").unwrap();
        let read = |listing: &[u8]| {
            untracked_metadata(
                &checkout,
                listing,
                Some(Duration::from_secs(30)),
                &CancellationToken::new(),
            )
        };
        assert!(matches!(
            read(b"../outside\0"),
            Err(UntrackedSnapshotError::Unsafe(_))
        ));
    }

    #[test]
    fn only_a_counted_unpushed_commit_or_stash_line_is_lost_work() {
        for not_lost in [
            "2 open threads",
            "some unpushed commits",
            "many stashes (latest 0123456789)",
            "x unpushed commit on branch side",
        ] {
            assert!(!is_lost_work_hazard(not_lost), "{not_lost}");
        }
    }

    /// The directory moved aside must be the one the witness verified: a
    /// symlink, a file or another directory in its place is refused untouched.
    #[cfg(unix)]
    #[tokio::test]
    async fn quarantine_refuses_anything_but_the_witnessed_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let checkout = scratch.path().join("checkout");
        let other = scratch.path().join("other");
        let file = scratch.path().join("file");
        let link = scratch.path().join("link");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(&file, "x").unwrap();
        std::os::unix::fs::symlink(&checkout, &link).unwrap();
        let identity = |path: &Path| directory_identity(&std::fs::symlink_metadata(path).unwrap());
        for (path, expected) in [
            (&checkout, identity(&other)),
            (&file, identity(&file)),
            (&link, identity(&link)),
        ] {
            let refused = quarantine_checkout(path, expected, true).await;
            assert!(
                matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("identity changed before removal")),
                "{}: {refused:?}",
                path.display()
            );
            assert!(std::fs::symlink_metadata(path).is_ok());
        }
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 4);
    }

    #[tokio::test]
    async fn a_target_resolves_only_to_the_row_with_its_slug_at_its_path() {
        let (scratch, service, _runner, _main, _root) = setup().await;
        let target = linked(&service, "michael/ENG-39-resolve").await;
        assert_eq!(live_row(&service, &target).await.target, target);
        let mut elsewhere = target.clone();
        elsewhere.path = scratch
            .path()
            .join("other root")
            .join(target.slug())
            .to_string_lossy()
            .into_owned();
        let refused = service
            .find_live_target(&elsewhere, &CancellationToken::new())
            .await;
        assert!(
            matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("not a live local worktree")),
            "{refused:?}"
        );
    }

    /// Names in the reflog are branches only while a local or origin ref
    /// has them; one another worktree has checked out is that worktree's.
    #[cfg(unix)]
    #[tokio::test]
    async fn other_branch_names_keep_only_real_branches_no_other_worktree_holds() {
        let (scratch, service, runner, main, root) = setup().await;
        let cancellation = CancellationToken::new();
        with_bare_origin(&runner, scratch.path(), &main).await;
        let own = "michael/ENG-40-names";
        let target = linked(&service, own).await;
        let path = PathBuf::from(&target.path);
        run(&runner, &path, &["tag", "v1"]).await;
        let head = rev(&runner, &path, "HEAD").await;
        for detached in ["v1", head.as_str()] {
            run(&runner, &path, &["checkout", "-q", detached]).await;
            run(&runner, &path, &["switch", "-q", own]).await;
        }
        for branch in ["side", "pushed-only", "elsewhere", "gone"] {
            run(&runner, &path, &["switch", "-q", "-c", branch]).await;
            run(&runner, &path, &["switch", "-q", own]).await;
        }
        run(&runner, &path, &["push", "-q", "origin", "pushed-only"]).await;
        run(
            &runner,
            &path,
            &["branch", "-q", "-D", "pushed-only", "gone"],
        )
        .await;
        run(
            &runner,
            &main,
            &[
                "worktree",
                "add",
                "-q",
                root.join("holder").to_str().unwrap(),
                "elsewhere",
            ],
        )
        .await;
        let row = live_row(&service, &target).await;
        let (names, readable) = service
            .other_branch_names(&row, None, &cancellation)
            .await
            .unwrap();
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            ["pushed-only", "side"]
        );
        assert!(readable);

        // Refs that cannot be listed prove nothing, and say so.
        let pointer = path.join(".git");
        let saved = fs::read(&pointer).await.unwrap();
        fs::write(&pointer, "gitdir: /nonexistent/wt-fixture\n")
            .await
            .unwrap();
        let unlisted = service.other_branch_names(&row, None, &cancellation).await;
        fs::write(&pointer, saved).await.unwrap();
        assert!(!unlisted.unwrap().1);
    }

    /// A reflog that is absent says the checkout was on nothing else; one
    /// that exists and cannot be read says nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_reflog_is_not_an_empty_one() {
        let (scratch, service, _runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let target = linked(&service, "michael/ENG-41-reflog").await;
        let row = live_row(&service, &target).await;
        let absent = scratch.path().join("no reflog");
        fs::create_dir_all(&absent).await.unwrap();
        let broken = scratch.path().join("broken reflog");
        fs::create_dir_all(broken.join("logs/HEAD")).await.unwrap();
        let readable = |git_dir: PathBuf| {
            let row = WorktreeRecord {
                git_dir: Some(git_dir),
                ..row.clone()
            };
            let (service, cancellation) = (&service, &cancellation);
            async move {
                service
                    .other_branch_names(&row, None, cancellation)
                    .await
                    .unwrap()
                    .1
            }
        };
        assert!(readable(absent).await);
        assert!(!readable(broken).await);
    }

    /// A checkout that is gone keeps the branches recorded for it in the
    /// main clone, and a pull request may be open on one of them.
    #[tokio::test]
    async fn a_missing_checkout_still_holds_for_its_other_branches() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        with_bare_origin(&runner, scratch.path(), &main).await;
        let own = "michael/ENG-42-missing";
        let target = linked(&service, own).await;
        let path = PathBuf::from(&target.path);
        run(&runner, &path, &["switch", "-q", "-c", "side"]).await;
        run(&runner, &path, &["push", "-q", "origin", "side"]).await;
        run(&runner, &path, &["switch", "-q", own]).await;
        let side = wt_core::OtherBranch {
            branch: "side".into(),
            ..wt_core::OtherBranch::default()
        };
        let slug = target.slug().to_owned();
        service
            .mutate_store(&cancellation, move |store| {
                store.record_other_branches(&slug, Some(own), std::slice::from_ref(&side))
            })
            .await
            .unwrap();
        fs::remove_dir_all(&path).await.unwrap();
        let revision = service
            .removal_revision(&target, false, &cancellation)
            .await
            .unwrap();
        assert!(
            revision
                .hazards
                .contains(&wt_core::unknown_pr_hazard("side")),
            "{:?}",
            revision.hazards
        );
    }

    /// Git keeps a missing checkout's registration, reflog included, in the
    /// main clone until the removal prunes it, so a branch only that reflog
    /// names is still one this worktree used.
    #[tokio::test]
    async fn a_missing_checkout_still_reads_its_reflog_for_other_branches() {
        let (scratch, service, runner, main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        with_bare_origin(&runner, scratch.path(), &main).await;
        let own = "michael/ENG-44-reflog";
        let target = linked(&service, own).await;
        let path = PathBuf::from(&target.path);
        run(&runner, &path, &["switch", "-q", "-c", "side"]).await;
        run(&runner, &path, &["push", "-q", "origin", "side"]).await;
        run(&runner, &path, &["switch", "-q", own]).await;
        fs::remove_dir_all(&path).await.unwrap();
        let revision = service
            .removal_revision(&target, false, &cancellation)
            .await
            .unwrap();
        assert_eq!(
            revision.hazards,
            [
                MISSING_CHECKOUT_HAZARD.to_owned(),
                wt_core::unknown_pr_hazard("side")
            ]
        );

        // A registration that cannot be found is not one with no history.
        let mut row = live_row(&service, &target).await;
        assert!(row.git_dir.is_none());
        row.target.path = scratch
            .path()
            .join("never registered")
            .display()
            .to_string();
        assert!(
            !service
                .other_branch_names(&row, None, &cancellation)
                .await
                .unwrap()
                .1
        );
    }

    #[tokio::test]
    async fn a_malformed_published_base_proof_removes_nothing() {
        let (_scratch, service, _runner, _main, _root) = setup().await;
        let cancellation = CancellationToken::new();
        let target = linked(&service, "michael/ENG-43-proof").await;
        let revision = service
            .removal_revision(&target, true, &cancellation)
            .await
            .unwrap();
        let tip = "a".repeat(40);
        for (reference, tip) in [
            ("main", tip.clone()),
            ("refs/heads/main", "a".repeat(39)),
            ("refs/heads/main", "g".repeat(40)),
        ] {
            let mut forged = revision.clone();
            forged.published_base = Some(Box::new((reference.into(), tip)));
            let refused = service
                .remove_with_revision(
                    &target,
                    RemoveOptions {
                        landed: true,
                        ..RemoveOptions::default()
                    },
                    &forged,
                    &cancellation,
                )
                .await;
            assert!(
                matches!(&refused, Err(LifecycleError::Refused(message)) if message.contains("invalid published-base")),
                "{reference}: {refused:?}"
            );
            assert!(Path::new(&target.path).exists());
        }
    }
}
