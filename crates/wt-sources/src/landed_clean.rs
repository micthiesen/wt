//! Removing landed worktrees on their own, when `[lifecycle]
//! clean_landed_after` is set, and those of finished routine runs.
//!
//! The rule is `c`'s: a row is taken only while the board's cleanup review
//! would remove it (`wt_board::cleanup::kept_phrase` says nothing keeps
//! it), and only once that has been so without a break for the configured
//! time. Only rows whose work landed are taken, never one that ended with
//! nothing to land, except a routine's: nobody asked for that worktree or is
//! waiting to read it, so it goes once it merged or found nothing to do,
//! whatever the setting. The removal is the review's own: the host plans each
//! row again from current state, with GitHub read afresh, and the worker
//! checks it once more under the worktree's lock, so a row that changed
//! since the board showed it is kept.

use std::collections::{BTreeSet, HashMap};

use wt_app_core::context::AppContext;
use wt_board::{Board, BoardRow, CleanupTarget};
use wt_core::watch::Delay;

/// How often removals are tried. Candidacy is observed on every pass, so a
/// row that stops being one between two tries starts its clock again.
const SWEEP_EVERY_MS: i64 = 60_000;
/// How long a finished routine run stays: its agent may still be ending its
/// turn or closing a check.
const ROUTINE_AFTER_MS: i64 = 5 * 60_000;

pub(crate) struct LandedClean {
    after: Option<Delay>,
    /// When each checkout now a candidate was first seen as one without a
    /// break, by row key and HEAD: a new commit is other work.
    since: HashMap<(String, String), i64>,
    tried_at_ms: Option<i64>,
    /// The error last logged, so a lasting one is told once.
    failing: Option<String>,
}

/// What one round of removals came to.
pub(crate) struct Cleaned {
    count: usize,
    outcome: Result<String, String>,
}

fn candidate(board: &Board, row: &BoardRow, routine: bool) -> bool {
    row.host.is_none()
        && crate::board_layout::in_landed_block(row)
        && (row.git.landed_on.is_some() || (routine && row.nothing_to_land))
        && row.git.head_sha.is_some()
        && row.removal.is_none()
        && row.busy.is_none()
        && wt_board::cleanup::kept_phrase(board, row).is_none()
}

impl LandedClean {
    pub(crate) fn new(after: Option<Delay>) -> Self {
        Self {
            after,
            since: HashMap::new(),
            tried_at_ms: None,
            failing: None,
        }
    }

    /// Note which landed rows `c` would remove on `board` now, and return
    /// the ones to remove: candidates for the whole configured time (a
    /// shorter one for the worktrees of `routine` runs that ended), on a
    /// row no automation is about (`occupied`) and that is not paused.
    /// Nothing is removed while `hold` (automations paused everywhere, a
    /// round in flight), or within a minute of the last try.
    pub(crate) fn pass(
        &mut self,
        board: &Board,
        routine: &BTreeSet<String>,
        occupied: &BTreeSet<String>,
        hold: bool,
        now_ms: i64,
    ) -> Vec<CleanupTarget> {
        let previous = std::mem::take(&mut self.since);
        let mut ready = Vec::new();
        for row in &board.rows {
            let ours = routine.contains(&row.slug);
            let after = if ours {
                Some(ROUTINE_AFTER_MS)
            } else {
                self.after.map(Delay::as_ms)
            };
            let Some(after) = after.filter(|_| candidate(board, row, ours)) else {
                continue;
            };
            let Some(head) = row.git.head_sha.clone() else {
                continue;
            };
            let key = (row.key.clone(), head.clone());
            let since = previous.get(&key).copied().unwrap_or(now_ms);
            self.since.insert(key, since);
            if now_ms.saturating_sub(since) >= after
                && !row.automations_paused
                && !board.automations_pause.holds(&row.slug, now_ms)
                && !occupied.contains(&row.slug)
            {
                ready.push(CleanupTarget {
                    key: row.key.clone(),
                    path: row.path.clone(),
                    branch: row.branch.clone(),
                    head,
                });
            }
        }
        if hold
            || ready.is_empty()
            || self
                .tried_at_ms
                .is_some_and(|at| now_ms - at < SWEEP_EVERY_MS)
        {
            return Vec::new();
        }
        self.tried_at_ms = Some(now_ms);
        ready
    }

    /// Say what a round did, and an error once while it lasts. A row the
    /// host kept stays a candidate and is tried again each minute.
    pub(crate) fn finish(&mut self, cleaned: Cleaned) {
        match cleaned.outcome {
            Ok(summary) => {
                self.failing = None;
                tracing::info!(
                    event_channel = "activity",
                    event_text = %format!("automatic cleanup: {summary}"),
                    rows = cleaned.count,
                    "automatic cleanup of landed worktrees"
                );
            }
            Err(error) => {
                if self.failing.as_ref() != Some(&error) {
                    tracing::warn!(%error, "automatic cleanup of landed worktrees failed; trying again each minute");
                    self.failing = Some(error);
                }
            }
        }
    }
}

