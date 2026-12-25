use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoSlug {
    pub owner: String,
    pub name: String,
}

impl RepoSlug {
    pub fn parse(value: &str) -> Option<Self> {
        let (owner, name) = value.split_once('/')?;
        let valid = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        };
        (valid(owner) && valid(name) && !name.contains('/')).then(|| Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    pub fn as_str(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrChecks {
    Pass,
    Fail,
    Pending,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrReview {
    Approved,
    ChangesRequested,
    Pending,
    Unrequested,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewBotStatus {
    pub state: String,
    pub unresolved: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrComment {
    pub author: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AutoMergeMethod {
    Squash,
    Merge,
    Rebase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoMerge {
    pub enabled_at: String,
    pub merge_method: AutoMergeMethod,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MergeQueueState {
    AwaitingChecks,
    Locked,
    Mergeable,
    Queued,
    Unmergeable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeQueueEntry {
    pub head_ref_name: String,
    pub position: u32,
    pub state: MergeQueueState,
    pub enqueued_at: String,
    pub estimated_time_to_merge: Option<u64>,
}

/// An open pull request that targets a given branch, as `gh pr list`
/// answers for it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BasedPullRequest {
    pub number: u64,
    pub head_ref_name: String,
    /// `MERGEABLE`, `CONFLICTING` or `UNKNOWN`.
    pub mergeable: String,
}

/// Serialized into the events daemon's snapshot and the query cache, which
/// other builds read: a field that changes meaning there bumps
/// `wt_events::SNAPSHOT_SCHEMA` and the query cache's schema.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub number: u64,
    pub url: String,
    pub head_ref_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_ref_oid: Option<String>,
    pub base_ref_name: String,
    pub merge_commit_oid: Option<String>,
    pub title: String,
    pub is_draft: bool,
    pub state: String,
    pub mergeable: Option<String>,
    pub merge_state_status: Option<String>,
    pub checks: PrChecks,
    pub failed_checks: Vec<String>,
    pub review: PrReview,
    pub review_requests: u32,
    pub requested_reviewers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_bot: Option<ReviewBotStatus>,
    pub auto_merge: Option<AutoMerge>,
    pub comments: Vec<PrComment>,
    /// Who with access to the repository said something and when, oldest
    /// first (`crate::remarks`). `None` in data an earlier build read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remarks: Option<Vec<crate::Remark>>,
    pub unresolved_threads: u32,
    pub unresolved_threads_total: u32,
    /// GitHub holds more review threads than were read: past the cap, or
    /// on a follow-up page that failed. Both counts are then lower bounds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unresolved_threads_more: bool,
    pub merged_at: Option<String>,
    pub closed_at: Option<String>,
    /// The latest time GitHub took the pull request out of a merge queue
    /// without merging it. It stays after a later enqueue, so compare its
    /// time or commit with what is being asked about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_removal: Option<QueueRemoval>,
}

/// One removal of a pull request from a merge queue, as GitHub recorded it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueRemoval {
    /// GitHub's own wording of why; empty when it gave none.
    pub reason: String,
    pub at_ms: u64,
    /// The pull request's head when it was removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_commit_oid: Option<String>,
}

/// How a pull request named by number ended, or that it is still open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrOutcome {
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    pub merge_commit_oid: Option<String>,
}

/// GitHub's GraphQL point budget as one read saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimit {
    pub limit: u64,
    pub remaining: u64,
    /// Points the read spent, over every request it made.
    pub cost: u64,
    pub reset_at_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubData {
    pub prs: BTreeMap<String, PullRequest>,
    pub merge_queue: BTreeMap<String, MergeQueueEntry>,
    /// Whether `merge_queue` holds every entry of the queue. The read takes
    /// one page, so a branch missing from a full page may still be queued.
    /// False for data that does not say (a snapshot or cache written before
    /// this was recorded).
    #[serde(default)]
    pub merge_queue_complete: bool,
    /// Branches explicitly included in the read that produced this snapshot.
    /// An absent PR proves anything only for a covered branch.
    #[serde(default)]
    pub covered_branches: std::collections::BTreeSet<String>,
    /// The budget after the read that produced this data. `None` when the
    /// server reports none (rate limiting switched off, an older snapshot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimit>,
    /// Wall-clock start of the read that produced this data: what it says
    /// was true no later than then. `None` for data that cannot say, which
    /// then orders after nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at_ms: Option<u64>,
}

impl GithubData {
    /// Look up a branch's PR only if the read explicitly covered that branch.
    pub fn covered_pr(&self, branch: &str) -> CoveredPr<'_> {
        if !self.covered_branches.contains(branch) {
            CoveredPr::Uncovered
        } else {
            self.prs
                .get(branch)
                .map_or(CoveredPr::Absent, CoveredPr::Present)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoveredPr<'a> {
    /// This GitHub snapshot did not query the branch.
    Uncovered,
    /// The snapshot queried the branch and found no PR.
    Absent,
    /// The snapshot queried the branch and found this PR.
    Present(&'a PullRequest),
}

#[cfg(test)]
mod coverage_tests {
    use super::{CoveredPr, GithubData};

    #[test]
    fn legacy_snapshots_and_unqueried_entries_are_unknown() {
        let mut data: GithubData = serde_json::from_value(serde_json::json!({
            "prs": {
                "feature": {
                    "number": 7,
                    "url": "https://github.com/o/r/pull/7",
                    "headRefName": "feature",
                    "baseRefName": "main",
                    "title": "cached PR",
                    "isDraft": false,
                    "state": "OPEN",
                    "checks": "none",
                    "failedChecks": [],
                    "review": "none",
                    "reviewRequests": 0,
                    "requestedReviewers": [],
                    "comments": [],
                    "unresolvedThreads": 0,
                    "unresolvedThreadsTotal": 0
                }
            },
            "mergeQueue": {}
        }))
        .unwrap();
        assert!(matches!(data.covered_pr("feature"), CoveredPr::Uncovered));
        assert!(matches!(
            data.covered_pr("new-branch"),
            CoveredPr::Uncovered
        ));

        data.covered_branches.insert("feature".into());
        data.covered_branches.insert("new-branch".into());
        assert!(matches!(data.covered_pr("feature"), CoveredPr::Present(_)));
        assert!(matches!(data.covered_pr("new-branch"), CoveredPr::Absent));
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LivePrInfo {
    pub number: u64,
    pub base_ref_name: String,
    pub state: String,
    pub is_draft: bool,
    pub title: String,
    pub id: String,
    pub head_ref_oid: String,
}

/// What GitHub says of merging a pull request at the moment it was asked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeReadiness {
    /// GitHub's `mergeStateStatus`: `CLEAN` when every rule is satisfied.
    #[serde(rename = "mergeStateStatus")]
    pub state: String,
    pub head_ref_oid: String,
    pub repository: AllowedMerges,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedMerges {
    pub rebase_merge_allowed: bool,
    pub squash_merge_allowed: bool,
    pub merge_commit_allowed: bool,
}

impl AllowedMerges {
    /// Rebase first, as arming asks for, then what else the repository takes.
    pub fn preferred(self) -> Option<MergeMethod> {
        [
            (self.rebase_merge_allowed, MergeMethod::Rebase),
            (self.squash_merge_allowed, MergeMethod::Squash),
            (self.merge_commit_allowed, MergeMethod::Merge),
        ]
        .into_iter()
        .find_map(|(allowed, method)| allowed.then_some(method))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMethod {
    Rebase,
    Squash,
    Merge,
}

impl MergeMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rebase => "rebase",
            Self::Squash => "squash",
            Self::Merge => "merge",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GhActionResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    /// The request may have reached GitHub (timeout, interruption, or an
    /// accepted request whose result could not be confirmed). Callers must
    /// treat the write as unconfirmed and never resend it automatically.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ambiguous: bool,
    /// A successful merge arm was a merge-queue submission, not classic
    /// auto-merge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queued: bool,
}

impl GhActionResult {
    pub const fn success() -> Self {
        Self {
            ok: true,
            error: None,
            retryable: None,
            ambiguous: false,
            queued: false,
        }
    }
    /// The pull request was submitted to its base branch's merge queue.
    pub const fn queued() -> Self {
        Self {
            ok: true,
            error: None,
            retryable: None,
            ambiguous: false,
            queued: true,
        }
    }
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            retryable: None,
            ambiguous: false,
            queued: false,
        }
    }
    pub fn failed(message: impl Into<String>, retryable: bool) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            retryable: Some(retryable),
            ambiguous: false,
            queued: false,
        }
    }
    /// The request may have taken effect; its outcome is unknown.
    pub fn unknown(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            retryable: Some(false),
            ambiguous: true,
            queued: false,
        }
    }
    pub fn is_ok(&self) -> bool {
        self.ok
    }
}

#[derive(Debug, Error)]
pub enum GithubError {
    #[error(
        "gh is not installed: install the GitHub CLI (https://cli.github.com), then run gh auth login"
    )]
    MissingCli,
    #[error("cannot resolve GitHub repository: {0}")]
    Repository(String),
    #[error("GitHub command failed: {0}")]
    Command(String),
    #[error("GitHub returned invalid data: {0}")]
    Protocol(String),
    #[error("GitHub rate limit: {message}")]
    RateLimit {
        message: String,
        /// When the exhausted limit resets, in epoch milliseconds, when the
        /// reply's headers said.
        reset_at_ms: Option<u64>,
    },
    #[error("transient GitHub failure: {message}")]
    Transient { message: String },
}

impl GithubError {
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Transient { .. })
    }

    /// When a rate-limited read may be tried again, if GitHub said.
    pub fn rate_limit_reset_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimit { reset_at_ms, .. } => *reset_at_ms,
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrMergeTarget {
    pub id: String,
    pub number: u64,
    pub base_ref_name: String,
    pub head_ref_oid: String,
    /// Where this worktree may land. Arming checks the PR's GitHub stack
    /// against it, because merging any stack member merges every PR below it
    /// onto the stack's base at once.
    pub landing: MergeLanding,
}

/// The trunk a worktree lands on and the repository's trunk branches. An
/// empty `trunks` refuses every stacked PR.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeLanding {
    /// The base the worktree's fork-base chain ends at.
    pub lands_on: String,
    /// `[branch].base` first, then a separate production branch.
    pub trunks: Vec<String>,
}

impl MergeLanding {
    /// A stack may be based where the worktree lands, or on the trunk when
    /// the chain ends at a parent wt no longer has (merged or cleaned).
    pub fn accepts_stack_base(&self, base: &str) -> bool {
        base == self.lands_on
            || (!self.trunks.contains(&self.lands_on)
                && self.trunks.first().is_some_and(|trunk| trunk == base))
    }
}
