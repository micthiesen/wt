//! What a cleanup review says about the rows it keeps. The board's review
//! and `wt clean` both read this, so they list the same rows for the same
//! reasons.

/// Why a row whose work may still land is kept.
pub const NOT_LANDED: &str = "landing of its own work is not proven";

/// What a cleanup review knows of a row it will not remove.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeptRow<'a> {
    /// Its own work is proven landed.
    pub landed: bool,
    /// Its status is `dropped`.
    pub dropped: bool,
    /// Its work ended with nothing of its own to land
    /// ([`crate::ended_with_nothing_to_land`]): like landed work, there is
    /// nothing left to lose but what it owes, which removal checks again.
    pub ended: bool,
    /// Its pull request's state, as GitHub names it.
    pub pr_state: Option<&'a str>,
}

impl KeptRow<'_> {
    /// Whether the row belongs in the review: one a person could be
    /// surprised to see kept, because its work landed, was dropped, or its
    /// pull request merged or closed. Work that is simply unfinished or not
    /// started is not cleanup's business and is left out.
    pub fn surprising(&self) -> bool {
        self.landed
            || self.ended
            || self.dropped
            || matches!(self.pr_state, Some("MERGED" | "CLOSED"))
    }

    /// Why a row whose work is not proven landed is kept. A branch that
    /// will never land (dropped, or its pull request closed unmerged) is
    /// still never removed by cleanup, because its commits exist nowhere
    /// else; the reason says how to remove it deliberately. `base` is the
    /// branch it would have landed on and `remove_with` what removes it.
    pub fn unlanded_reason(&self, base: &str, remove_with: &str) -> String {
        if self.dropped {
            format!("dropped, but its commits are not on {base}: remove it with {remove_with}")
        } else if self.pr_state == Some("CLOSED") {
            format!(
                "its PR was closed unmerged, and its commits are not on {base}: remove it with {remove_with}"
            )
        } else {
            NOT_LANDED.to_owned()
        }
    }
}

/// The words a cleanup review gives a row, shared by the board's `c` menu
/// and `wt clean`, so the two say the same thing. Each is a short phrase;
/// a row's phrases are joined by commas, most blocking first.
pub mod phrase {
    use crate::{OwedBlock, OwedItem, OwedKind, OwedState, VerifyStage, watch};

