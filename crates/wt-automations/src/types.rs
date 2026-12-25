use std::collections::{BTreeMap, BTreeSet};

use wt_config::{AutomationDef, AutomationTrigger};
use wt_core::{
    OwnerLanding, VerifyStage, WorkRisk, WorkState, WorkStatusRecord, watch::WatchAction,
};

/// Inputs are prepared by the application from current Git, GitHub and store
/// snapshots. No source or persistence is touched by the evaluator.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutomationRow {
    pub slug: String,
    pub branch: String,
    /// A removal of this worktree has begun (or failed): it is on its way
    /// out, so nothing is started on it.
    pub removing: bool,
    pub busy: bool,
    pub created_at: Option<String>,
    /// Made with the board's `n` and still in the Inbox: nobody has filed
    /// it.
    pub unfiled: bool,
    pub local_merged: Option<bool>,
    pub gone: Option<bool>,
    /// The landing is proven on `[branch] production`. False is unknown.
    pub in_production: bool,
    /// Deploy proof for the stage of the check this row owes, when that
    /// stage has a deploy probe.
    pub deploys: wt_core::StageDeploys,
    /// The lifecycle's complete clean-safety predicate, including the
    /// non-vacuous owned-commit guard.
    pub clean_candidate: bool,
    /// The merge wt armed for this worktree's pull request and has not seen
    /// cancelled or ended.
    pub merge_arm: Option<wt_core::MergeArm>,
    /// From a read of GitHub this process confirmed, never a restored
    /// cache. While `AutomationEvalContext::github_fresh` is unset, only a
    /// merged pull request is carried: a merge is final, nothing else is.
    /// The caller carries one only for the work it merged: its head is the
    /// checkout's, or the landing is proven without it.
    pub pr: Option<AutomationPr>,
    /// What people said on that pull request that its agent was not given,
    /// oldest first. Only filled in for a `pr.commented` rule.
    pub said: Vec<Said>,
    /// A person's review requested changes since that rule first saw the
    /// pull request, so its agent gets the review itself, or has it already.
    pub changes_sent: bool,
    /// `None` for an open pull request: GitHub has not worked it out.
    pub conflict: Option<AutomationConflict>,
    pub work: Option<WorkStatusRecord>,
    pub github_issue: Option<u64>,
    pub issue_id: Option<String>,
    pub stack: Option<AutomationStack>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutomationPr {
    pub number: u64,
    /// GitHub's node ID.
    pub id: Option<String>,
    pub state: String,
    /// The branch it targets.
    pub base: String,
    pub head_sha: Option<String>,
    pub is_draft: bool,
    pub checks_failed: bool,
    pub failed_checks: Vec<String>,
    pub review_bot_unresolved: u32,
    pub changes_requested: bool,
    /// Classic auto-merge is requested.
    pub auto_merge: bool,
    /// Whether the pull request is in its base branch's merge queue.
    /// `None` when the read did not hold the whole queue: a missing entry
    /// then proves nothing.
    pub merge_queued: Option<bool>,
    /// When the pull request merged.
    pub merged_at_ms: Option<i64>,
}

/// One comment or review by a person with access to the repository. Its text
/// is read when the fire is delivered.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Said {
    /// GitHub's node ID.
    pub id: String,
    pub by: String,
    /// GitHub's time, RFC 3339 in UTC, so that text order is time order.
    pub at: String,
}

