//! The removal revision: a fingerprint of a checkout that a confirmation
//! witnesses and removal compares again under the slug lock.

use super::*;

impl LifecycleService {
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

    pub(super) async fn verify_removal_revision(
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
}

const MAX_UNTRACKED_FILES: usize = 4096;

fn same_checkout_revision(current: &RemovalRevision, expected: &RemovalRevision) -> bool {
    current.key == expected.key
        && current.path == expected.path
        && current.branch == expected.branch
        && current.head == expected.head
        && current.digest == expected.digest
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
pub(super) enum UntrackedSnapshotError {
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
pub(super) struct UntrackedSnapshot {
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
pub(super) fn untracked_metadata(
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

/// Marks a revision digest whose untracked set was pinned without reading
/// any file contents. Rechecks of such a witness skip hashing too, so they
/// compare like with like and do not spend the hashing budget again.
const STAT_ONLY_DIGEST_PREFIX: &str = "stat:";

/// Revision digest that witnesses a plan made against a missing checkout.
pub(super) const MISSING_CHECKOUT_DIGEST: &str = "missing-checkout";

#[cfg(test)]
#[path = "revision_tests.rs"]
mod tests;
