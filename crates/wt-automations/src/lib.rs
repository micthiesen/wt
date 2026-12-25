//! Pure automation evaluation and its durable once-only ledger.
//!
//! Rules are conditions judged afresh on every pass, not transitions to
//! catch, so a restart loses no fire. Firing once comes from the ledger
//! alone: a fire key names what makes an occurrence new (a head commit, an
//! assertion time), and a key the ledger holds does not fire again.

mod evaluate;
mod ledger;
mod queue;
mod types;

pub use evaluate::{
    CHECK_RULE_ID, CHECK_RUN, FLEET_SLUG, MERGE_ARM_GRACE_MS, ORGANIZE_RULE_ID, ORGANIZE_RUN,
    PR_COMMENTS_RUN, PROVIDED_RULE_ID, PROVIDED_RUN, VERIFIED_NOTE_RUN, WATCH_RULE_ID, WATCH_RUN,
    check_rule, checks_newly_due, comment_fire_key, eligible, evaluate, evaluate_breaker_resets,
    finished_merge_arms, fire_identity, guide_owner, is_check_wake, is_due_wake, is_provided_wake,
    mcp_filter_summary, mcp_filtered, mcp_fire_key, mcp_subscription, merge_dropped,
    observed_merge_arms, organize_rule, pending_mcp_events, provided_rule, watch_paused,
    watch_rule,
};
pub use ledger::{
    AutomationLedger, BREAKER_LIMIT, BreakerState, DispatchClaim, DispatchClaimResult,
    DispatchKind, DispatchPolicy, DispatchRequest, LedgerError, LedgerRecord, LedgerSnapshot,
};
pub use queue::{
    CancellableFiresInput, LOCAL_SIGHTING_WINDOW_MS, QueueIntentsInput, cancellable_fires,
    deferral_view, is_frozen_external_fire, queue_intents,
};
pub use types::{
    ActionAudience, ActionTraits, AutomationConflict, AutomationEvalContext, AutomationFire,
    AutomationIntent, AutomationPr, AutomationRow, AutomationStack, BranchRange, BranchTip,
    CheckFire, CommentsFire, DispatchDisposition, FrozenPr, GuideOwner, McpEvent, MetWatch,
    PauseSnapshot, ProvidedDue, Said, StackParent, VerifiedNoteFire, WatchFire, status_is_gated,
    status_suffix, status_trigger_state,
};
