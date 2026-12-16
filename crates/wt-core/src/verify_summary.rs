//! Where a landed worktree's checks stand, read once for every surface
//! that says so: the Landed block, the removed view and their panes.
//!
//! The owed list says what is still open. This adds what is closed, so
//! "nothing was ever to check", "all of it was checked" and "part of it
//! was" read differently, and says whether an open check holds a release.

use serde::{Deserialize, Serialize};

use crate::{
    OwedItem, OwedKind, OwedState,
    provided::{ProvidedStanding, RowProvided},
};

/// Where a removal record keeps how many of the provider's checks were
/// closed when the worktree went: the provider's mirror forgets a settled
/// pull request once its worktree is gone.
pub const CHECKS_CLOSED: &str = "providedChecksClosed";

/// The one word for where the checks stand, least pressing first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyStanding {
    /// Nothing was ever to check.
    #[default]
    None,
    /// Every check is closed.
    Verified,
    /// Something is open and nothing can be run yet.
    Waiting,
    /// A check can be run now.
    Due,
    /// A check was recorded broken and no fix is linked.
    Broken,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VerifySummary {
    pub standing: VerifyStanding,
    /// Checks closed, and checks in all. A pull request whose checks the
    /// provider has not listed yet is open and counts in neither.
    pub done: u32,
    pub total: u32,
    /// An open check holds the next release: a provider's check that says
    /// so and can be run, or a due check of the worktree's own set
    /// `--before-release`.
    pub blocking: bool,
    pub overdue: bool,
}

impl VerifySummary {
    /// `1/3` while some checks are closed and some are not.
    pub fn partial(&self) -> Option<String> {
        (self.open() && self.done > 0).then(|| format!("{}/{}", self.done, self.total))
    }

    pub const fn open(&self) -> bool {
        matches!(
            self.standing,
            VerifyStanding::Waiting | VerifyStanding::Due | VerifyStanding::Broken
        )
    }
}

