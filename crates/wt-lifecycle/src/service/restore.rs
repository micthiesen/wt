//! Restoring a removed worktree from the history row the user saw.

use super::*;

impl LifecycleService {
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
}

#[cfg(test)]
#[path = "restore_tests.rs"]
mod tests;
