//! Checkouts moved aside for deletion: deleted at low priority, and swept
//! when the worker that moved one aside died before deleting it.

use super::*;

/// Bounded retries of `rm` on an already-verified quarantine. Only
/// `Directory not empty` (entries created mid-deletion) is retried.
const QUARANTINE_DELETE_ATTEMPTS: u32 = 4;

impl LifecycleService {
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
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

pub(super) fn prioritized_rift_gc(rift_binary: &OsString) -> CommandSpec {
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
pub(super) struct DirectoryIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
pub(super) fn directory_identity(metadata: &std::fs::Metadata) -> DirectoryIdentity {
    use std::os::unix::fs::MetadataExt;
    DirectoryIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

#[cfg(not(unix))]
pub(super) fn directory_identity(_metadata: &std::fs::Metadata) -> DirectoryIdentity {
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
pub(super) fn claim_directory(path: &Path) -> io::Result<Option<std::fs::File>> {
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
pub(super) fn claim_directory(_path: &Path) -> io::Result<Option<std::fs::File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "directory locks are unavailable",
    ))
}

/// Move a verified checkout to a fresh `.wt-removing-*` sibling in the same
/// directory, so the rename is atomic and stays on one filesystem. Nothing is
/// deleted here. If the moved directory is not the one that was verified, it
/// is moved back and the removal is refused.
pub(super) async fn quarantine_checkout(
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

#[cfg(test)]
#[path = "quarantine_tests.rs"]
mod tests;
