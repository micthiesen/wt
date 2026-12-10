//! What removing a worktree would lose: uncommitted or unpushed work,
//! stashes, commits only other branches hold, and checks it still owes.

use super::*;

impl LifecycleService {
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

    pub(super) async fn guard_removal(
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
    pub(super) async fn missing_checkout_hazards(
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
                            GitOp::ReadOtherBranchTip,
                        )
                        .await?;
                    hazards.push(unpushed_branch_hazard(count, &branch, tip.trim()));
                }
                None => hazards.push(format!("could not verify pushed state of branch {branch}")),
            }
        }
        Ok(hazards)
    }

    pub(super) async fn collect_removal_hazards(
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
}

/// Git still registers this linked worktree, but its checkout is gone.
pub async fn checkout_missing(row: &WorktreeRecord) -> bool {
    !row.is_main
        && row.kind == wt_vcs::RepositoryKind::LinkedWorktree
        && row.prunable
        && matches!(fs::try_exists(&row.target.path).await, Ok(false))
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
pub(super) const UNHASHED_UNTRACKED_HAZARD: &str =
    "untracked files that could not be fully checked";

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
#[path = "hazards_tests.rs"]
mod tests;
