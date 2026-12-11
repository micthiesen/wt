//! Removing a worktree under its slug lock: the witnessed revision is
//! checked again, the checkout moved aside or removed, and its branches and
//! records settled.

use super::*;

impl LifecycleService {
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
                        by: None,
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
        let mut removed = RemovedWorktree {
            removed_at: now_iso(),
            ..removed
        };
        if let Some(by) = &options.by
            && let Ok(by) = serde_json::to_value(by)
        {
            removed.extra.insert(wt_core::RemovedBy::KEY.to_owned(), by);
        }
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
            GitOp::PruneGitWorktreeMetadata,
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

    pub(super) async fn remove_git_worktree(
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
                GitOp::PruneGitWorktreeMetadata,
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

    pub(super) async fn remove_rift(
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

    pub(super) async fn run_rift_gc(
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
                GitOp::ReadOriginDefaultBranch,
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
            GitOp::DeleteWorktreeBranch,
        )
        .await?;
        Ok(true)
    }

    pub(super) async fn find_live_target(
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

#[cfg(test)]
#[path = "remove_tests.rs"]
mod tests;
