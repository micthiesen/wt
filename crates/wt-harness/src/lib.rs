//! AI coding harness session discovery and adapters.
//!
//! Paths and process execution are explicit so callers can isolate test homes,
//! caches, and tmux servers. This crate does not read wt's global configuration.
//!
//! A message that may have reached a session is never sent again, by any
//! route: a second copy repeats the action it asks for. Retry only on an
//! outcome that says nothing was submitted; an `Err` does not say that.

mod claude;
pub mod close_marker;
pub use claude::{
    conversation as claude_conversation, hooks as claude_hooks, prompts as claude_prompts,
    state as claude_state,
};
pub mod locks;
mod message;
mod opencode;
pub use opencode::service::{OpenCodeConnection, OpenCodeService};
mod output;
mod persist;
pub mod process_tree;
pub mod protocol;
mod service;
mod shims;
pub mod slots;
mod status;
mod types;
mod worktree_ids;

pub use claude::{
    CLAUDE_OAUTH_TOKEN_ENV, ClaudeActivityClock, ClaudeAuthError, ClaudeHarness,
    ClaudeHarnessError, ClaudeInjectFailureKind, ClaudeInjectOutcome, ClaudeInjector,
    ClaudeLaunchArgs, ClaudeLaunchAuth, ClaudeMessageOutcome, ClaudeMessageTransport,
    ClaudeMessenger, ClaudeModSkip, ClaudeModSkipKind, ClaudePaths, ClaudeSelftestOutcome,
    ClaudeSessionInfo, ClaudeSessionManager, ClaudeSessionManagerError, ClaudeSessionPickerEntry,
    ClaudeSessionTarget, ClaudeStatus, ClaudeUsage, FULL_PERMISSIONS_ARGS, GH_GUARD_REFUSED,
    GIT_GUARD_REFUSED, InboxLiveness, InspectorClient, InspectorError, LAUNCH_AUTH_OPTION,
    LastEntryKind, OVERRIDING_AUTH_ENV, RegistrySession, RegistryStatus, SessionContextUsage,
    SessionTail, SlotConversation, TOKEN_HELPER_TIMEOUT, TrustError, UsagePeriod, add_claude_name,
    build_claude_session_entries, claude_conversation_id, claude_inbox_dir, claude_names_by_slug,
    claude_session_id, claude_tmux_name, forget_claude_slugs, inbox_liveness_now,
    inspector_socket_path, list_claude_names, next_auto_name, parse_claude_tmux_name,
    parse_claude_usage, project_dir, read_claude_usage, read_session_summaries, remove_claude_name,
    session_jsonl_path, sideload_blocked, stale_harness_shims, trust_repository, usage_window_key,
    validate_session_name,
};
pub use message::{Message, Subject};
pub use opencode::{
    OpenCodeActivityBatch, OpenCodeActivityTracker, OpenCodeCost, OpenCodeError, OpenCodeEvent,
    OpenCodeEventLevel, OpenCodeHarness, OpenCodeOutputTracker, OpenCodePaths, OpenCodeSendOutcome,
    opencode_display_title,
};
pub use output::{HarnessOutputTarget, HarnessOutputUpdate};
pub use service::{HarnessMessageOutcome, HarnessService, HarnessServiceError, HarnessTarget};
pub use status::{DerivedState, derive_session_state, registry_status_to_state, session_state_of};
pub use types::{
    DiscoveryRequest, HarnessExtras, HarnessSession, HarnessSpawnRequest, IdleCheck,
    IdleCloseOutcome, IdleCloseRequest, IdleCompactOutcome, LiveWitness, ReplaceOutcome,
    SessionSummary, SessionSummarySource, SpawnCommand, UpdateRestart,
};
pub use worktree_ids::WorktreeIds;
pub use wt_core::HarnessId;
