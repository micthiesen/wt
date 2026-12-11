//! Creating a worktree: the transaction under its slug lock, the backend
//! checkout, copied files, install, and rollback of a failed creation.

use super::*;

/// How old a completed origin fetch may be for a creation to resolve its refs
/// from it instead of fetching again. The events daemon and the board fetch
/// on every push they hear of, and a creation queued behind another used to
/// repeat the fetch that one had just made. Within the window a push to
/// origin is not seen yet, so a new branch forks from a base at most this
/// stale. What must not be stale is fetched for after all: a base that does
/// not resolve, a branch origin already has, and a review's pinned head.
const CREATE_FETCH_REUSE: Duration = Duration::from_secs(30);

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

/// A finished creation, and whether it made the origin fetch whose ref
/// maintenance it therefore owes.
pub(super) struct Created {
    result: CreateResult,
    owes_maintenance: bool,
}

impl LifecycleService {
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

    /// Finish a creation once its slug lock is released: the worktree is
    /// usable, and nothing that waits on the slug waits on the main clone.
    pub(super) async fn settle_creation(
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

    pub(super) async fn create_locked(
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
                        GitOp::FetchReviewedPullRequestHead,
                    )
                    .await?;
                if !fetched_output.status.success() {
                    return Err(process_error(
                        GitOp::FetchReviewedPullRequestHead.text(),
                        &main,
                        fetched_output
                            .checked(GitOp::FetchReviewedPullRequestHead.text())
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
                GitOp::RecordForkPoint,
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
                    GitOp::RecordReviewBranchForkPoint,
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
                if restoring {
                    store.restore_worktree_id(&slug, now_ms())?;
                } else {
                    store.ensure_worktree_id(&slug, now_ms())?;
                }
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

    async fn validate_branch(
        &self,
        branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), LifecycleError> {
        self.run_git(
            &self.config.main_clone,
            ["check-ref-format", "--branch", branch],
            cancellation,
            GitOp::ValidateBranchName,
        )
        .await?;
        Ok(())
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
                GitOp::ResolveGitRef,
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
                GitOp::ResolveGitRef.text(),
                cwd,
                output.checked("git").unwrap_err(),
            )),
        }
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
                // ID of its own, and the old one is held.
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
                self.run_git(main, args, cancellation, GitOp::CreateGitWorktree)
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
                        GitOp::RefreshCopiedGitIndex,
                    )
                    .await?;
                if !matches!(refreshed.status.code(), Some(0 | 1)) {
                    return Err(process_error(
                        GitOp::RefreshCopiedGitIndex.text(),
                        path,
                        refreshed.checked("git").unwrap_err(),
                    ));
                }
                if let Some(source) = base_source {
                    let base = base_ref.expect("stacked base source requires a base ref");
                    let fetch = self
                        .run_git_raw(
                            path,
                            vec![
                                "fetch".into(),
                                "--no-tags".into(),
                                source.as_os_str().to_os_string(),
                                normalize_head_ref(base).into(),
                            ],
                            cancellation,
                            GitOp::FetchStackedBaseIntoRiftClone,
                        )
                        .await?;
                    if !fetch.status.success()
                        && !self
                            .ref_exists(path, base_ref.unwrap_or_default(), cancellation)
                            .await?
                    {
                        return Err(process_error(
                            GitOp::FetchStackedBaseIntoRiftClone.text(),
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
                            GitOp::SwitchRiftCloneBranch,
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
                            GitOp::CreateBranchInRiftClone,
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
                            GitOp::CreateBranchInRiftClone,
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
                    GitOp::CheckBranchUpstream,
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
                        GitOp::SetBranchUpstream,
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
                GitOp::ReadGitHubMergeBase,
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
                GitOp::SetGitHubMergeBase,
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
        let slot = slot?;
        let mut spec = plan.spec;
        if self
            .seed_dependencies(path, &plan.gate_lockfiles, cancellation)
            .await
        {
            // A branch that changes pnpm's layout settings makes pnpm empty
            // the seeded `node_modules` first, which without a terminal it
            // refuses to do unless told it may.
            spec.args
                .push("--config.confirm-modules-purge=false".into());
        }
        Ok(Some(PreparedInstall {
            spec,
            _slot: slot,
            phase: crate::creation_trace::CreationPhase::new(path, "dependency-install"),
        }))
    }

    /// Seed a new checkout's packages from the main clone's before its
    /// install ([`crate::seed`]), when `seed_from_main_clone` asks for it
    /// and for a detected pnpm install only: a
    /// configured command may not be pnpm's. Waits out the main clone's own
    /// install, whose tree is half written while it runs; that install takes
    /// its slot before this lock too, so the wait cannot close a cycle.
    /// Whether it seeded anything; any failure leaves the checkout as it
    /// was, for the full install.
    async fn seed_dependencies(
        &self,
        path: &Path,
        lockfiles: &[&'static str],
        cancellation: &CancellationToken,
    ) -> bool {
        if !self.config.seed_from_main_clone
            || self.config.install_command.is_some()
            || lockfiles != ["pnpm-lock.yaml"]
        {
            return false;
        }
        let (Ok(main), Ok(checkout)) = (
            fs::canonicalize(&self.config.main_clone).await,
            fs::canonicalize(path).await,
        ) else {
            return false;
        };
        if main == checkout {
            return false;
        }
        let Ok(_main_install) = self
            .repository
            .lock_main_dependency_sync(cancellation)
            .await
        else {
            return false;
        };
        let phase = crate::creation_trace::CreationPhase::new(path, "dependency-seed");
        let cancelled = cancellation.clone();
        let seeded = tokio::task::spawn_blocking(move || {
            crate::seed::seed_pnpm_modules(&main, &checkout, || cancelled.is_cancelled())
        })
        .await
        .unwrap_or_else(|join| Err(io::Error::other(join)))
        .map_err(|source| LifecycleError::Io {
            operation: "seed packages from the main clone",
            path: path.to_path_buf(),
            source,
        });
        phase.lifecycle(&seeded);
        match seeded {
            Ok(dirs) => dirs > 0,
            Err(error) => {
                tracing::warn!(target: "wt::creation", path = %path.display(), %error,
                    "seeding packages from the main clone failed; installing them in full");
                false
            }
        }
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
                GitOp::ReadGitWorktreeLocks,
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
                GitOp::PruneAfterFailedCreation,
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
                            .run_git_raw(
                                main,
                                vec![OsString::from("worktree"), "unlock".into(), path.into()],
                                cancellation,
                                GitOp::UnlockInterruptedGitWorktree,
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
                GitOp::RemoveBranchAfterFailedCreation,
            )
            .await?;
        }
        Ok(())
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
                .run_git_raw(
                    path,
                    ["merge-base", reference.as_str(), "HEAD"],
                    cancellation,
                    GitOp::RecordAdoptedBranchForkPoint,
                )
                .await?;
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

pub(super) fn validate_relative_path(path: &str) -> Result<PathBuf, LifecycleError> {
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

#[cfg(test)]
#[path = "create_tests.rs"]
mod tests;
