//! Shared worktree facts used by local CLI output and worker snapshots.

use std::path::Path;

use crate::commands::resolve::run_git;
use wt_app_core::context::AppContext;

/// Checkout statuses a one-shot command reads at once: the process runner's
/// own bound. The board keeps the repository's lower default because it
/// rereads for as long as it runs.
const COMMAND_STATUS_READS: std::num::NonZeroUsize = std::num::NonZeroUsize::new(8).unwrap();

/// The repository as a one-shot command reads fleet statuses from it: at the
/// runner's own bound.
fn display_reader(context: &AppContext) -> wt_vcs::GitRepository {
    (*context.repository)
        .clone()
        .with_max_concurrent_status(COMMAND_STATUS_READS)
}

/// Every checkout with its Git status, for a command that reads them once
/// and exits.
pub async fn inventory_status(
    context: &AppContext,
) -> Result<Vec<wt_vcs::WorktreeSnapshot>, wt_vcs::RepositoryError> {
    display_reader(context)
        .inventory_status(&context.cancellation)
        .await
}

/// The Git status of each of `records`, for a command that listed the
/// worktrees itself so its other reads could start alongside this one.
pub async fn statuses(
    context: &AppContext,
    records: Vec<wt_vcs::WorktreeRecord>,
) -> Vec<wt_vcs::WorktreeSnapshot> {
    display_reader(context)
        .statuses(records, &context.cancellation)
        .await
}

/// Where a listed row's Git status came from. It serializes as
/// `{"source": "host" | "direct", "age_ms": n}`, the age taken when the row
/// is serialized: how long before that its status read began.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FactSource {
    /// `host`: a running host's read, checked against this command's own
    /// stat of the checkout's HEAD, index and refs. `direct`: read now.
    pub source: &'static str,
    pub read_started_ms: i64,
}

impl serde::Serialize for FactSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut row = serializer.serialize_struct("FactSource", 2)?;
        row.serialize_field("source", self.source)?;
        let age = crate::host_facts::now_ms().saturating_sub(self.read_started_ms);
        row.serialize_field("age_ms", &age.max(0))?;
        row.end()
    }
}