/// The standing of a landed worktree's checks. The provider's come from
/// its mirror, open and closed alike; the worktree's own open ones from its
/// owed list, and `own_verified` says its status is `verified`, which is
/// how an own check reads once closed. `closed_before` is what a removal
/// record kept under [`CHECKS_CLOSED`], counted while the mirror no longer
/// lists the pull request.
pub fn verify_summary(
    items: &[OwedItem],
    provided: &RowProvided,
    own_verified: bool,
    closed_before: u32,
    now_ms: i64,
) -> VerifySummary {
    let own = || {
        items
            .iter()
            .filter(|item| item.kind == OwedKind::Check && item.provided.is_none())
    };
    let mut standing = VerifyStanding::None;
    let (mut done, mut total, mut blocking) = (0usize, 0usize, false);
    let mut raise = |to: VerifyStanding| standing = standing.max(to);
    if provided.prs.is_empty() && closed_before > 0 {
        done = closed_before as usize;
        total = done;
        raise(VerifyStanding::Verified);
    }
    for entry in &provided.prs {
        if entry.checks.is_empty() && entry.unlisted(now_ms) {
            raise(VerifyStanding::Waiting);
        }
        for check in &entry.checks {
            total += 1;
            let at = check.standing(entry.stage);
            let to = match at {
                ProvidedStanding::Closed => {
                    done += 1;
                    VerifyStanding::Verified
                }
                ProvidedStanding::Broken => VerifyStanding::Broken,
                ProvidedStanding::Due | ProvidedStanding::Recheck(_) => VerifyStanding::Due,
                ProvidedStanding::AwaitingDeploy
                | ProvidedStanding::Automatic
                | ProvidedStanding::Unlisted
                | ProvidedStanding::AwaitingFix(_) => VerifyStanding::Waiting,
            };
            raise(to);
            blocking |= check.holds
                && !matches!(
                    at,
                    ProvidedStanding::Closed | ProvidedStanding::AwaitingDeploy
                );
        }
    }
    for item in own() {
        total += 1;
        let due = item.state == OwedState::Due;
        raise(if due {
            VerifyStanding::Due
        } else {
            VerifyStanding::Waiting
        });
        blocking |= due && item.before_release;
    }
    // The provider's record replaces the worktree's own check where it
    // lists one, so the status speaks only where it lists none.
    if own_verified && total == 0 {
        done = 1;
        total = 1;
        raise(VerifyStanding::Verified);
    }
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    VerifySummary {
        standing,
        done: count(done),
        total: count(total),
        blocking,
        overdue: items
            .iter()
            .any(|item| item.kind == OwedKind::Check && item.overdue),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provided::ProvidedPr;

    fn mirror(stage: &str, checks: serde_json::Value) -> RowProvided {
        let pr: ProvidedPr = serde_json::from_value(serde_json::json!({
            "pr": 412, "slug": "one", "tracked": true, "stage": stage, "checks": checks,
        }))
        .unwrap();
        RowProvided {
            source: "relay".into(),
            prs: vec![pr],
            stale_since_ms: None,
        }
    }

    fn part_mirror() -> RowProvided {
        mirror("staging", serde_json::json!([check("b", "open", false)]))
    }

    fn check(id: &str, state: &str, holds: bool) -> serde_json::Value {
        serde_json::json!({"id": id, "what": "Check it", "by": "agent", "holds": holds, "state": state})
    }

    #[test]
    fn each_standing_reads_apart_and_only_a_runnable_holding_check_blocks() {
        let of = |provided: &RowProvided, verified| verify_summary(&[], provided, verified, 0, 0);
        // Nothing to check: no provider entry, or one that lists no check.
        assert_eq!(
            of(&RowProvided::default(), false).standing,
            VerifyStanding::None
        );
        let none = of(&mirror("staging", serde_json::json!([])), false);
        assert_eq!((none.standing, none.total), (VerifyStanding::None, 0));
        // The worktree's own word, where no provider lists a check.
        let own = of(&RowProvided::default(), true);
        assert_eq!(
            (own.standing, own.done, own.total),
            (VerifyStanding::Verified, 1, 1)
        );
        // Part done, one due and holding the release.
        let part = of(
            &mirror(
                "staging",
                serde_json::json!([
                    check("a", "done", true),
                    check("b", "open", true),
                    check("c", "open", false)
                ]),
            ),
            true,
        );
        assert_eq!(part.standing, VerifyStanding::Due);
        assert_eq!(part.partial().as_deref(), Some("1/3"));
        assert!(part.blocking);
        // The same before its stage runs it: it waits, and holds nothing yet.
        let early = of(
            &mirror("pending", serde_json::json!([check("b", "open", true)])),
            false,
        );
        assert_eq!(
            (early.standing, early.blocking),
            (VerifyStanding::Waiting, false)
        );
        assert_eq!(early.partial(), None);
        // All closed: the hold is over.
        let all = of(
            &mirror(
                "staging",
                serde_json::json!([check("a", "done", true), check("b", "waived", true)]),
            ),
            false,
        );
        assert_eq!(
            (all.standing, all.done, all.total, all.blocking),
            (VerifyStanding::Verified, 2, 2, false)
        );
        let broken = of(
            &mirror("staging", serde_json::json!([check("a", "broken", true)])),
            false,
        );
        assert_eq!(
            (broken.standing, broken.blocking),
            (VerifyStanding::Broken, true)
        );
        // A removed worktree whose settled pull request the mirror forgot.
        let kept = verify_summary(&[], &RowProvided::default(), false, 2, 0);
        assert_eq!(
            (kept.standing, kept.done, kept.total),
            (VerifyStanding::Verified, 2, 2)
        );
        // While the mirror still lists it, the mirror is the record.
        assert_eq!(verify_summary(&[], &part_mirror(), false, 2, 0).total, 1);
    }
}