    /// What one owed item is, as far as its phrase needs.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct OwedFacts<'a> {
        pub kind: OwedKind,
        /// A check's stage.
        pub stage: Option<VerifyStage>,
        pub due: bool,
        pub overdue: bool,
        /// What it waits on, as `wt owed --all` files it. `None` when unknown.
        pub block: Option<OwedBlock>,
        /// When it comes due, in the host's terse words (`12:30`), where that
        /// is a known instant.
        pub at: Option<&'a str>,
    }

    /// [`owed`] of an item `owed_items` derived, its time worded for `clock`.
    pub fn owed_item(item: &OwedItem, clock: watch::LocalClock) -> String {
        let at = item
            .next_at_ms
            .map(|at_ms| watch::terse_instant(at_ms, clock));
        owed(OwedFacts {
            kind: item.kind,
            stage: item.stage,
            due: item.state == OwedState::Due,
            overdue: item.overdue,
            block: Some(OwedBlock::of_item(item)),
            at: at.as_deref(),
        })
    }

    /// What one owed item waits for: `staging check due`,
    /// `production check after deploy`, `staging check at 12:30`,
    /// `step waiting on other work`. The nouns are the Landed block's
    /// ([`OwedBlock::waits_for`]).
    pub fn owed(facts: OwedFacts<'_>) -> String {
        let own = (facts.kind == OwedKind::Check)
            .then_some(facts.stage)
            .flatten();
        let what = match (facts.kind, own) {
            (OwedKind::Check, Some(stage)) => format!("{} check", stage.as_str()),
            (OwedKind::Check, None) => "check".to_owned(),
            // A gate holds cleanup only by the wake its watch sends.
            (OwedKind::Gate, _) => "wake".to_owned(),
            (OwedKind::Step, _) => "step".to_owned(),
        };
        let deploy = |stage: VerifyStage| {
            if own == Some(stage) {
                "after deploy".to_owned()
            } else {
                format!("after {} deploy", stage.as_str())
            }
        };
        let when = if facts.due {
            if facts.overdue { "overdue" } else { "due" }.to_owned()
        } else {
            match facts.block {
                Some(OwedBlock::WaitingStaging) => deploy(VerifyStage::Staging),
                Some(OwedBlock::WaitingProduction) => deploy(VerifyStage::Production),
                Some(OwedBlock::Scheduled) => facts
                    .at
                    .filter(|at| !at.is_empty())
                    .map_or_else(|| "scheduled".to_owned(), |at| format!("at {at}")),
                Some(OwedBlock::WaitingOther) => "waiting on other work".to_owned(),
                Some(OwedBlock::Due | OwedBlock::Done) | None => "waiting".to_owned(),
            }
        };
        format!("{what} {when}")
    }

    /// `1 file`, `2 files`.
    pub fn plural(count: usize, noun: &str) -> String {
        if count == 1 {
            format!("1 {noun}")
        } else {
            format!("{count} {noun}s")
        }
    }

    /// Uncommitted work: `2 files changed`, `1 untracked file`,
    /// `2 files changed + 1 untracked`.
    pub fn changes(tracked: u32, untracked: u32) -> String {
        match (tracked, untracked) {
            (0, untracked) => plural(untracked as usize, "untracked file"),
            (tracked, 0) => format!("{} changed", plural(tracked as usize, "file")),
            (tracked, untracked) => format!(
                "{} changed + {untracked} untracked",
                plural(tracked as usize, "file")
            ),
        }
    }

    /// Commits that exist only in the checkout: `2 unpushed commits`, the
    /// removal hazard's own words.
    pub fn unpushed(count: u32) -> String {
        plural(count as usize, "unpushed commit")
    }

    /// Another branch the checkout was on, with a pull request open there
    /// (`PR #45 open on old-branch`), or one GitHub has not answered for.
    pub fn other_pr(branch: &str, number: Option<u64>, draft: bool, known_open: bool) -> String {
        match (known_open, number) {
            (true, Some(number)) if draft => format!("draft PR #{number} on {branch}"),
            (true, Some(number)) => format!("PR #{number} open on {branch}"),
            (true, None) => format!("a PR open on {branch}"),
            (false, _) => format!("PR unknown on {branch}"),
        }
    }

    /// Why removing a candidate whose work ended with nothing to land is
    /// safe.
    pub const NOTHING_TO_LAND: &str = "nothing to land";

    /// Why removing a candidate is safe, in two or three words.
    pub fn safe(merged_pr: Option<u64>, in_production: bool, base: &str) -> String {
        match merged_pr {
            Some(number) => format!("PR #{number} merged"),
            None if in_production => "in production".to_owned(),
            None => format!("landed on {base}"),
        }
    }

    /// A row kept because its own work is not proven landed:
    /// `dropped (not on main)`, `PR #12 closed unmerged`, `landing not proven`.
    pub fn unlanded(row: &super::KeptRow<'_>, base: &str, pr: Option<u64>) -> String {
        if row.dropped {
            format!("dropped (not on {base})")
        } else if row.pr_state == Some("CLOSED") {
            pr.map_or_else(
                || "PR closed unmerged".to_owned(),
                |number| format!("PR #{number} closed unmerged"),
            )
        } else {
            "landing not proven".to_owned()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn facts(kind: OwedKind, due: bool, block: Option<OwedBlock>) -> OwedFacts<'static> {
            OwedFacts {
                kind,
                stage: Some(VerifyStage::Staging),
                due,
                overdue: false,
                block,
                at: Some("12:30"),
            }
        }

        #[test]
        fn owed_items_read_as_what_and_when() {
            use OwedBlock as B;
            assert_eq!(
                owed(facts(OwedKind::Check, true, Some(B::Due))),
                "staging check due"
            );
            let mut overdue = facts(OwedKind::Check, true, Some(B::Due));
            overdue.overdue = true;
            assert_eq!(owed(overdue), "staging check overdue");
            assert_eq!(
                owed(facts(OwedKind::Check, false, Some(B::WaitingStaging))),
                "staging check after deploy"
            );
            assert_eq!(
                owed(facts(OwedKind::Check, false, Some(B::WaitingProduction))),
                "staging check after production deploy"
            );
            assert_eq!(
                owed(facts(OwedKind::Check, false, Some(B::Scheduled))),
                "staging check at 12:30"
            );
            let mut untimed = facts(OwedKind::Check, false, Some(B::Scheduled));
            untimed.at = None;
            assert_eq!(owed(untimed), "staging check scheduled");
            // A step's stage names what it waits for, never what it is.
            assert_eq!(
                owed(facts(OwedKind::Step, false, Some(B::WaitingProduction))),
                "step after production deploy"
            );
            assert_eq!(
                owed(facts(OwedKind::Step, false, Some(B::WaitingOther))),
                "step waiting on other work"
            );
            assert_eq!(owed(facts(OwedKind::Gate, false, None)), "wake waiting");
        }

        #[test]
        fn checkout_facts_read_as_counts_and_names() {
            assert_eq!(changes(2, 0), "2 files changed");
            assert_eq!(changes(0, 1), "1 untracked file");
            assert_eq!(changes(1, 3), "1 file changed + 3 untracked");
            assert_eq!(unpushed(1), "1 unpushed commit");
            assert_eq!(unpushed(4), "4 unpushed commits");
            assert_eq!(other_pr("old", Some(45), false, true), "PR #45 open on old");
            assert_eq!(other_pr("old", Some(45), true, true), "draft PR #45 on old");
            assert_eq!(other_pr("old", None, false, false), "PR unknown on old");
            assert_eq!(safe(Some(12), true, "main"), "PR #12 merged");
            assert_eq!(safe(None, true, "main"), "in production");
            assert_eq!(safe(None, false, "develop"), "landed on develop");
            let row = |dropped, pr_state| super::super::KeptRow {
                landed: false,
                ended: false,
                dropped,
                pr_state,
            };
            assert_eq!(
                unlanded(&row(true, None), "main", None),
                "dropped (not on main)"
            );
            assert_eq!(
                unlanded(&row(false, Some("CLOSED")), "main", Some(9)),
                "PR #9 closed unmerged"
            );
            assert_eq!(
                unlanded(&row(false, Some("MERGED")), "main", Some(9)),
                "landing not proven"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(landed: bool, dropped: bool, pr_state: Option<&str>) -> KeptRow<'_> {
        KeptRow {
            landed,
            ended: false,
            dropped,
            pr_state,
        }
    }

    #[test]
    fn only_rows_a_person_expects_gone_are_listed_and_abandoned_ones_say_what_to_do() {
        // Unstarted or unfinished work, with or without an open PR.
        assert!(!row(false, false, None).surprising());
        assert!(!row(false, false, Some("OPEN")).surprising());
        // Landed and held, dropped, or a PR that is over.
        assert!(row(true, false, None).surprising());
        assert!(row(false, true, None).surprising());
        assert!(row(false, false, Some("CLOSED")).surprising());
        assert!(row(false, false, Some("MERGED")).surprising());
        // Work that ended with nothing to land, held by what it owes.
        assert!(
            KeptRow {
                ended: true,
                ..row(false, false, None)
            }
            .surprising()
        );

        assert_eq!(
            row(false, true, Some("CLOSED")).unlanded_reason("main", "d"),
            "dropped, but its commits are not on main: remove it with d"
        );
        assert_eq!(
            row(false, false, Some("CLOSED")).unlanded_reason("main", "wt rm one"),
            "its PR was closed unmerged, and its commits are not on main: remove it with wt rm one"
        );
        // Commits made after a merge, or work still open, may yet land.
        for pr in [Some("MERGED"), Some("OPEN"), None] {
            assert_eq!(
                row(false, false, pr).unlanded_reason("main", "d"),
                NOT_LANDED
            );
        }
    }
}
