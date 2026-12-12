//! One cleanup confirmation, built from the board. Each candidate stays tied
//! to the checkout it named through the commit.

use wt_tui::{CleanupTarget, ReplyOutcome, UiAction, UiReply};

use crate::host_service::HostService;

/// Run the rows the confirmation captured. A row keyed to another host, or
/// not a worktree key at all, is reported and skipped; the host checks each
/// row again before it removes anything. `hold` is this cleanup's place in
/// the controller's schedule, which the host narrows once every row is
/// started or refused.
pub async fn cleanup_targets(
    local: &HostService,
    targets: Vec<CleanupTarget>,
    hold: &wt_app_core::lanes::LaneHold,
) -> UiReply {
    let mut partition = partition_items(targets);
    let mut lines = std::mem::take(&mut partition.lines);
    let mut summary = CleanupSummary {
        failed: partition.failed,
        ..Default::default()
    };
    let count = partition.local.len();
    if count > 0 {
        match local
            .execute_with_shutdown(
                UiAction::CleanupTargets {
                    targets: partition.local,
                },
                None,
                Some(hold),
            )
            .await
        {
            Ok(reply) => {
                summary.record(&reply);
                lines.push(if reply.message.trim().is_empty() {
                    format!("cleanup request finished for {count} candidate(s)")
                } else {
                    reply.message
                });
            }
            Err(error) => {
                summary.failed = true;
                lines.push(format!("cleanup of {count} candidate(s) failed: {error:#}"));
            }
        }
    }
    summary.reply(lines.join("\n"))
}

/// What the host answered and what was skipped, folded into the one reply
/// the pending removal settles on. It never upgrades an ambiguous answer.
#[derive(Default)]
struct CleanupSummary {
    failed: bool,
    uncertain: bool,
    accepted: bool,
}

impl CleanupSummary {
    fn record(&mut self, reply: &UiReply) {
        if reply.failed {
            self.failed = true;
            return;
        }
        match reply.outcome {
            Some(ReplyOutcome::Uncertain) => self.uncertain = true,
            Some(ReplyOutcome::NoChange | ReplyOutcome::Deferred) => {}
            Some(ReplyOutcome::Accepted(_)) | None => self.accepted = true,
        }
    }

    fn reply(self, message: String) -> UiReply {
        if self.failed {
            return UiReply {
                message,
                failed: true,
                ..Default::default()
            };
        }
        if self.uncertain {
            return UiReply::uncertain(message);
        }
        UiReply {
            // The pending removal is confirmed by this process's board, so
            // it takes a stamp here, after the host answered.
            outcome: Some(if self.accepted {
                ReplyOutcome::Accepted(wt_runtime::Stamp::now())
            } else {
                ReplyOutcome::NoChange
            }),
            ..UiReply::message(message)
        }
    }
}

struct CleanupPartition {
    local: Vec<CleanupTarget>,
    lines: Vec<String>,
    failed: bool,
}

fn partition_items(revisions: Vec<CleanupTarget>) -> CleanupPartition {
    let mut partition = CleanupPartition {
        local: vec![],
        lines: vec![],
        failed: false,
    };
    for revision in revisions {
        match wt_core::parse_worktree_ledger_key(&revision.key) {
            Some(wt_core::WorktreeRef::Local { .. }) => partition.local.push(revision),
            Some(wt_core::WorktreeRef::Remote { host, .. }) => {
                partition.failed = true;
                partition.lines.push(format!(
                    "Unavailable host {host}: skipped its confirmed cleanup candidates"
                ));
            }
            None => {
                partition.failed = true;
                partition.lines.push(format!(
                    "Invalid cleanup identity {:?}: candidate skipped",
                    revision.key
                ));
            }
        }
    }
    partition
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_reply_is_classified_from_the_hosts_answers() {
        let accepted = || UiReply {
            outcome: Some(ReplyOutcome::Accepted(wt_runtime::Stamp::now())),
            ..Default::default()
        };
        let fold = |replies: &[UiReply]| {
            let mut summary = CleanupSummary::default();
            for reply in replies {
                summary.record(reply);
            }
            summary.reply("done".into())
        };

        let before = wt_runtime::Stamp::now();
        let reply = fold(&[accepted(), UiReply::no_change("nothing")]);
        let Some(ReplyOutcome::Accepted(at)) = reply.outcome else {
            panic!("accepted removals must not be left unclassified: {reply:?}");
        };
        assert_eq!(at.at_or_after(&before), Some(true));
        assert!(!reply.failed && !reply.notice);

        let reply = fold(&[accepted(), UiReply::uncertain("lost")]);
        assert_eq!(reply.outcome, Some(ReplyOutcome::Uncertain));
        assert!(!reply.failed);

        let failed = UiReply {
            failed: true,
            ..Default::default()
        };
        let reply = fold(&[accepted(), UiReply::uncertain("lost"), failed]);
        assert!(reply.failed);
        assert_eq!(reply.outcome, None);

        assert_eq!(
            fold(&[UiReply::no_change("nothing")]).outcome,
            Some(ReplyOutcome::NoChange)
        );
        assert_eq!(fold(&[]).outcome, Some(ReplyOutcome::NoChange));
    }

    #[test]
    fn only_this_machines_targets_are_run() {
        let target = |key: String| CleanupTarget {
            key,
            path: "/local/same".into(),
            branch: "feature/same".into(),
            head: "0123456789abcdef".into(),
        };
        let partition = partition_items(vec![
            target("same".into()),
            target(wt_core::remote_worktree_ledger_key("builder", "same")),
        ]);
        assert_eq!(partition.local.len(), 1);
        assert_eq!(partition.local[0].key, "same");
        assert!(partition.failed);
        assert!(partition.lines[0].contains("builder"));
    }
}