/// What a `pr.commented` fire delivers. Each entry has its own key.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommentsFire {
    pub pr: u64,
    pub branch: String,
    pub pr_id: String,
    pub said: Vec<Said>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutomationConflict {
    pub base: String,
    pub conflicted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutomationStack {
    pub id: String,
    pub parent: Option<StackParent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackParent {
    pub branch: String,
    pub slug: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PauseSnapshot {
    /// The global pause holds everything, which the engine does at once.
    pub global: bool,
    pub slugs: BTreeSet<String>,
    pub stack_ids: BTreeSet<String>,
    /// The global pause holds every slug but these, `FLEET_SLUG` included,
    /// one fire at a time.
    pub held_except: Option<BTreeSet<String>>,
}

impl PauseSnapshot {
    /// Read the global pause as it stands at `now_ms`: an end time passed
    /// is no pause.
    pub fn apply_global(&mut self, pause: &wt_core::GlobalPause, now_ms: i64) {
        self.global = pause.holds_everything(now_ms);
        self.held_except = (pause.active(now_ms) && !self.global).then(|| pause.except.clone());
    }

    /// Whether a fire for this worktree (or the fleet) is held. A held fire
    /// is not consumed: it fires once the pause ends.
    pub fn holds(&self, slug: &str) -> bool {
        self.slugs.contains(slug)
            || self
                .held_except
                .as_ref()
                .is_some_and(|except| !except.contains(slug))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionAudience {
    #[default]
    None,
    Session,
    Manager,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionTraits {
    pub shell: bool,
    pub external: bool,
    pub audience: ActionAudience,
    /// A shell action whose non-zero exit runs its fire again.
    pub retry_on_failure: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchTip {
    pub now: String,
    pub seen: Option<String>,
}

/// An MCP event a rule's poller recorded and no fire has started yet. Its
/// `data` came from a remote server and people: untrusted, never instructions.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct McpEvent {
    pub rule: String,
    pub server: String,
    pub server_url: String,
    pub event_id: String,
    pub name: String,
    pub timestamp: String,
    pub data: serde_json::Value,
    /// The owner of the follow this copy of the event is for
    /// (`wt_core::follow`): a worktree's slug or the manager.
    pub follower: Option<String>,
    /// That follow's note (`wt follow --note`): the follower's own words
    /// about why it follows, never part of the untrusted `data`.
    pub note: Option<String>,
}

/// A worktree's recorded change guide, for routing events about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuideOwner {
    pub slug: String,
    pub url: String,
}

/// A watch whose conditions held and whose owner is still the worktree it
/// was set on (or has outlived it by design), with the actions it still owes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetWatch {
    pub id: String,
    pub slug: String,
    pub by: String,
    /// The conditions that held, in words.
    pub held: String,
    /// What is still owed, in delivery order, each with its text.
    pub actions: Vec<(WatchAction, String)>,
    /// The gate this watch already cleared.
    pub cleared_gate: Option<String>,
    /// The instant a watch that waits for a time alone was due. A watch on
    /// anything else has none: it is never late.
    pub due_at_ms: Option<i64>,
}

/// One action of a met watch, as its fire carries it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WatchFire {
    pub id: String,
    #[serde(with = "watch_action")]
    pub action: WatchAction,
    /// Who set the watch.
    pub by: String,
    /// The conditions that held, in words.
    pub held: String,
    /// The action's own text: the gate to clear or the note for the session.
    pub text: String,
    /// The gate this watch cleared before waking the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_gate: Option<String>,
    /// Whether the worktree's own work had landed when this fire was
    /// evaluated: a wake delivered after landing stays owed as a due step.
    /// A fire stored before this was recorded reads as unknown, which must
    /// be closed by hand.
    #[serde(default = "unknown_landing")]
    pub landing: OwnerLanding,
    /// When a watch on a time alone was due, so a delivery long after it
    /// can say so. Kept in the fire because a deferred fire is delivered
    /// from the ledger, after its watch may be gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at_ms: Option<i64>,
}

fn unknown_landing() -> OwnerLanding {
    OwnerLanding::Unknown
}

/// The owed check a fire is about: a `status.verification_due` rule's, or
/// the implicit `wt.check` wake's.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckFire {
    pub stage: VerifyStage,
    pub steps: String,
    /// Set when the fire prompts the row's own session for the check: the
    /// same value for wt's own wake and for a configured session rule, so
    /// whichever delivers it first is the only one that does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_key: Option<String>,
    /// Since when the check has been due, where that can be told: the
    /// pull request's merge, the status that owes it and a not-before,
    /// whichever is latest. `None` where the moment is not recorded (a
    /// deploy a probe reported, a promotion, a merge without a pull
    /// request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_since_ms: Option<i64>,
}

/// An action a newer build added fails to read, so the deferred fire that
/// carries it is skipped instead of run as something else.
mod watch_action {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    use wt_core::watch::WatchAction;

    pub fn serialize<S: Serializer>(
        action: &WatchAction,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(action.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<WatchAction, D::Error> {
        let name = String::deserialize(deserializer)?;
        WatchAction::ALL
            .into_iter()
            .find(|action| action.as_str() == name)
            .ok_or_else(|| D::Error::custom(format!("unknown watch action {name:?}")))
    }
}

#[derive(Clone, Debug, Default)]
pub struct AutomationEvalContext {
    pub github_fresh: bool,
    /// When the GitHub data behind this pass was read, if that is known.
    pub github_read_at_ms: Option<i64>,
    pub now_ms: i64,
    /// Local date `YYYY-MM-DD`, calculated by the app in its configured zone.
    pub local_day: String,
    pub base_branch: String,
    /// `[branch] production` names a branch other than base.
    pub separate_production: bool,
    pub reviewers_enabled: bool,
    pub actions: BTreeMap<String, ActionTraits>,
    pub pauses: PauseSnapshot,
    /// Watched tips by name: a `branch.advanced` rule's branch, or a
    /// `stage.deployed` rule's deployed ref (`VerifyStage::deployed_ref`).
    pub branch_tips: BTreeMap<String, BranchTip>,
    /// Frozen template values for post-merge external fires.
    pub row_vars: BTreeMap<String, BTreeMap<String, String>>,
    /// Pending events of `mcp.event` rules, oldest first.
    pub mcp_events: Vec<McpEvent>,
    /// Live worktrees' recorded guides (`wt guide <url>`).
    pub guides: Vec<GuideOwner>,
    /// Met watches with actions still owed.
    pub watches: Vec<MetWatch>,
    /// The settle delay of wt's own wake for a due check: what a
    /// `status.verification_due` rule gets when it sets none.
    pub check_settle_seconds: f64,
    /// Action id and slug pairs where the row does not meet the action's
    /// `requires`, for the actions of `status.verification_due` rules: such
    /// a rule does not bring that row's check to its session.
    pub unmet_requirements: BTreeSet<(String, String)>,
    /// `[manager] organize_new`: the manager is asked to file each unfiled
    /// row.
    pub organize_new: bool,
    /// Each worktree's checks from the verification provider that are due.
    pub provided_due: Vec<ProvidedDue>,
    /// Worktrees with a merged pull request the provider has not listed
    /// yet: their own staging check waits, since the provider may take it
    /// over.
    pub provided_unlisted: BTreeSet<String>,
    /// Routine runs to begin or resume now, as `RoutineRecord::standing`
    /// judged them.
    pub routines: Vec<wt_core::routine::DueRun>,
}

/// One worktree's due checks from the verification provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProvidedDue {
    pub slug: String,
    pub created_at: Option<String>,
    /// Each due check: its pull request, its id and the round it is due
    /// for (`wt_core::provided::ProvidedStanding::round`).
    pub checks: Vec<(u64, String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BranchRange {
    pub branch: String,
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FrozenPr {
    pub state: String,
    pub is_draft: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AutomationFire {
    pub rule: AutomationDef,
    pub slug: String,
    pub quiesce_slugs: Vec<String>,
    pub fire_keys: Vec<String>,
    pub stack_id: Option<String>,
    pub close_issue: Option<u64>,
    pub delete_branch: Option<String>,
    pub delete_branch_pr: Option<u64>,
    pub branch_range: Option<BranchRange>,
    pub frozen_vars: Option<BTreeMap<String, String>>,
    pub frozen_pr: Option<FrozenPr>,
    /// The event an `mcp.event` fire delivers. A fire with no owning
    /// worktree has `slug == FLEET_SLUG` and goes to the manager.
    pub mcp_event: Option<McpEvent>,
    /// Later events of the same rule for the same worktree, delivered in
    /// the same prompt. Each has its own key in `fire_keys`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_more: Vec<McpEvent>,
    /// The watch action a `watch.met` fire delivers. Absent from fires
    /// persisted before watches existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<WatchFire>,
    /// The owed check a verification fire is about. Absent from fires
    /// persisted before checks were owed per stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckFire>,
    /// What a `builtin:pr-verified-note` fire writes, and to which pull
    /// request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_note: Option<VerifiedNoteFire>,
    /// What a `builtin:pr-comments` fire gives the worktree's agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comments: Option<CommentsFire>,
    /// The run a `schedule` fire begins or resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine: Option<wt_core::routine::DueRun>,
    pub detail: String,
}

/// A verification and the pull request whose description records it, both
/// as they stood when the rule fired.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VerifiedNoteFire {
    pub pr: u64,
    pub verification: wt_core::Verification,
}

impl AutomationFire {
    /// The comments this fire still has to deliver, oldest first, like
    /// [`Self::mcp_events`].
    pub fn open_comments(&self) -> Vec<&Said> {
        self.comments
            .iter()
            .flat_map(|comments| &comments.said)
            .filter(|said| {
                self.fire_keys
                    .contains(&crate::comment_fire_key(&self.rule.id, &said.id))
            })
            .collect()
    }

    /// The events this fire still has to deliver, oldest first: those whose
    /// key the fire holds. A key the ledger already handled leaves
    /// `fire_keys`, and its event must not be prompted again.
    pub fn mcp_events(&self) -> Vec<&McpEvent> {
        self.mcp_event
            .iter()
            .chain(&self.mcp_more)
            .filter(|event| {
                self.fire_keys
                    .contains(&crate::mcp_fire_key(&self.rule.id, &event.event_id))
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AutomationIntent {
    pub fire: AutomationFire,
    pub queued_at_ms: i64,
    pub settle_at_ms: i64,
    /// Seen holding, but the latest pass could not tell whether it still
    /// does: its GitHub evidence aged out, or its worktree is locked. It
    /// keeps its queue time and is not dispatched until a pass confirms it
    /// again, or dropped when one finds it cleared.
    pub unconfirmed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DispatchDisposition {
    /// No external durable effect was attempted; safe to release the key.
    NotStarted,
    /// A matching action run proves ownership/delivery after restart.
    Delivered,
    /// A durable send may have happened, so it must never be blindly replayed.
    Ambiguous(String),
}

pub fn status_trigger_state(trigger: AutomationTrigger) -> Option<WorkState> {
    match trigger {
        AutomationTrigger::StatusWorking => Some(WorkState::Working),
        AutomationTrigger::StatusNeedsHuman => Some(WorkState::NeedsHuman),
        AutomationTrigger::StatusNeedsTesting => Some(WorkState::NeedsTesting),
        AutomationTrigger::StatusReady => Some(WorkState::Ready),
        AutomationTrigger::StatusVerified => Some(WorkState::Verified),
        _ => None,
    }
}

pub fn status_suffix(work: &WorkStatusRecord) -> String {
    let mut suffix = String::new();
    if let Some(risk) = work.risk {
        let risk = match risk {
            WorkRisk::Low => "low",
            WorkRisk::Medium => "medium",
            WorkRisk::High => "high",
        };
        suffix.push_str(&format!(" (risk: {risk})"));
    }
    if let Some(blocked) = work.blocked_on.as_deref().filter(|text| !text.is_empty()) {
        suffix.push_str(&format!(" [blocked on: {blocked}]"));
    }
    for (stage, check) in work.open_checks() {
        suffix.push_str(&format!(" [verify in {}: {}]", stage.as_str(), check.steps));
    }
    if let Some(note) = work.note.as_deref().filter(|text| !text.is_empty()) {
        suffix.push_str(&format!(" — {note}"));
    }
    suffix
}

pub fn status_is_gated(work: &WorkStatusRecord) -> bool {
    work.blocked_on
        .as_ref()
        .is_some_and(|blocked| !blocked.is_empty())
        && matches!(work.state, WorkState::Ready | WorkState::Todo)
}
