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

mod create;
mod git;
mod hazards;
mod quarantine;
mod remove;
mod restore;
mod revision;
#[cfg(test)]
mod test_support;

use self::git::*;
use self::hazards::*;
use self::quarantine::*;
use self::revision::*;

pub use self::create::PreparedInstall;
pub use self::hazards::{
    MISSING_CHECKOUT_HAZARD, UNCOMMITTED_HAZARD, checkout_missing, is_lost_work_hazard,
    unpushed_hazard,
};
pub use self::quarantine::QuarantineSweep;

/// Refusal when the removal shown to the user is no longer the current one.
/// Callers match it to report a stale request rather than a failure.
pub const REMOVED_CHANGED: &str = "removed worktree changed after the history view was rendered";

const PROCESS_TIMEOUT: Duration = Duration::from_secs(60);

const PROCESS_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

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
    /// `[lifecycle] seed_from_main_clone`.
    pub seed_from_main_clone: bool,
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
            seed_from_main_clone: config.lifecycle.seed_from_main_clone,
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
    /// What asked for this removal, recorded in the worktree's history.
    pub by: Option<wt_core::RemovedBy>,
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

/// What the starter of a durable removal needs from its worker: the moment
/// the worker holds the worktree's lifecycle lock.
pub struct RemovalHandover {
    /// How long the worker waits for that lock before it refuses the
    /// removal, having changed nothing.
    pub lock_wait: Duration,
    /// Runs once the lock is held and before anything is checked or removed.
    pub locked: Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>,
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

async fn canonicalize(path: &Path, operation: &'static str) -> Result<PathBuf, LifecycleError> {
    fs::canonicalize(path)
        .await
        .map_err(|source| LifecycleError::Io {
            operation,
            path: path.to_path_buf(),
            source,
        })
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

#[cfg(test)]
mod tests {
    use super::create::validate_relative_path;
    use super::*;
    use crate::service::test_support::*;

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
}
