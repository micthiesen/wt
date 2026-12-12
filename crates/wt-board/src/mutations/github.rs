//! Pull request writes, confirmed by GitHub reads.
use wt_core::Domain;
use wt_runtime::Target;

use super::{Family, target_row, target_row_mut};
use crate::{Board, PrPresentation};

#[derive(Clone, Debug, PartialEq)]
pub enum GithubChange {
    AutoMerge { enable: bool },
    MarkReady,
    Ship,
}

fn pr<'a>(board: &'a Board, target: &Target) -> Option<&'a PrPresentation> {
    target_row(board, target).and_then(|row| row.pr.as_ref())
}

fn pr_mut<'a>(board: &'a mut Board, target: &Target) -> Option<&'a mut PrPresentation> {
    target_row_mut(board, target).and_then(|row| row.pr.as_mut())
}

fn merging(pr: &PrPresentation) -> bool {
    pr.auto_merge_armed || pr.merge_queue.is_some()
}

impl Family for GithubChange {
    fn field(&self) -> String {
        match self {
            Self::AutoMerge { .. } | Self::Ship => "merge".into(),
            Self::MarkReady => "draft".into(),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::AutoMerge { enable: true } => "arming merge",
            Self::AutoMerge { enable: false } => "disarming merge",
            Self::MarkReady => "marking ready",
            Self::Ship => "shipping",
        }
        .into()
    }

    fn domains(&self) -> &'static [Domain] {
        &[Domain::Github]
    }

    fn apply(&self, target: &Target, board: &mut Board) {
        let Some(pr) = pr_mut(board, target) else {
            return;
        };
        match self {
            Self::AutoMerge { enable } => {
                pr.auto_merge_armed = *enable;
                if !enable {
                    pr.merge_queue = None;
                }
            }
            Self::MarkReady => pr.draft = false,
            Self::Ship => {
                pr.draft = false;
                if pr.merge_queue.is_none() {
                    pr.auto_merge_armed = true;
                }
            }
        }
    }

    fn observed(&self, target: &Target, board: &Board) -> bool {
        // A row or PR that is gone has nothing left to show.
        let pr = pr(board, target);
        match self {
            Self::AutoMerge { enable } => pr.is_none_or(|pr| merging(pr) == *enable),
            Self::MarkReady => pr.is_none_or(|pr| !pr.draft),
            Self::Ship => pr.is_none_or(|pr| !pr.draft && merging(pr)),
        }
    }
}