/// The statuses a listing shows: a running host's reads where
/// `wt_ops::host_facts` can vouch for them, the rest read now. Display
/// only; a command that decides calls `statuses` or `inventory_status`.
/// `fresh` reads every row directly.
pub async fn display_statuses(
    context: &AppContext,
    records: Vec<wt_vcs::WorktreeRecord>,
    fresh: bool,
) -> (
    Vec<wt_vcs::WorktreeSnapshot>,
    std::collections::BTreeMap<String, FactSource>,
) {
    let mut cached = std::collections::BTreeMap::new();
    if !fresh && !records.is_empty() {
        // The host keys its rows over the whole inventory, main and every
        // checkout a selection leaves out, so a duplicate slug is keyed the
        // same here.
        if let Ok(inventory) = context.repository.inventory(&context.cancellation).await {
            let keys = inventory
                .iter()
                .map(|record| record.target.path.clone())
                .zip(crate::host_facts::row_keys(&inventory))
                .collect::<std::collections::BTreeMap<_, _>>();
            let dir = crate::host_facts::directory(
                &context.config.paths.cache_root,
                &context.config.repo_id,
            );
            let listed = records.clone();
            if let Ok((taken, refused)) = tokio::task::spawn_blocking(move || {
                crate::host_facts::read(
                    &dir,
                    &listed,
                    &keys,
                    wt_app_core::build_info::build_id(),
                    crate::host_facts::now_ms(),
                )
            })
            .await
            {
                tracing::debug!(taken = taken.len(), ?refused, "host facts for a listing");
                cached = taken;
            }
        }
    }
    let direct: Vec<_> = records
        .iter()
        .filter(|record| !cached.contains_key(&record.target.path))
        .cloned()
        .collect();
    let direct_started = crate::host_facts::now_ms();
    let read = if direct.is_empty() {
        Vec::new()
    } else {
        statuses(context, direct).await
    };
    let mut read: std::collections::BTreeMap<_, _> = read
        .into_iter()
        .map(|snapshot| (snapshot.worktree.target.path.clone(), snapshot))
        .collect();
    let mut sources = std::collections::BTreeMap::new();
    let snapshots = records
        .into_iter()
        .filter_map(|record| {
            let path = record.target.path.clone();
            if let Some(cached) = cached.remove(&path) {
                sources.insert(
                    path,
                    FactSource {
                        source: "host",
                        read_started_ms: cached.read_started_ms,
                    },
                );
                return Some(wt_vcs::WorktreeSnapshot {
                    worktree: record,
                    status: Some(cached.status),
                    error: None,
                });
            }
            let snapshot = read.remove(&path)?;
            sources.insert(
                path,
                FactSource {
                    source: "direct",
                    read_started_ms: direct_started,
                },
            );
            Some(snapshot)
        })
        .collect();
    (snapshots, sources)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PushFacts {
    pub unpushed: Option<u64>,
    pub pushed: Option<bool>,
    pub ahead_of_base: Option<u64>,
}

/// Compute push counts using wt's public contract: `unpushed` counts the
/// commits neither `origin/<branch>` nor the base has, while `ahead_of_base`
/// is relative to the recorded fork base (or configured trunk). Nulls mean
/// Git could not prove the fact.
pub async fn push_facts(
    context: &AppContext,
    path: &Path,
    branch: &str,
    effective_base: &str,
) -> PushFacts {
    let base_ref = base_ref(context, path, effective_base).await;
    let ahead_of_base = commit_count(context, path, &["HEAD", &format!("^{base_ref}")]).await;
    let origin_ref = format!("origin/{branch}");
    let origin_exists = run_git(
        context,
        path,
        ["rev-parse", "--verify", "--quiet", origin_ref.as_str()],
    )
    .await
    .ok()
    .and_then(|output| origin_ref_exists(output.status.code()));

    match origin_exists {
        Some(true) => PushFacts {
            // The same count removal reports as lost work: see
            // `wt_vcs::unpushed_beyond`.
            unpushed: unpushed(context, path, branch, effective_base, None).await,
            pushed: Some(true),
            ahead_of_base,
        },
        Some(false) => PushFacts {
            // Counted from the base, but what is shown is what no origin
            // ref has: a local-only parent's commits too.
            unpushed: unpushed(context, path, branch, effective_base, Some(&base_ref)).await,
            pushed: Some(false),
            ahead_of_base,
        },
        None => PushFacts {
            unpushed: None,
            pushed: None,
            ahead_of_base,
        },
    }
}

/// `rev-parse --verify --quiet` exits 1 only for a missing ref; any other
/// failure (a broken or missing repository) proves nothing about it.
fn origin_ref_exists(code: Option<i32>) -> Option<bool> {
    match code {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// `never_pushed_from`: the base a branch origin does not have counts
/// from; `None` counts from `origin/<branch>`.
async fn unpushed(
    context: &AppContext,
    path: &Path,
    branch: &str,
    effective_base: &str,
    never_pushed_from: Option<&str>,
) -> Option<u64> {
    let recorded = Some(effective_base).filter(|base| !base.is_empty());
    let bases = wt_vcs::origin_base_refs(recorded, &context.config.branch.base, branch);
    let read = |args: Vec<String>| async move {
        let output = run_git(context, path, args).await.ok()?;
        Some(wt_vcs::GitRead {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        })
    };
    let own = format!("refs/remotes/origin/{branch}");
    let (known, origin) = match never_pushed_from {
        Some(base) => (base.to_owned(), bases),
        None => (own.clone(), std::iter::once(own).chain(bases).collect()),
    };
    wt_vcs::unpushed_beyond(&known, &origin, read).await
}

/// The revision `ahead_of_base` counts from: the recorded base, or the
/// trunk as the main clone last fetched it.
async fn base_ref(context: &AppContext, path: &Path, base: &str) -> String {
    let trunk = &context.config.branch.base;
    let requested = if base.is_empty() {
        trunk.as_str()
    } else {
        base
    };
    if requested == trunk || requested == format!("origin/{trunk}") {
        let origin_trunk = format!("origin/{trunk}");
        let fresh = run_git(
            context,
            &context.config.paths.main_clone,
            ["rev-parse", origin_trunk.as_str()],
        )
        .await
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
        if let Some(sha) = fresh {
            let commit = format!("{sha}^{{commit}}");
            let available = run_git(context, path, ["cat-file", "-e", commit.as_str()])
                .await
                .ok()
                .is_some_and(|output| output.status.success());
            if available { sha } else { origin_trunk }
        } else {
            origin_trunk
        }
    } else {
        let local = run_git(context, path, ["rev-parse", requested])
            .await
            .ok()
            .filter(|output| output.status.success());
        if local.is_some() {
            requested.to_owned()
        } else {
            let origin = format!("origin/{requested}");
            let remote = run_git(context, path, ["rev-parse", origin.as_str()])
                .await
                .ok()
                .is_some_and(|output| output.status.success());
            if remote {
                origin
            } else {
                format!("origin/{trunk}")
            }
        }
    }
}

async fn commit_count(context: &AppContext, path: &Path, revisions: &[&str]) -> Option<u64> {
    let args = ["rev-list", "--count"]
        .into_iter()
        .chain(revisions.iter().copied())
        .chain(["--"]);
    let output = run_git(context, path, args)
        .await
        .ok()?
        .checked("git")
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_ref_proves_the_branch_unpushed() {
        assert_eq!(origin_ref_exists(Some(0)), Some(true));
        assert_eq!(origin_ref_exists(Some(1)), Some(false));
        // Not a repository, corrupt refs, or a signal: unknown.
        assert_eq!(origin_ref_exists(Some(128)), None);
        assert_eq!(origin_ref_exists(None), None);
    }

    fn git(cwd: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    /// The branch was pushed with one commit of its own, then rebased onto a
    /// base that moved three commits. Those three are the base's: what is
    /// unpushed is the one rebased commit.
    #[tokio::test]
    async fn a_rebased_branch_counts_only_its_own_commits_as_unpushed() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let main = ctx.config.paths.main_clone.clone();
        let one = ctx.config.paths.worktree_root.join("one");
        let origin = fixture._root.path().join("origin.git");
        git(&main, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(
            &main,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&main, &["push", "-q", "origin", "main"]);
        std::fs::write(one.join("own.txt"), "own\n").unwrap();
        git(&one, &["add", "own.txt"]);
        git(&one, &["commit", "-qm", "own work"]);
        git(&one, &["push", "-q", "origin", "feature/one"]);
        for n in 0..3 {
            std::fs::write(main.join("tracked.txt"), format!("trunk {n}\n")).unwrap();
            git(&main, &["commit", "-qam", "advance trunk"]);
        }
        git(&main, &["push", "-q", "origin", "main"]);
        git(&one, &["rebase", "-q", "origin/main"]);

        let facts = push_facts(ctx, &one, "feature/one", "main").await;
        assert_eq!(
            facts,
            PushFacts {
                unpushed: Some(1),
                pushed: Some(true),
                ahead_of_base: Some(1),
            }
        );
        // A commit of its own made after that is unpushed too.
        std::fs::write(one.join("own.txt"), "more\n").unwrap();
        git(&one, &["commit", "-qam", "more work"]);
        let facts = push_facts(ctx, &one, "feature/one", "main").await;
        assert_eq!((facts.unpushed, facts.ahead_of_base), (Some(2), Some(2)));
        fixture.close().await.unwrap();
    }

    /// A child stacked on a parent whose last two commits are only local,
    /// pushed before it was rebased onto them, with one commit of its own.
    /// The parent's two are on no remote, so they count, as removal counts
    /// them; once the parent pushes, only the child's own commit does.
    #[tokio::test]
    async fn a_stacked_child_counts_its_parents_local_commits_as_removal_does() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let main = ctx.config.paths.main_clone.clone();
        let parent = ctx.config.paths.worktree_root.join("one");
        let child = ctx.config.paths.worktree_root.join("two");
        let origin = fixture._root.path().join("origin.git");
        git(&main, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(
            &main,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&main, &["push", "-q", "origin", "main"]);
        git(&parent, &["push", "-q", "origin", "feature/one"]);
        std::fs::write(child.join("child.txt"), "child\n").unwrap();
        git(&child, &["add", "child.txt"]);
        git(&child, &["commit", "-qm", "child work"]);
        git(&child, &["push", "-q", "origin", "feature/two"]);
        for n in 0..2 {
            std::fs::write(parent.join("tracked.txt"), format!("parent {n}\n")).unwrap();
            git(&parent, &["commit", "-qam", "parent work"]);
        }
        git(&child, &["rebase", "-q", "feature/one"]);

        let facts = push_facts(ctx, &child, "feature/two", "feature/one").await;
        assert_eq!(facts.unpushed, Some(3));
        // ahead_of_base still counts from the local parent branch.
        assert_eq!(facts.ahead_of_base, Some(1));
        git(&parent, &["push", "-q", "origin", "feature/one"]);
        let facts = push_facts(ctx, &child, "feature/two", "feature/one").await;
        assert_eq!(facts.unpushed, Some(1));
        fixture.close().await.unwrap();
    }

    /// Nothing pushed: the parent has two commits only this machine has, the
    /// child one of its own. The child's unpushed count is all three, as
    /// removal counts them; a branch straight on the trunk counts its own.
    #[tokio::test]
    async fn a_never_pushed_child_counts_its_local_parents_commits() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let main = ctx.config.paths.main_clone.clone();
        let parent = ctx.config.paths.worktree_root.join("one");
        let child = ctx.config.paths.worktree_root.join("two");
        let origin = fixture._root.path().join("origin.git");
        git(&main, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(
            &main,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&main, &["push", "-q", "origin", "main"]);
        // The trunk row first: one commit of its own, never pushed.
        std::fs::write(child.join("own.txt"), "own\n").unwrap();
        git(&child, &["add", "own.txt"]);
        git(&child, &["commit", "-qm", "own"]);
        let facts = push_facts(ctx, &child, "feature/two", "main").await;
        assert_eq!((facts.unpushed, facts.pushed), (Some(1), Some(false)));

        for n in 0..2 {
            std::fs::write(parent.join("tracked.txt"), format!("parent {n}\n")).unwrap();
            git(&parent, &["commit", "-qam", "parent work"]);
        }
        git(&child, &["rebase", "-q", "feature/one"]);
        let facts = push_facts(ctx, &child, "feature/two", "feature/one").await;
        assert_eq!(facts.unpushed, Some(3));
        assert_eq!(facts.ahead_of_base, Some(1));
        fixture.close().await.unwrap();
    }
}