/// Remove `targets` as the board's cleanup review does once confirmed.
pub(crate) async fn clean(context: AppContext, targets: Vec<CleanupTarget>) -> Cleaned {
    let count = targets.len();
    let outcome = async {
        wt_ops::lifecycle_ops::start_auto_cleanup(&context, &targets)
            .await?
            .finish()
            .await
    }
    .await
    .map_err(|error: anyhow::Error| format!("{error:#}"));
    Cleaned { count, outcome }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_board::{GitPresentation, LandingKind, OwedBlock};
    use wt_core::OwedPhase;

    const MINUTE: i64 = 60_000;

    fn landed(slug: &str) -> BoardRow {
        BoardRow {
            key: slug.into(),
            slug: slug.into(),
            path: format!("/worktrees/{slug}"),
            branch: format!("feature/{slug}"),
            owed_phase: Some(OwedPhase::Done),
            owed_block: Some(OwedBlock::Done),
            git: GitPresentation {
                head_sha: Some("head".into()),
                landed_on: Some(LandingKind::Base),
                tracked_changes: Some(0),
                untracked_files: Some(0),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn board(rows: Vec<BoardRow>) -> Board {
        // Every row's sessions are read and none runs.
        let mut board = Board {
            rows,
            ..Default::default()
        };
        for row in &board.rows {
            board.session_menus.entry(row.key.clone()).or_default();
        }
        board
    }

    fn keys(targets: &[CleanupTarget]) -> Vec<&str> {
        targets.iter().map(|target| target.key.as_str()).collect()
    }

    #[test]
    fn a_landed_row_is_removed_only_after_staying_a_candidate_for_the_whole_time() {
        let after = Delay::parse("30m").unwrap();
        let mut sweep = LandedClean::new(Some(after));
        let none = BTreeSet::new();
        // Dirty work keeps a row out of `c`, so out of this too.
        let mut dirty = landed("dirty");
        dirty.git.tracked_changes = Some(2);
        // Work that ended with nothing to land is not a landed row.
        let mut ended = landed("ended");
        ended.git.landed_on = None;
        ended.nothing_to_land = true;
        let mut remote = landed("remote");
        remote.host = Some("box".into());
        let shown = board(vec![landed("done"), dirty.clone(), ended, remote]);
        assert!(wt_board::cleanup::kept_phrase(&shown, &shown.rows[0]).is_none());
        assert!(sweep.pass(&shown, &none, &none, false, 0).is_empty());
        assert!(
            sweep
                .pass(&shown, &none, &none, false, 29 * MINUTE)
                .is_empty()
        );
        assert_eq!(
            keys(&sweep.pass(&shown, &none, &none, false, 30 * MINUTE)),
            ["done"]
        );
        // Tried once a minute, and never while held or an automation is
        // about the row.
        assert!(
            sweep
                .pass(&shown, &none, &none, false, 30 * MINUTE + 1)
                .is_empty()
        );
        assert!(
            sweep
                .pass(&shown, &none, &none, true, 32 * MINUTE)
                .is_empty()
        );
        let busy = BTreeSet::from(["done".to_owned()]);
        assert!(
            sweep
                .pass(&shown, &none, &busy, false, 33 * MINUTE)
                .is_empty()
        );
        assert_eq!(
            keys(&sweep.pass(&shown, &none, &none, false, 34 * MINUTE)),
            ["done"]
        );

        // A row that stops being a candidate starts over, as does a new HEAD.
        dirty.git.tracked_changes = Some(0);
        let mut edited = landed("done");
        edited.git.tracked_changes = Some(1);
        let changed = board(vec![edited, dirty]);
        assert!(
            sweep
                .pass(&changed, &none, &none, false, 40 * MINUTE)
                .is_empty()
        );
        let mut moved = landed("done");
        moved.git.head_sha = Some("next".into());
        let again = board(vec![moved, changed.rows[1].clone()]);
        assert!(
            sweep
                .pass(&again, &none, &none, false, 69 * MINUTE)
                .is_empty()
        );
        assert_eq!(
            keys(&sweep.pass(&again, &none, &none, false, 70 * MINUTE)),
            ["dirty"]
        );
        assert_eq!(
            keys(&sweep.pass(&again, &none, &none, false, 99 * MINUTE)),
            ["done", "dirty"]
        );
    }

    #[test]
    fn a_finished_routine_run_is_removed_without_the_setting() {
        let mut sweep = LandedClean::new(None);
        let none = BTreeSet::new();
        let routine = BTreeSet::from(["docs-dec23".to_owned(), "docs-dec24".to_owned()]);
        let mut nothing = landed("docs-dec23");
        nothing.git.landed_on = None;
        nothing.nothing_to_land = true;
        // Work left in the checkout keeps it, as it keeps any other.
        let mut dirty = nothing.clone();
        (dirty.key, dirty.slug) = ("docs-dec24".into(), "docs-dec24".into());
        dirty.git.untracked_files = Some(1);
        let shown = board(vec![landed("mine"), nothing, dirty]);
        assert!(sweep.pass(&shown, &routine, &none, false, 0).is_empty());
        assert_eq!(
            keys(&sweep.pass(&shown, &routine, &none, false, 5 * MINUTE)),
            ["docs-dec23"]
        );
    }
}
